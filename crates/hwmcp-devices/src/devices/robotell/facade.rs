//! The Robotell USB-CAN adapter and those compatible with it, on their USB
//! serial port, and a façade that lets one be driven with text messages like
//! every other instrument.
//!
//! Everything travels in packets of 16 bytes and their sum: identifier, eight
//! data bytes, length, channel, format and type, between AA AA and 55 55, with
//! A5 before any of these three inside. Channel 0 is the CAN bus; on channel FF
//! the identifiers name the adapter's settings, which a remote frame asks for
//! and a data frame changes. The adapter keeps its settings in flash.
//!
//! It is always an active member of the bus: it acknowledges what others send,
//! has no listen-only mode, and does not tell whether what it sent was
//! acknowledged.
//!
//! The façade's dialect; identifiers and masks are decimal:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `SN?` | `USB-CAN` and the adapter's serial number |
//! | `STATUS?` | settings and counters, as JSON |
//! | `BITRATE <bits/s>` | speed of the bus |
//! | `RETRANSMIT ON\|OFF` | send again what nobody acknowledged |
//! | `RECOVERY ON\|OFF` | come back by itself after too many errors |
//! | `FILTER?` | the fourteen filters, as JSON |
//! | `FILTER <n> <STD\|EXT> <id> <mask>`, `FILTER <n> OFF` | set one |
//! | `FILTER:ALL` | let everything through |
//! | `SEND <STD\|EXT> <id> [<hex>]` | send a data frame |
//! | `SEND:REMOTE <STD\|EXT> <id> <length>` | send a remote frame |
//! | `RECEIVE? <count> <ms>` | frames that came in, as JSON |
//! | `CLEAR` | forget the frames that came in |
//!
//! Protocol facts follow the python-can project and the published firmware of a
//! compatible adapter (sanjuruk/usb2can-stm32-mdk-firmware, MIT).
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

const HEAD: u8 = 0xAA;
const TAIL: u8 = 0x55;
const ESCAPE: u8 = 0xA5;
/// The channel of the adapter's settings.
pub const SETTINGS: u8 = 0xFF;

// Settings, by their identifier.
pub const RETRANSMIT: u32 = 0x01FF_FEA0;
pub const RECOVERY: u32 = 0x01FF_FEB0;
pub const BITRATE: u32 = 0x01FF_FED0;
pub const FILTER: u32 = 0x01FF_FEE0;
pub const SERIAL1: u32 = 0x01FF_FFF0;
pub const SERIAL2: u32 = 0x01FF_FFF1;

pub const FILTERS: u32 = 14;
pub const FILTER_ON: u32 = 0x8000_0000;
pub const FILTER_EXTENDED: u32 = 0x4000_0000;
const EXTENDED_IDS: u32 = 0x1FFF_FFFF;

/// Speeds the usual CAN tools offer.
const BITRATES: [u32; 9] = [
    10_000, 20_000, 50_000, 100_000, 125_000, 250_000, 500_000, 800_000, 1_000_000,
];
/// Frames kept until they are asked for; the oldest go first.
const KEPT: usize = 10_000;
/// Most frames one `RECEIVE?` returns.
pub const MAX_FRAMES: usize = 1000;
/// How long the adapter may take to answer.
const ANSWER: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub data: [u8; 8],
    pub length: u8,
    pub channel: u8,
    pub extended: bool,
    pub remote: bool,
}

impl Frame {
    /// As it goes over the serial port.
    pub fn packet(&self) -> Vec<u8> {
        let mut bytes = self.id.to_le_bytes().to_vec();
        bytes.extend(self.data);
        bytes.extend([
            self.length,
            self.channel,
            u8::from(self.extended),
            u8::from(self.remote),
        ]);
        bytes.push(bytes.iter().fold(0, |sum, b| sum.wrapping_add(*b)));
        let mut packet = vec![HEAD, HEAD];
        for byte in bytes {
            if matches!(byte, HEAD | TAIL | ESCAPE) {
                packet.push(ESCAPE);
            }
            packet.push(byte);
        }
        packet.extend([TAIL, TAIL]);
        packet
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let (sum, body) = bytes.split_last()?;
        if body.len() != 16 || body.iter().fold(0u8, |s, b| s.wrapping_add(*b)) != *sum {
            return None;
        }
        Some(Self {
            id: u32::from_le_bytes(body[..4].try_into().ok()?),
            data: body[4..12].try_into().ok()?,
            length: body[12].min(8),
            channel: body[13],
            extended: body[14] == 1,
            remote: body[15] == 1,
        })
    }

