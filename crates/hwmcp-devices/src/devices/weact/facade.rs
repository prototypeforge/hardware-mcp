//! WeAct Studio Power Monitor Mini V1 (an INA226 meter for up to 36 V and 10 A,
//! with a USB-PD sink): its binary protocol on the USB serial port, and a façade
//! that lets it be driven with text messages like every other instrument.
//!
//! The host asks with one command byte, the read bit 0x80 set, then 0x0A; the
//! meter answers with that byte, the data (fixed length, or a length byte and
//! then the data) and 0x0A. Numbers are little-endian. Writes are the command
//! byte without the read bit, its data and 0x0A, and are not answered: each is
//! followed by reading back what it changed. The meter refreshes its readings
//! every 50 ms (100 ms before firmware V1.0.2.0). Older firmware does not
//! answer every query: V1.0.0.1 has none of the PD queries.
//!
//! Written from WeAct's user manual and Python library
//! (WeActStudio.PowerMonitorV1, `Doc/PowerMonitorMiniV1-User-Manual-EN.md`)
//! and checked against one meter with firmware V1.0.0.1.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?`, `SN?` | model name, firmware version and serial number |
//! | `STATUS?` | the live and peak readings, the counters, the uptime and the input, as JSON |
//! | `MEAS:VOLT?`, `MEAS:CURR?`, `MEAS:POW?` | voltage, current and power now |
//! | `PEAK:VOLT?`, `PEAK:CURR?`, `PEAK:POW?` | the highest since the last `ACC:RES` |
//! | `MEAS:CHAR?`, `MEAS:ENER?` | charge (Ah) and energy (Wh) counted by the meter |
//! | `UPTIME?` | seconds since the meter started |
//! | `INPUT?` | `PD`, `QC`, `DC`, or `STARTING` while it finds out |
//! | `SHUNT?` | the shunt resistor it calculates with, in ohms |
//! | `ACC:RES` | clear the peaks and the counters |
//! | `PD:PDOS?` | the source's power data objects, as JSON |
//! | `PD:STEP?` | the PD step in use, as JSON |
//! | `PD:REQ <n> <volts>` | ask the source for its step `n` at `volts` |
//! | `PD:REQ <n> <volts> <amps>` | the same with a current limit, for a PPS or AVS step |
use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Instant};

const END: u8 = 0x0A;
const READ: u8 = 0x80;

pub const WHO_AM_I: u8 = 0x01;
pub const LIVE: u8 = 0x02;
pub const PEAK: u8 = 0x03;
pub const ENERGY: u8 = 0x04;
pub const UPTIME: u8 = 0x05;
pub const CLEAR: u8 = 0x06;
pub const INPUT: u8 = 0x07;
pub const FIXED_PDOS: u8 = 0x08;
pub const PPS_PDOS: u8 = 0x09;
pub const PD_STEP: u8 = 0x0A;
pub const AVS_PDOS: u8 = 0x0B;
pub const PDO_COUNTS: u8 = 0x0C;
pub const PD_STEP_CURRENT: u8 = 0x0D;
pub const VERSION: u8 = 0x42;
pub const SERIAL: u8 = 0x43;
pub const SHUNT: u8 = 0x47;

/// The model as it names itself, without the maker.
pub const MODEL: &str = "Power Monitor Mini V1";
const MAKER: &str = "WeAct Studio ";

/// How long a query the firmware may not have is waited for.
const OPTIONAL: Duration = Duration::from_millis(300);
/// How long a PD request may take to show, about 50 ms a look.
const PD_SETTLE: Duration = Duration::from_millis(2000);

/// Data bytes in the answer to `command`; `None` when a length byte comes first.
pub fn answer_length(command: u8) -> Option<usize> {
    match command {
        WHO_AM_I | VERSION | SERIAL | FIXED_PDOS | PPS_PDOS | AVS_PDOS => None,
        LIVE | PEAK => Some(12),
        ENERGY => Some(8),
        UPTIME => Some(4),
        INPUT | SHUNT | 0x46 => Some(1),
        PDO_COUNTS | PD_STEP | 0x49 => Some(3),
        PD_STEP_CURRENT => Some(5),
        0x48 => Some(20),
        _ => Some(0),
    }
}

/// The query for `command`.
pub fn query(command: u8) -> [u8; 2] {
    [command | READ, END]
}

/// The write of `command` with `data`.
pub fn write(command: u8, data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![command];
    bytes.extend_from_slice(data);
    bytes.push(END);
    bytes
}

/// Take the answer to `command` off the front of `buffer`, skipping what came
/// before it. `None`: not all of it is there yet.
pub fn take_answer(buffer: &mut Vec<u8>, command: u8) -> Option<Vec<u8>> {
    let head = command | READ;
    loop {
        let start = buffer.iter().position(|&b| b == head)?;
        buffer.drain(..start);
        let (skip, length) = match answer_length(command) {
            Some(n) => (1, n),
            None => (2, usize::from(*buffer.get(1)?)),
        };
        let end = skip + length;
        if buffer.len() <= end {
            return None;
        }
        if buffer[end] == END {
            let data = buffer[skip..end].to_vec();
            buffer.drain(..=end);
            return Some(data);
        }
        // That byte only looked like the start of the answer.
        buffer.drain(..1);
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Volts, amperes and watts in a live or peak answer.
pub fn readings(b: &[u8]) -> (f64, f64, f64) {
    (
        f64::from(u32_at(b, 0)) / 1000.0,
        f64::from(u32_at(b, 4) as i32) / 10_000.0,
        f64::from(u32_at(b, 8)) / 1000.0,
    )
}

pub fn input_name(code: u8) -> &'static str {
    match code {
        1 => "PD",
        2 => "QC",
        3 => "DC",
        _ => "STARTING",
    }
}

/// What the façade understands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Model,
    Firmware,
    Serial,
    Status,
    /// From the live (`false`) or peak (`true`) readings: 0 volts, 1 amperes, 2 watts.
    Reading(bool, usize),
    Charge,
    Energy,
    Uptime,
    Input,
    Shunt,
    Clear,
    Pdos,
    Step,
    Request {
        step: u8,
        millivolts: u16,
        milliamps: Option<u16>,
    },
}

fn milli(text: &str, unit: char, what: &str, max: f64) -> std::result::Result<u16, String> {
    let value: f64 = text
        .trim_end_matches(unit)
        .parse()
        .map_err(|_| format!("{what} must be a number, not {text:?}"))?;
    if !(value > 0.0 && value <= max) {
        return Err(format!("{what} {value} is outside 0 to {max}"));
    }
    Ok((value * 1000.0).round() as u16)
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let text = text.trim();
        let mut words = text.split_whitespace();
        let head = words.next().unwrap_or_default().to_ascii_uppercase();
        let rest: Vec<&str> = words.collect();
        if head == "PD:REQ" {
            let step = rest
                .first()
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|s| (1..=13).contains(s))
                .ok_or("PD:REQ needs a step number from 1 to 13 first")?;
            let (millivolts, milliamps) = match rest.as_slice() {
                [_, volts] => (milli(volts, 'V', "the voltage", 48.0)?, None),
                [_, volts, amps] => (
                    milli(volts, 'V', "the voltage", 48.0)?,
                    Some(milli(amps, 'A', "the current", 10.0)?),
                ),
                _ => return Err("PD:REQ takes a step, a voltage and maybe a current".into()),
            };
            return Ok(Self::Request {
                step,
                millivolts,
                milliamps,
            });
        }
        let command = match head.as_str() {
            "MODEL?" => Self::Model,
            "FW?" => Self::Firmware,
            "SN?" => Self::Serial,
            "STATUS?" => Self::Status,
            "MEAS:VOLT?" => Self::Reading(false, 0),
            "MEAS:CURR?" => Self::Reading(false, 1),
            "MEAS:POW?" => Self::Reading(false, 2),
            "PEAK:VOLT?" => Self::Reading(true, 0),
            "PEAK:CURR?" => Self::Reading(true, 1),
            "PEAK:POW?" => Self::Reading(true, 2),
            "MEAS:CHAR?" => Self::Charge,
            "MEAS:ENER?" => Self::Energy,
            "UPTIME?" => Self::Uptime,
            "INPUT?" => Self::Input,
            "SHUNT?" => Self::Shunt,
            "ACC:RES" => Self::Clear,
            "PD:PDOS?" => Self::Pdos,
            "PD:STEP?" => Self::Step,
            _ => {
                return Err(format!(
                    "{text:?} is not in the WeAct Power Monitor facade dialect"
                ))
            }
        };
        if !rest.is_empty() {
            return Err(format!("{head} takes no argument"));
        }
        Ok(command)
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