    /// The first four data bytes as a number, as most settings have it.
    pub fn number(&self) -> u32 {
        u32::from_le_bytes([self.data[0], self.data[1], self.data[2], self.data[3]])
    }
}

/// Finds packets in a stream of bytes.
#[derive(Default)]
pub struct Decoder {
    inside: bool,
    escaped: bool,
    /// The unescaped marker just before, if any.
    last: u8,
    bytes: Vec<u8>,
}

impl Decoder {
    /// `Some(None)`: a packet that is damaged.
    pub fn feed(&mut self, byte: u8) -> Option<Option<Frame>> {
        if self.escaped {
            self.escaped = false;
            self.last = 0;
            self.bytes.push(byte);
            return None;
        }
        match byte {
            HEAD if self.last == HEAD => {
                self.inside = true;
                self.last = 0;
                self.bytes.clear();
            }
            TAIL if self.inside && self.last == TAIL => {
                self.inside = false;
                self.last = 0;
                return Some(Frame::parse(&self.bytes));
            }
            HEAD | TAIL => self.last = byte,
            ESCAPE if self.inside => self.escaped = true,
            _ => {
                self.last = 0;
                if self.inside {
                    self.bytes.push(byte);
                }
            }
        }
        if self.bytes.len() > 17 {
            self.inside = false;
            self.bytes.clear();
            return Some(None);
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Model,
    Serial,
    Status,
    Bitrate(u32),
    Retransmit(bool),
    Recovery(bool),
    Filters,
    /// The filter's two numbers: identifier with its flags, and mask.
    Filter(u32, [u32; 2]),
    AllThrough,
    Send(Frame),
    Receive {
        count: usize,
        wait: Duration,
    },
    Clear,
}

/// What a filter that is off holds.
const OFF: [u32; 2] = [EXTENDED_IDS, EXTENDED_IDS];

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let number = |s: &str, range: RangeInclusive<u32>, what: &str| {
            s.parse::<u32>()
                .ok()
                .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
                .filter(|n| range.contains(n))
                .ok_or_else(|| {
                    format!(
                        "{what} {s:?} is not a number from {} to {}",
                        range.start(),
                        range.end()
                    )
                })
        };
        let format = |s: &str| match s {
            "STD" => Ok((false, 0x7FF)),
            "EXT" => Ok((true, EXTENDED_IDS)),
            _ => Err(format!("{s:?} is not STD or EXT")),
        };
        let switch = |s: &str| match s {
            "ON" => Ok(true),
            "OFF" => Ok(false),
            _ => Err(format!("{s:?} is not ON or OFF")),
        };
        let frame = |kind: &str, id: &str| -> std::result::Result<Frame, String> {
            let (extended, highest) = format(kind)?;
            Ok(Frame {
                id: number(id, 0..=highest, "identifier")?,
                data: [0; 8],
                length: 0,
                channel: 0,
                extended,
                remote: false,
            })
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["SN?"] => Self::Serial,
            ["STATUS?"] => Self::Status,
            ["BITRATE", rate] => {
                let rate = number(rate, 10_000..=1_000_000, "bit rate")?;
                if !BITRATES.contains(&rate) {
                    return Err(format!("{rate} bit/s is not one of {BITRATES:?}"));
                }
                Self::Bitrate(rate)
            }
            ["RETRANSMIT", state] => Self::Retransmit(switch(state)?),
            ["RECOVERY", state] => Self::Recovery(switch(state)?),
            ["FILTER?"] => Self::Filters,
            ["FILTER", n, "OFF"] => Self::Filter(number(n, 0..=FILTERS - 1, "filter")?, OFF),
            ["FILTER", n, kind, id, mask] => {
                let (extended, highest) = format(kind)?;
                let id = number(id, 0..=highest, "identifier")?;
                let mask = number(mask, 0..=highest, "mask")?;
                let flags = FILTER_ON | if extended { FILTER_EXTENDED } else { 0 };
                Self::Filter(number(n, 0..=FILTERS - 1, "filter")?, [id | flags, mask])
            }
            ["FILTER:ALL"] => Self::AllThrough,
            ["SEND", kind, id] => Self::Send(frame(kind, id)?),
            ["SEND", kind, id, hex] => {
                let digits = hex.as_bytes();
                if digits.len() % 2 != 0 || !digits.iter().all(u8::is_ascii_hexdigit) || digits.len() > 16 {
                    return Err(format!("{hex:?} is not a string of up to 8 hex bytes"));
                }
                let mut frame = frame(kind, id)?;
                frame.length = (hex.len() / 2) as u8;
                for (i, byte) in frame.data.iter_mut().take(hex.len() / 2).enumerate() {
                    *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
                }
                Self::Send(frame)
            }
            ["SEND:REMOTE", kind, id, length] => Self::Send(Frame {
                length: number(length, 0..=8, "length")? as u8,
                remote: true,
                ..frame(kind, id)?
            }),
            ["RECEIVE?", count, ms] => Self::Receive {
                count: number(count, 1..=MAX_FRAMES as u32, "count")? as usize,
                wait: Duration::from_millis(number(ms, 1..=3000, "time")?.into()),
            },
            ["CLEAR"] => Self::Clear,
            _ => return Err(format!("{text:?} is not a Robotell USB-CAN facade command")),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// What the reading task has seen.
#[derive(Default)]
struct Seen {
    frames: VecDeque<(Duration, Frame)>,
    received: u64,
    dropped: u64,
    damaged: u64,
    /// Why nothing more will come.
    failure: Option<String>,
}

struct Shared {
    seen: Mutex<Seen>,
    news: Notify,
}

impl Shared {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Sort what comes in: settings to `settings`, frames of the bus into `shared`.
async fn listen(
    mut stream: ReadHalf<BoxStream>,
    shared: Arc<Shared>,
    settings: mpsc::UnboundedSender<Frame>,
) {
    let started = Instant::now();
    let mut decoder = Decoder::default();
    let mut chunk = [0u8; 1024];
    let failure = loop {
        let n = match stream.read(&mut chunk).await {
            Ok(0) => break "the adapter disconnected".to_string(),
            Ok(n) => n,
            Err(e) => break e.to_string(),
        };
        let mut seen = shared.seen();
        for packet in chunk[..n].iter().filter_map(|b| decoder.feed(*b)) {
            match packet {
                None => seen.damaged += 1,
                Some(frame) if frame.channel == SETTINGS => drop(settings.send(frame)),
                Some(frame) => {
                    seen.received += 1;
                    if seen.frames.len() == KEPT {
                        seen.frames.pop_front();
                        seen.dropped += 1;
                    }
                    seen.frames.push_back((started.elapsed(), frame));
                }
            }
        }
        drop(seen);
        shared.news.notify_one();
    };
    shared.seen().failure = Some(failure);
    shared.news.notify_one();
}

/// Why a command stopped: a broken link, or a refusal that leaves the link usable.
enum Stop {
    Link(Error),
    Refused(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Link(e)
    }
}

pub struct Facade {
    /// Gone after closing.
    link: Option<(WriteHalf<BoxStream>, JoinHandle<()>)>,
    settings: mpsc::UnboundedReceiver<Frame>,
    shared: Arc<Shared>,
    serial: String,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Read the serial number, which shows that this is such an adapter.
    /// Nothing is changed or sent to the bus.
    pub async fn connect(stream: BoxStream) -> Result<Self> {
        let (read, write) = tokio::io::split(stream);
        let shared = Arc::new(Shared {
            seen: Mutex::default(),
            news: Notify::new(),
        });
        let (sender, settings) = mpsc::unbounded_channel();
        let task = tokio::spawn(listen(read, shared.clone(), sender));
        let mut f = Self {
            link: Some((write, task)),
            settings,
            shared,
            serial: String::new(),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        let (Some(first), Some(second)) = (f.ask(SERIAL1).await?, f.ask(SERIAL2).await?) else {
            return Err(Error::Transport(
                "no Robotell USB-CAN adapter answered; is this its port, and its speed 115200?".into(),
            ));
        };
        f.serial = first
            .data
            .iter()
            .chain(&second.data[..4])
            .map(|b| format!("{b:02X}"))
            .collect();
        Ok(f)
    }

    async fn send(&mut self, frame: Frame) -> Result<()> {
        if let Some(why) = self.shared.seen().failure.clone() {
            return Err(Error::Transport(format!("{why}; reconnect it")));
        }
        let Some((write, _)) = &mut self.link else {
            return Err(Error::Transport("the USB-CAN adapter is closed".into()));
        };
        timeout(Duration::from_secs(2), write.write_all(&frame.packet()))
            .await
            .map_err(|_| Error::Timeout(2000))?
            .map_err(|e| Error::Transport(e.to_string()))
    }

    async fn setting(&mut self, id: u32, data: [u8; 8], remote: bool) -> Result<()> {
        self.send(Frame {
            id,
            data,
            length: 8,
            channel: SETTINGS,
            extended: true,
            remote,
        })
        .await
    }

    /// Ask for a setting. `None`: no answer.
    async fn ask(&mut self, id: u32) -> Result<Option<Frame>> {
        while self.settings.try_recv().is_ok() {}
        self.setting(id, [0; 8], true).await?;
        let deadline = Instant::now() + ANSWER;
        while let Ok(Some(frame)) = tokio::time::timeout_at(deadline, self.settings.recv()).await {
            if frame.id == id {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }

    async fn read(&mut self, id: u32) -> std::result::Result<Frame, Stop> {
        // A setting that was just written may keep the adapter busy.
        for _ in 0..3 {
            if let Some(frame) = self.ask(id).await? {
                return Ok(frame);
            }
        }
        Err(Stop::Refused(format!(
            "the adapter did not answer for setting {id:08X}"
        )))
    }

    /// Change a setting if it is not so already, as each change is written to
    /// flash, and read it back. `size`: how many of the bytes count.
    async fn change(&mut self, id: u32, data: [u8; 8], size: usize) -> std::result::Result<(), Stop> {
        if self.read(id).await?.data[..size] == data[..size] {
            return Ok(());
        }
        self.setting(id, data, false).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = self.read(id).await?;
        if now.data[..size] == data[..size] {
            return Ok(());
        }
        Err(Stop::Refused(format!(
            "the adapter did not take the setting; it has {:02X?}",
            &now.data[..size]
        )))
    }

    async fn change_filter(&mut self, n: u32, [id, mask]: [u32; 2]) -> std::result::Result<(), Stop> {
        let mut data = [0; 8];
        data[..4].copy_from_slice(&id.to_le_bytes());
        data[4..].copy_from_slice(&mask.to_le_bytes());
        // Of a filter that is off, only that counts.
        if id & FILTER_ON == 0 && self.read(FILTER + n).await?.number() & FILTER_ON == 0 {
            return Ok(());
        }
        self.change(FILTER + n, data, 8).await
    }

    async fn filters(&mut self) -> std::result::Result<Value, Stop> {
        let mut out = Vec::new();
        for n in 0..FILTERS {
            let frame = self.read(FILTER + n).await?;
            let id = frame.number();
            if id & FILTER_ON == 0 {
                out.push(json!({"filter": n, "on": false}));
                continue;
            }
            let mask = u32::from_le_bytes([frame.data[4], frame.data[5], frame.data[6], frame.data[7]]);
            out.push(json!({
                "filter": n,
                "on": true,
                "format": if id & FILTER_EXTENDED == 0 { "STD" } else { "EXT" },
                "id": id & EXTENDED_IDS,
                "mask": mask & EXTENDED_IDS,
            }));
        }
        Ok(Value::Array(out))
    }

    async fn receive(&mut self, count: usize, wait: Duration) -> Result<Value> {
        let deadline = Instant::now() + wait;
        loop {
            {
                let mut seen = self.shared.seen();
                let over = Instant::now() >= deadline;
                if seen.frames.is_empty() {
                    if let Some(why) = &seen.failure {
                        return Err(Error::Transport(format!("{why}; reconnect it")));
                    }
                }
                if seen.frames.len() >= count || over || seen.failure.is_some() {
                    let n = count.min(seen.frames.len());
                    let frames: Vec<Value> = seen.frames.drain(..n).map(|(at, f)| shown(at, &f)).collect();
                    return Ok(
                        json!({"frames": frames, "waiting": seen.frames.len(), "dropped": seen.dropped}),
                    );
                }
            }
            let _ = tokio::time::timeout_at(deadline, self.shared.news.notified()).await;
        }
    }

    async fn status(&mut self) -> std::result::Result<Value, Stop> {
        let bitrate = self.read(BITRATE).await?.number();
        let retransmit = self.read(RETRANSMIT).await?.data[0] != 0;
        let recovery = self.read(RECOVERY).await?.data[0] != 0;
        let seen = self.shared.seen();
        Ok(json!({
            "bitrate": bitrate,
            "retransmit": retransmit,
            "recovery": recovery,
            "received": seen.received,
            "waiting": seen.frames.len(),
            "dropped": seen.dropped,
            "damaged": seen.damaged,
        }))
    }

    async fn run(&mut self, command: Command) -> std::result::Result<Option<String>, Stop> {
        let one = |on: bool| [u8::from(on), 0, 0, 0, 0, 0, 0, 0];
        match command {
            Command::Model => return Ok(Some("USB-CAN".into())),
            Command::Serial => return Ok(Some(self.serial.clone())),
            Command::Status => return Ok(Some(self.status().await?.to_string())),
            Command::Filters => return Ok(Some(self.filters().await?.to_string())),
            Command::Receive { count, wait } => {
                return Ok(Some(self.receive(count, wait).await?.to_string()));
            }
            Command::Bitrate(rate) => {
                let mut data = [0; 8];
                data[..4].copy_from_slice(&rate.to_le_bytes());
                self.change(BITRATE, data, 4).await?;
            }
            Command::Retransmit(on) => self.change(RETRANSMIT, one(on), 1).await?,
            Command::Recovery(on) => self.change(RECOVERY, one(on), 1).await?,
            Command::Filter(n, filter) => self.change_filter(n, filter).await?,
            Command::AllThrough => {
                self.change_filter(0, [FILTER_ON, 0]).await?;
                self.change_filter(1, [FILTER_ON | FILTER_EXTENDED, 0]).await?;
            }
            Command::Send(frame) => self.send(frame).await?,
            Command::Clear => self.shared.seen().frames.clear(),
        }
        Ok(None)
    }
}

fn shown(at: Duration, f: &Frame) -> Value {
    let mut out = json!({
        "seconds": (at.as_secs_f64() * 1000.0).round() / 1000.0,
        "format": if f.extended { "EXT" } else { "STD" },
        "id": f.id,
        "id_hex": if f.extended { format!("{:08X}", f.id) } else { format!("{:03X}", f.id) },
        "length": f.length,
    });
    if f.remote {
        out["remote"] = json!(true);
    } else {
        let data = &f.data[..usize::from(f.length)];
        out["data"] = json!(data.iter().map(|b| format!("{b:02X}")).collect::<String>());
    }
    out
}

impl Drop for Facade {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.link {
            task.abort();
        }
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
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await {
            Ok(Some(answer)) => self.responses.push_back(answer),
            Ok(None) => {}
            Err(Stop::Refused(why)) => self.errors.push_back((-200, format!("Execution error; {why}"))),
            Err(Stop::Link(e)) => return Err(e),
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
        Err(Error::Unsupported("no USB-CAN block access".into()))
    }

    /// Let go of the port, which the reading task holds too.
    async fn shut_down(&mut self) -> Result<()> {
        if let Some((_, task)) = self.link.take() {
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<Option<Frame>> {
        let mut decoder = Decoder::default();
        bytes.iter().filter_map(|b| decoder.feed(*b)).collect()
    }

    /// Identifier 0x123456, extended, with every byte that needs an escape.
    const ESCAPED: [u8; 27] = [
        0xAA, 0xAA, 0x56, 0x34, 0x12, 0x00, 0xA5, 0xAA, 0xA5, 0xA5, 0xA5, 0x55, 0xA5, 0x55, 0xA5, 0xA5, 0xA5,
        0xAA, 0x00, 0x00, 0x06, 0x00, 0x01, 0x00, 0xEB, 0x55, 0x55,
    ];

    #[test]
    fn packets_are_built_and_read_with_their_escapes() {
        let Ok(Command::Send(frame)) = Command::parse("SEND EXT 1193046 AAA55555A5AA") else {
            panic!()
        };
        assert_eq!(frame.packet(), ESCAPED);
        assert_eq!(decode(&ESCAPED), [Some(frame)]);
        // After rubbish, and a packet that was cut off.
        let stream = [&[0x11, 0xAA, 0x22][..], &ESCAPED[..8], &ESCAPED, &ESCAPED].concat();
        assert_eq!(decode(&stream), [Some(frame), Some(frame)]);
        let mut damaged = ESCAPED;
        damaged[2] ^= 1;
        assert_eq!(decode(&damaged), [None]);
    }

    #[test]
    fn a_real_adapters_answer_is_read() {
        // Bit rate, from an adapter with a CP2102.
        let answer = [
            0xAA, 0xAA, 0xD0, 0xFE, 0xFF, 0x01, 0x20, 0xA1, 0x07, 0x00, 0x97, 0x28, 0x00, 0x08, 0x08, 0xFF,
            0x01, 0x00, 0x65, 0x55, 0x55,
        ];
        let frame = decode(&answer)[0].unwrap();
        assert_eq!(
            (frame.id, frame.number(), frame.channel),
            (BITRATE, 500_000, SETTINGS)
        );
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("FILTER 3 EXT 256 511"),
            Ok(Command::Filter(3, [0xC000_0100, 511]))
        );
        for bad in [
            "SEND STD 2048 00",
            "SEND EXT 536870912",
            "SEND STD 1 000102030405060708",
            "SEND STD 1 0",
            "SEND:REMOTE STD 1 9",
            "BITRATE 123456",
            "FILTER 14 OFF",
            "FILTER 0 STD 1 4096",
            "RECEIVE? 0 10",
            "RETRANSMIT 1",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }
}