fn number(value: f64) -> Value {
    serde_json::Number::from_f64((value * 1e6).round() / 1e6)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn text(value: f64) -> String {
    number(value).to_string()
}

pub struct Facade {
    stream: Option<BoxStream>,
    patience: Duration,
    buffer: Vec<u8>,
    model: String,
    firmware: String,
    serial: String,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Read who it is. Nothing is changed.
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let mut f = Self {
            stream: Some(stream),
            patience,
            buffer: Vec::new(),
            model: String::new(),
            firmware: String::new(),
            serial: String::new(),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        let name = f.text(WHO_AM_I).await?;
        f.model = name.strip_prefix(MAKER).unwrap_or(&name).to_string();
        f.firmware = f.text(VERSION).await?;
        f.serial = f.text(SERIAL).await.unwrap_or_default();
        Ok(f)
    }

    fn stream(&mut self) -> Result<&mut BoxStream> {
        self.stream
            .as_mut()
            .ok_or_else(|| Error::Transport("reconnect the Power Monitor after a failed exchange".into()))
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

    /// Ask and wait for the answer. A broken link drops it; silence drops it too
    /// unless `optional`, as older firmware leaves some queries unanswered.
    async fn ask_within(&mut self, command: u8, wait: Duration, optional: bool) -> Result<Vec<u8>> {
        self.buffer.clear();
        self.send(&query(command)).await?;
        let deadline = Instant::now() + wait;
        let mut chunk = [0u8; 256];
        loop {
            if let Some(data) = take_answer(&mut self.buffer, command) {
                return Ok(data);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let stream = self.stream()?;
            let read = match timeout(left, stream.read(&mut chunk)).await {
                Ok(read) => read,
                Err(_) if optional => {
                    return Err(Error::Unsupported(format!(
                        "the Power Monitor did not answer query {:02X}; its firmware {} may not have it",
                        command | READ,
                        self.firmware
                    )))
                }
                Err(_) => {
                    self.stream = None;
                    return Err(Error::Timeout(wait.as_millis() as u64));
                }
            };
            match read {
                Ok(0) | Err(_) => {
                    self.stream = None;
                    return Err(Error::Transport("the Power Monitor disconnected".into()));
                }
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
            }
        }
    }

    async fn ask(&mut self, command: u8) -> Result<Vec<u8>> {
        self.ask_within(command, self.patience, false).await
    }

    async fn ask_optional(&mut self, command: u8) -> Result<Vec<u8>> {
        self.ask_within(command, OPTIONAL.min(self.patience), true).await
    }

    async fn text(&mut self, command: u8) -> Result<String> {
        let bytes = self.ask(command).await?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    }

    fn refuse(&mut self, code: i32, why: String) {
        self.errors.push_back((code, why));
    }

    async fn pdos(&mut self) -> Result<Value> {
        let counts = self.ask_optional(PDO_COUNTS).await?;
        let mut out = json!({});
        for (key, command, count, size) in [
            ("fixed", FIXED_PDOS, counts[0], 4),
            ("pps", PPS_PDOS, counts[1], 6),
            ("avs", AVS_PDOS, counts[2], 6),
        ] {
            let mut entries = Vec::new();
            if count > 0 {
                let data = self.ask_optional(command).await?;
                for (i, e) in data.chunks_exact(size).enumerate() {
                    let step = i + 1;
                    entries.push(match command {
                        FIXED_PDOS => json!({"step": step, "volts": f64::from(u16_at(e, 0)) / 1000.0, "amps": f64::from(u16_at(e, 2)) / 1000.0}),
                        PPS_PDOS => json!({"step": step, "min_volts": f64::from(u16_at(e, 0)) / 1000.0, "max_volts": f64::from(u16_at(e, 2)) / 1000.0, "amps": f64::from(u16_at(e, 4)) / 1000.0}),
                        _ => json!({"step": step, "min_volts": f64::from(u16_at(e, 0)) / 1000.0, "max_volts": f64::from(u16_at(e, 2)) / 1000.0, "watts": u16_at(e, 4)}),
                    });
                }
            }
            out[key] = Value::Array(entries);
        }
        Ok(out)
    }

    async fn step(&mut self) -> Result<Value> {
        let d = self.ask_optional(PD_STEP_CURRENT).await?;
        Ok(
            json!({"step": d[0], "volts": f64::from(u16_at(&d, 1)) / 1000.0, "amps": f64::from(u16_at(&d, 3)) / 1000.0}),
        )
    }

    /// Ask the source for a PD step and wait until the meter shows it. Refused
    /// unless the meter is fed by a PD source.
    async fn request(&mut self, step: u8, millivolts: u16, milliamps: Option<u16>) -> Result<()> {
        let input = self.ask(INPUT).await?[0];
        if input != 1 {
            self.refuse(
                -221,
                format!(
                    "Settings conflict; the input is {}, not a USB-PD source",
                    input_name(input)
                ),
            );
            return Ok(());
        }
        let mut data = vec![step];
        data.extend_from_slice(&millivolts.to_le_bytes());
        let command = match milliamps {
            Some(ma) => {
                data.extend_from_slice(&ma.to_le_bytes());
                PD_STEP_CURRENT
            }
            None => PD_STEP,
        };
        self.send(&write(command, &data)).await?;
        let deadline = Instant::now() + PD_SETTLE;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            last = self.step().await?;
            if last["step"] == step
                && (last["volts"].as_f64().unwrap_or(0.0) * 1000.0).round() as u16 == millivolts
            {
                return Ok(());
            }
        }
        self.refuse(
            -222,
            format!("Data out of range; the source did not take step {step} at {millivolts} mV; the meter shows {last}"),
        );
        Ok(())
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(Some(match command {
            Command::Model => self.model.clone(),
            Command::Firmware => self.firmware.clone(),
            Command::Serial => self.serial.clone(),
            Command::Reading(peak, which) => {
                let (v, a, w) = readings(&self.ask(if peak { PEAK } else { LIVE }).await?);
                text([v, a, w][which])
            }
            Command::Charge => text(f64::from(u32_at(&self.ask(ENERGY).await?, 0)) / 1000.0),
            Command::Energy => text(f64::from(u32_at(&self.ask(ENERGY).await?, 4)) / 1000.0),
            Command::Uptime => u32_at(&self.ask(UPTIME).await?, 0).to_string(),
            Command::Input => input_name(self.ask(INPUT).await?[0]).into(),
            Command::Shunt => text(f64::from(self.ask(SHUNT).await?[0]) / 1000.0),
            Command::Clear => {
                self.send(&write(CLEAR, &[])).await?;
                // Not answered: read the counters back.
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if self.ask(ENERGY).await?.iter().all(|&b| b == 0) {
                        return Ok(None);
                    }
                }
                self.refuse(
                    -200,
                    "Execution error; the Power Monitor did not clear its counters".into(),
                );
                return Ok(None);
            }
            Command::Status => {
                let (v, a, w) = readings(&self.ask(LIVE).await?);
                let (pv, pa, pw) = readings(&self.ask(PEAK).await?);
                let energy = self.ask(ENERGY).await?;
                let uptime = u32_at(&self.ask(UPTIME).await?, 0);
                let input = input_name(self.ask(INPUT).await?[0]);
                json!({
                    "volts": number(v), "amps": number(a), "watts": number(w),
                    "peak_volts": number(pv), "peak_amps": number(pa), "peak_watts": number(pw),
                    "charge_ah": number(f64::from(u32_at(&energy, 0)) / 1000.0),
                    "energy_wh": number(f64::from(u32_at(&energy, 4)) / 1000.0),
                    "uptime_s": uptime,
                    "input": input,
                })
                .to_string()
            }
            Command::Pdos => self.pdos().await?.to_string(),
            Command::Step => self.step().await?.to_string(),
            Command::Request {
                step,
                millivolts,
                milliamps,
            } => {
                self.request(step, millivolts, milliamps).await?;
                return Ok(None);
            }
        }))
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
            return Err(Error::Unsupported(
                "expected one Power Monitor query at a time".into(),
            ));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await {
            Ok(Some(answer)) => self.responses.push_back(answer),
            Ok(None) => {}
            // A query the firmware does not have: no answer, and the reason in the
            // error queue, like an instrument that rejects a query.
            Err(Error::Unsupported(why)) => self.refuse(-200, format!("Execution error; {why}")),
            Err(e) => return Err(e),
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
        Err(Error::Unsupported("no Power Monitor block access".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    const QUICK: Duration = Duration::from_millis(500);

    fn answer(command: u8, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![command | READ];
        if answer_length(command).is_none() {
            bytes.push(data.len() as u8);
        }
        bytes.extend_from_slice(data);
        bytes.push(END);
        bytes
    }

    async fn request(peer: &mut DuplexStream, len: usize) -> Vec<u8> {
        let mut r = vec![0u8; len];
        peer.read_exact(&mut r).await.unwrap();
        r
    }

    async fn greet(peer: &mut DuplexStream) {
        for (command, data) in [
            (WHO_AM_I, &b"WeAct Studio Power Monitor Mini V1"[..]),
            (VERSION, b"V1.0.0.1_d846b9ad"),
            (SERIAL, b"0123456789AB"),
        ] {
            assert_eq!(request(peer, 2).await, query(command));
            peer.write_all(&answer(command, data)).await.unwrap();
        }
    }

    fn live(mv: u32, tenth_ma: i32, mw: u32) -> Vec<u8> {
        [mv.to_le_bytes(), tenth_ma.to_le_bytes(), mw.to_le_bytes()].concat()
    }

    #[test]
    fn the_manuals_example_is_read() {
        // send: 82 0A, recv: 82 06 27 00 00 | 00 00 00 00 | 00 00 00 00 | 0A
        let mut buffer = vec![0x82, 0x06, 0x27, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0A];
        let data = take_answer(&mut buffer, LIVE).unwrap();
        assert_eq!(readings(&data), (9.99, 0.0, 0.0));
        assert!(buffer.is_empty());
        // A negative current reads as one.
        assert_eq!(readings(&live(5150, -5, 0)).1, -0.0005);
    }

    #[test]
    fn answers_are_found_whole_and_among_noise() {
        // Partial: wait for the rest.
        let mut buffer = answer(UPTIME, &1436u32.to_le_bytes());
        let tail = buffer.split_off(3);
        assert_eq!(take_answer(&mut buffer, UPTIME), None);
        buffer.extend(tail);
        assert_eq!(
            take_answer(&mut buffer, UPTIME),
            Some(1436u32.to_le_bytes().to_vec())
        );
        // A late answer to another query, and a lookalike byte, are skipped.
        let mut buffer = answer(LIVE, &live(5000, 0, 0));
        buffer.extend([0x85, 0x01]);
        buffer.extend(answer(UPTIME, &[9, 0, 0, 0]));
        assert_eq!(take_answer(&mut buffer, UPTIME), Some(vec![9, 0, 0, 0]));
        // Lengths: the name has a length byte, and may hold 0x0A.
        let mut buffer = answer(WHO_AM_I, b"a\nb");
        assert_eq!(take_answer(&mut buffer, WHO_AM_I), Some(b"a\nb".to_vec()));
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(Command::parse("PEAK:CURR?"), Ok(Command::Reading(true, 1)));
        assert_eq!(
            Command::parse("PD:REQ 2 9V"),
            Ok(Command::Request {
                step: 2,
                millivolts: 9000,
                milliamps: None
            })
        );
        assert_eq!(
            Command::parse("PD:REQ 4 5.5 2"),
            Ok(Command::Request {
                step: 4,
                millivolts: 5500,
                milliamps: Some(2000)
            })
        );
        assert!(Command::parse("PD:REQ 0 9").is_err());
        assert!(Command::parse("PD:REQ 1 60").is_err());
        assert!(Command::parse("PD:REQ 1").is_err());
        assert!(Command::parse("MEAS:VOLT? 1").is_err());
        assert!(allowed("ACC:RES") && !allowed("*RST"));
    }

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes()).await.unwrap();
        String::from_utf8(f.read_message(QUICK).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn readings_counters_and_refusals() {
        let (host, mut peer) = duplex(4096);
        let meter = tokio::spawn(async move {
            greet(&mut peer).await;
            assert_eq!(request(&mut peer, 2).await, query(LIVE));
            peer.write_all(&answer(LIVE, &live(5150, 5, 3))).await.unwrap();
            assert_eq!(request(&mut peer, 2).await, query(ENERGY));
            peer.write_all(&answer(ENERGY, &[0xE8, 3, 0, 0, 0x88, 0x13, 0, 0]))
                .await
                .unwrap();
            // Clearing: written, then read back.
            assert_eq!(request(&mut peer, 2).await, write(CLEAR, &[]));
            assert_eq!(request(&mut peer, 2).await, query(ENERGY));
            peer.write_all(&answer(ENERGY, &[0; 8])).await.unwrap();
            // A PD request on a DC input is refused before anything is sent.
            assert_eq!(request(&mut peer, 2).await, query(INPUT));
            peer.write_all(&answer(INPUT, &[3])).await.unwrap();
            // Old firmware leaves the PD queries unanswered.
            assert_eq!(request(&mut peer, 2).await, query(PDO_COUNTS));
            assert_eq!(request(&mut peer, 2).await, query(UPTIME));
            peer.write_all(&answer(UPTIME, &[0x9c, 5, 0, 0])).await.unwrap();
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        assert_eq!(ask(&mut f, "MODEL?").await, MODEL);
        assert_eq!(ask(&mut f, "FW?").await, "V1.0.0.1_d846b9ad");
        assert_eq!(ask(&mut f, "MEAS:VOLT?").await, "5.15");
        assert_eq!(ask(&mut f, "MEAS:CHAR?").await, "1.0");
        f.write_message(b"ACC:RES").await.unwrap();
        assert_eq!(ask(&mut f, "SYST:ERR?").await, "0,\"No error\"");
        f.write_message(b"PD:REQ 2 9").await.unwrap();
        let refused = ask(&mut f, "SYST:ERR?").await;
        assert!(
            refused.starts_with("-221,") && refused.contains("DC"),
            "{refused}"
        );
        f.write_message(b"PD:PDOS?").await.unwrap();
        assert!(f.read_message(QUICK).await.is_err());
        let missing = ask(&mut f, "SYST:ERR?").await;
        assert!(
            missing.starts_with("-200,") && missing.contains("V1.0.0.1"),
            "{missing}"
        );
        // The link is kept after a query the firmware does not have.
        assert_eq!(ask(&mut f, "UPTIME?").await, "1436");
        let _peer = meter.await.unwrap();
    }

    #[tokio::test]
    async fn a_pd_request_waits_until_the_meter_shows_it() {
        let (host, mut peer) = duplex(4096);
        let meter = tokio::spawn(async move {
            greet(&mut peer).await;
            assert_eq!(request(&mut peer, 2).await, query(INPUT));
            peer.write_all(&answer(INPUT, &[1])).await.unwrap();
            assert_eq!(request(&mut peer, 5).await, write(PD_STEP, &[2, 0x28, 0x23]));
            for (step, mv) in [(1u8, 5000u16), (2, 9000)] {
                assert_eq!(request(&mut peer, 2).await, query(PD_STEP_CURRENT));
                let mut d = vec![step];
                d.extend_from_slice(&mv.to_le_bytes());
                d.extend_from_slice(&3000u16.to_le_bytes());
                peer.write_all(&answer(PD_STEP_CURRENT, &d)).await.unwrap();
            }
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        f.write_message(b"PD:REQ 2 9V").await.unwrap();
        assert_eq!(ask(&mut f, "SYST:ERR?").await, "0,\"No error\"");
        let _peer = meter.await.unwrap();
    }

    #[tokio::test]
    async fn silence_on_an_ordinary_query_drops_the_link() {
        let (host, mut peer) = duplex(4096);
        let meter = tokio::spawn(async move {
            greet(&mut peer).await;
            let _ = request(&mut peer, 2).await;
            peer
        });
        let mut f = Facade::connect(Box::new(host), Duration::from_millis(100))
            .await
            .unwrap();
        assert!(matches!(
            f.write_message(b"MEAS:VOLT?").await,
            Err(Error::Timeout(100))
        ));
        let _peer = meter.await.unwrap();
        assert!(matches!(
            f.write_message(b"MEAS:VOLT?").await,
            Err(Error::Transport(_))
        ));
    }
}
