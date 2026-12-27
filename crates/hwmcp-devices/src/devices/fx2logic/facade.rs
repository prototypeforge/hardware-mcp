//! The inexpensive 8-channel, 24 MHz logic analyzers built around a Cypress
//! FX2LP (CY7C68013A), and a façade that lets them be driven with text messages
//! like every other instrument.
//!
//! They are a USB chip with eight wires and carry no program; most show the USB
//! ids of the original Saleae Logic, 0925:3881. Connecting puts a small program
//! into the chip's RAM ([`firmware`]), which is gone when it is unplugged. The
//! samples arrive as a stream on bulk endpoint 0x86, one byte for all channels,
//! and are looked at here ([`decode`]).
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `VERS?` | what it is, and the chip's USB release number |
//! | `STATUS?` | rate and what the kept capture holds, as JSON |
//! | `RATE <hz>`, `RATE?` | samples per second |
//! | `LEV?` | the level of every input now, as JSON |
//! | `CAP:TIME? <s>` | record for a time |
//! | `CAP:EDGE? <RISING/FALLING>,<channel>,<before>,<after>,<wait>` | record around an edge |
//! | `CAP:PULS? <HIGH/LOW>,<channel>,<min>,<max>,<before>,<after>,<wait>` | record around a pulse |
//! | `CAP:DISC` | drop the capture |
//! | `EDGE:STAT? <channel>`, `EDGE:LIST? <channel>,<from>,<count>` | what a channel did |
//! | `DEC:I2C? <sda>,<scl>,<from>,<count>` | decoded I2C |
//! | `DEC:SPI? <clock>,<mosi>,<miso>,<enable>,<mode>,<bits>,<from>,<count>` | decoded SPI; -1 for no channel |
//! | `DEC:SER? <channel>,<baud>,<bits>,<parity>,<inverted>,<from>,<count>` | decoded serial data |
//! | `WATCH <channel>`, `WIND <s>`, and with `?` | what the measurements look at |
//! | `MEAS:FREQ?`, `MEAS:DUTY?` | from a short capture of their own |

pub mod decode;
pub mod firmware;

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{Transport, VendorUsb, VendorUsbId};
use serde_json::{json, Value};

use decode::{Capture, Page, Parity, Serial, Spi};

/// The original Saleae Logic, whose ids the copies use, and an FX2LP without any ids of its own.
pub const IDS: [(u16, u16); 2] = [(0x0925, 0x3881), (0x04B4, 0x8613)];
/// The chip's own request to read and write its RAM, and the register that holds its processor.
pub const LOAD: u8 = 0xA0;
pub const CPUCS: u16 = 0xE600;

/// Samples per second: fractions of the chip's 48 MHz.
pub const RATES: [u32; 14] = [
    50_000, 100_000, 200_000, 250_000, 500_000, 1_000_000, 2_000_000, 3_000_000, 4_000_000, 6_000_000,
    8_000_000, 12_000_000, 16_000_000, 24_000_000,
];
const DEFAULT_RATE: u32 = 1_000_000;
/// Most samples one capture keeps; each takes a byte.
pub const MAX_SAMPLES: usize = 64 << 20;
pub const MAX_SECONDS: f64 = 60.0;
const MAX_ITEMS: usize = 2000;

const PATIENCE: Duration = Duration::from_millis(1000);
/// Size of the chip's USB packets.
const PACKET: usize = 512;
/// USB transfers waiting for data at any time.
const QUEUE: usize = 32;

pub fn usb_id(serial: Option<String>) -> VendorUsbId {
    VendorUsbId {
        ids: IDS.to_vec(),
        serial,
        interface: 0,
        alternate: 1,
        bulk_in: 0x86,
        bulk_out: None,
        packet: PACKET,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trigger {
    Edge { rising: bool },
    Pulse { high: bool, min: f64, max: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Decode {
    I2c { sda: u8, scl: u8 },
    Spi(Spi),
    Serial(Serial),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Version,
    Status,
    Rate(Option<u32>),
    Levels,
    Timed(f64),
    Triggered {
        trigger: Trigger,
        channel: u8,
        before: f64,
        after: f64,
        wait: f64,
    },
    Discard,
    EdgeStats(u8),
    EdgeList {
        channel: u8,
        from: u64,
        count: usize,
    },
    Decode {
        what: Decode,
        from: u64,
        count: usize,
    },
    Watch(Option<u8>),
    Window(Option<f64>),
    Frequency,
    Duty,
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let text = text.trim();
        let (head, rest) = text.split_once(' ').unwrap_or((text, ""));
        let args: Vec<&str> = rest.split(',').map(str::trim).filter(|a| !a.is_empty()).collect();
        let bad = || format!("{text:?} is not a command of the FX2 logic analyzer facade");
        let int = |i: usize| args[i].parse::<u32>().map_err(|_| bad());
        let real = |i: usize| {
            args[i]
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(bad)
        };
        let channel = |i: usize| match args[i].parse::<u8>() {
            Ok(c) if c < 8 => Ok(c),
            _ => Err("the analyzer has channels 0 to 7".to_string()),
        };
        let optional = |i: usize| {
            if args[i] == "-1" {
                Ok(None)
            } else {
                channel(i).map(Some)
            }
        };
        let within = |i: usize, range: std::ops::RangeInclusive<u32>, what: &str| match int(i)? {
            n if range.contains(&n) => Ok(n),
            _ => Err(format!("{what} must be {} to {}", range.start(), range.end())),
        };
        let count = |i: usize| within(i, 1..=MAX_ITEMS as u32, "the number of items").map(|n| n as usize);
        let from = |i: usize| int(i).map(u64::from);
        let triggered = |trigger, first: usize| {
            let (before, after, wait) = (real(first)?, real(first + 1)?, real(first + 2)?);
            if before < 0.0 || after <= 0.0 || wait <= 0.0 || before.max(after).max(wait) > MAX_SECONDS {
                return Err(format!(
                    "trigger times must be positive and at most {MAX_SECONDS} s"
                ));
            }
            Ok(Self::Triggered {
                trigger,
                channel: channel(1)?,
                before,
                after,
                wait,
            })
        };
        Ok(match (head, args.len()) {
            ("MODEL?", 0) => Self::Model,
            ("VERS?", 0) => Self::Version,
            ("STATUS?", 0) => Self::Status,
            ("RATE?", 0) => Self::Rate(None),
            ("RATE", 1) => match real(0)? {
                rate if RATES.iter().any(|r| f64::from(*r) == rate) => Self::Rate(Some(rate as u32)),
                rate => {
                    return Err(format!(
                        "{rate} samples/s is not possible; choose one of {RATES:?}"
                    ))
                }
            },
            ("LEV?", 0) => Self::Levels,
            ("CAP:TIME?", 1) => match real(0)? {
                s if s > 0.0 && s <= MAX_SECONDS => Self::Timed(s),
                _ => return Err(format!("a capture takes up to {MAX_SECONDS} s")),
            },
            ("CAP:EDGE?", 5) => {
                let rising = match args[0] {
                    "RISING" => true,
                    "FALLING" => false,
                    _ => return Err(bad()),
                };
                triggered(Trigger::Edge { rising }, 2)?
            }
            ("CAP:PULS?", 7) => {
                let high = match args[0] {
                    "HIGH" => true,
                    "LOW" => false,
                    _ => return Err(bad()),
                };
                let (min, max) = (real(2)?, real(3)?);
                if !(0.0 <= min && min < max) {
                    return Err("a pulse trigger needs 0 <= min < max".into());
                }
                triggered(Trigger::Pulse { high, min, max }, 4)?
            }
            ("CAP:DISC", 0) => Self::Discard,
            ("EDGE:STAT?", 1) => Self::EdgeStats(channel(0)?),
            ("EDGE:LIST?", 3) => Self::EdgeList {
                channel: channel(0)?,
                from: from(1)?,
                count: count(2)?,
            },
            ("DEC:I2C?", 4) => {
                let (sda, scl) = (channel(0)?, channel(1)?);
                Self::Decode {
                    what: Decode::I2c { sda, scl },
                    from: from(2)?,
                    count: count(3)?,
                }
            }
            ("DEC:SPI?", 8) => {
                let spi = Spi {
                    clock: channel(0)?,
                    mosi: optional(1)?,
                    miso: optional(2)?,
                    enable: optional(3)?,
                    mode: within(4, 0..=3, "the SPI mode")? as u8,
                    bits: within(5, 1..=64, "bits per transfer")?,
                };
                Self::Decode {
                    what: Decode::Spi(spi),
                    from: from(6)?,
                    count: count(7)?,
                }
            }
            ("DEC:SER?", 7) => Self::Decode {
                what: Decode::Serial(Serial {
                    channel: channel(0)?,
                    baud: within(1, 1..=24_000_000, "the baud rate")?,
                    bits: within(2, 1..=64, "data bits")?,
                    parity: match args[3] {
                        "NONE" => Parity::None,
                        "EVEN" => Parity::Even,
                        "ODD" => Parity::Odd,
                        _ => return Err(bad()),
                    },
                    inverted: match args[4] {
                        "0" | "OFF" => false,
                        "1" | "ON" => true,
                        _ => return Err(bad()),
                    },
                }),
                from: from(5)?,
                count: count(6)?,
            },
            ("WATCH?", 0) => Self::Watch(None),
            ("WATCH", 1) => Self::Watch(Some(channel(0)?)),
            ("WIND?", 0) => Self::Window(None),
            ("WIND", 1) => match real(0)? {
                s if (0.001..=5.0).contains(&s) => Self::Window(Some(s)),
                _ => return Err("the window must be 1 ms to 5 s".into()),
            },
            ("MEAS:FREQ?", 0) => Self::Frequency,
            ("MEAS:DUTY?", 0) => Self::Duty,
            _ => return Err(bad()),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Protocol(why.into()))
}

/// Looks for the trigger in samples as they come.
struct Watcher {
    trigger: Trigger,
    channel: u8,
    rate: f64,
    seen: usize,
    level: Option<bool>,
    last_edge: Option<usize>,
}

impl Watcher {
    /// The number of the sample at which the trigger came, counted from the first sample.
    fn look(&mut self, samples: &[u8]) -> Option<usize> {
        for sample in samples {
            let level = sample >> self.channel & 1 == 1;
            let at = self.seen;
            self.seen += 1;
            if self.level.replace(level).is_none_or(|before| before == level) {
                continue;
            }
            let since = self.last_edge.replace(at);
            match self.trigger {
                Trigger::Edge { rising } if rising == level => return Some(at),
                // A pulse is over, if it is one of which the beginning was seen.
                Trigger::Pulse { high, min, max } if high != level => {
                    let width = since.map(|s| (at - s) as f64 / self.rate);
                    if width.is_some_and(|w| w >= min && w <= max) {
                        return Some(at);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// What to record, in samples.
struct Plan {
    trigger: Option<(Trigger, u8)>,
    before: usize,
    after: usize,
    wait: usize,
}

pub struct Facade {
    usb: Box<dyn VendorUsb>,
    rate: u32,
    capture: Option<Capture>,
    watch: u8,
    window: f64,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Put the program in the chip and see that it is there. Nothing is sampled yet.
    pub async fn connect(usb: Box<dyn VendorUsb>) -> Result<Self> {
        let mut f = Self {
            usb,
            rate: DEFAULT_RATE,
            capture: None,
            watch: 0,
            window: 0.1,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        if f.usb.packet_size() < PACKET {
            return Err(Error::Unsupported(
                "the logic analyzer is connected at full speed, 12 Mbit/s; it needs a USB 2.0 high-speed port"
                    .into(),
            ));
        }
        let program = firmware::idle();
        f.load(&program).await?;
        let length = program.len() as u16;
        let there = f.usb.control_in(LOAD, 0, 0, length, PATIENCE).await?;
        if there != program {
            return refused("the device does not keep what is loaded into it; it is not an FX2LP");
        }
        f.run().await?;
        Ok(f)
    }

    async fn hold(&mut self) -> Result<()> {
        self.usb.control_write(LOAD, CPUCS, 0, &[1], PATIENCE).await
    }

    async fn run(&mut self) -> Result<()> {
        self.usb.control_write(LOAD, CPUCS, 0, &[0], PATIENCE).await
    }

    /// Stop the processor and give it a new program.
    async fn load(&mut self, program: &[u8]) -> Result<()> {
        self.hold().await?;
        self.usb.control_write(LOAD, 0, 0, program, PATIENCE).await
    }

    async fn record(&mut self, rate: u32, plan: &Plan) -> Result<Capture> {
        if plan.before + plan.after > MAX_SAMPLES {
            return refused(format!(
                "that is more than the {MAX_SAMPLES} samples a capture can hold, {:.1} s at {rate} samples/s; \
                 record less or lower rate.digital",
                MAX_SAMPLES as f64 / f64::from(rate)
            ));
        }
        // The buffers in the chip are empty here: the idle program ran last. Reading is
        // set up before it samples, as they hold no more than 85 us of the highest rate.
        self.load(&firmware::sampler(firmware::CLOCK / rate)).await?;
        // About 20 ms a transfer, but whole packets.
        let size = (rate as usize / 50)
            .next_multiple_of(PACKET)
            .clamp(PACKET, 64 * 1024);
        self.usb.stream_start(QUEUE, size).await?;
        let outcome = match self.run().await {
            Ok(()) => self.collect(rate, plan, size).await,
            Err(e) => Err(e),
        };
        self.usb.stream_stop().await?;
        self.load(&firmware::idle()).await?;
        self.run().await?;
        // The program needs well under a millisecond to empty the buffers.
        tokio::time::sleep(Duration::from_millis(2)).await;
        outcome
    }

    async fn collect(&mut self, rate: u32, plan: &Plan, size: usize) -> Result<Capture> {
        let patience = PATIENCE + Duration::from_secs_f64(size as f64 / f64::from(rate));
        let mut watcher = plan.trigger.map(|(trigger, channel)| Watcher {
            trigger,
            channel,
            rate: f64::from(rate),
            seen: 0,
            level: None,
            last_edge: None,
        });
        // Without a trigger the first sample is time zero.
        let mut zero = plan.trigger.is_none().then_some(0);
        let mut samples: Vec<u8> = Vec::new();
        // How many samples before the first in `samples` were let go.
        let mut gone = 0;
        loop {
            let end = gone + samples.len();
            if let Some(zero) = zero {
                if end >= zero + plan.after {
                    let first = zero.saturating_sub(plan.before).max(gone);
                    samples.truncate(zero + plan.after - gone);
                    samples.drain(..first - gone);
                    return Ok(Capture {
                        samples,
                        rate,
                        zero: zero - first,
                    });
                }
            } else if end >= plan.wait {
                let still = watcher.as_ref().is_some_and(|w| w.last_edge.is_none());
                let level = watcher.as_ref().and_then(|w| w.level).unwrap_or_default();
                let what = match (still, level) {
                    (true, true) => "the line stayed high",
                    (true, false) => "the line stayed low",
                    _ => "the line moved, but not like that",
                };
                return refused(format!(
                    "the trigger did not come within {} s: {what}",
                    plan.wait as f64 / f64::from(rate)
                ));
            }
            let chunk = match self.usb.stream_next(patience).await {
                Ok(chunk) => chunk,
                Err(Error::Timeout(_)) if end == 0 => {
                    return refused(
                        "the analyzer sends no samples; unplug it, plug it in again and reconnect",
                    )
                }
                Err(Error::Timeout(_)) => {
                    return refused(format!(
                        "the computer did not keep up with {rate} samples/s after {:.3} s, and the analyzer \
                         stopped; lower rate.digital, or connect it to a port or hub with less traffic",
                        end as f64 / f64::from(rate)
                    ))
                }
                Err(e) => return Err(e),
            };
            if zero.is_none() {
                zero = watcher.as_mut().and_then(|w| w.look(&chunk));
                // Let old samples go now and then, not every time: it moves the rest.
                if samples.len() > 2 * plan.before + (1 << 20) {
                    let excess = samples.len() - plan.before;
                    samples.drain(..excess);
                    gone += excess;
                }
            }
            samples.extend(chunk);
        }
    }

    fn samples(&self, seconds: f64) -> usize {
        (seconds * f64::from(self.rate)).ceil() as usize
    }

    fn kept(&self) -> Result<&Capture> {
        match &self.capture {
            Some(c) => Ok(c),
            None => refused("there is no capture yet; make one with capture.timed or capture.on_edge"),
        }
    }

    /// What a capture holds, with a look at every channel.
    fn describe(c: &Capture) -> Value {
        let channels: Vec<Value> = (0..8)
            .map(|channel| {
                let s = decode::stats(c, channel);
                match (s.rising + s.falling, s.starts_high) {
                    (0, true) => json!("high"),
                    (0, false) => json!("low"),
                    (edges, _) => json!({ "edges": edges }),
                }
            })
            .collect();
        json!({
            "samples": c.samples.len(),
            "rate": c.rate,
            "from_s": c.time(0),
            "to_s": c.time(c.samples.len()),
            "channels": channels,
        })
    }

    async fn keep(&mut self, plan: Plan) -> Result<Option<String>> {
        // Its memory is needed for the new one.
        self.capture = None;
        let capture = self.record(self.rate, &plan).await?;
        let answer = Self::describe(&capture).to_string();
        self.capture = Some(capture);
        Ok(Some(answer))
    }

    /// A short capture for one measurement; the kept one stays.
    async fn glance(&mut self) -> Result<decode::Stats> {
        let plan = Plan {
            trigger: None,
            before: 0,
            after: self.samples(self.window),
            wait: 0,
        };
        let capture = self.record(self.rate, &plan).await?;
        let stats = decode::stats(&capture, self.watch);
        if stats.periods == 0 {
            return refused(format!(
                "channel {} had no whole period within {} s; is there a signal, and is measure.window long enough?",
                self.watch, self.window
            ));
        }
        Ok(stats)
    }

    async fn run_command(&mut self, command: Command) -> Result<Option<String>> {
        Ok(Some(match command {
            Command::Model => "FX2 Logic 8".into(),
            Command::Version => format!("{:04X}", self.usb.release()),
            Command::Status => json!({
                "rate": self.rate,
                "rates": RATES,
                "measure_channel": self.watch,
                "measure_window_s": self.window,
                "capture": self.capture.as_ref().map(Self::describe),
            })
            .to_string(),
            Command::Rate(None) => self.rate.to_string(),
            Command::Rate(Some(rate)) => {
                self.rate = rate;
                return Ok(None);
            }
            Command::Levels => {
                let plan = Plan {
                    trigger: None,
                    before: 0,
                    after: 10_000,
                    wait: 0,
                };
                let now = self.record(1_000_000, &plan).await?;
                let levels: Vec<Value> = (0..8)
                    .map(|channel| {
                        let s = decode::stats(&now, channel);
                        match s.rising + s.falling {
                            0 => json!(u8::from(s.starts_high)),
                            _ => json!("moving"),
                        }
                    })
                    .collect();
                json!(levels).to_string()
            }
            Command::Timed(seconds) => {
                let plan = Plan {
                    trigger: None,
                    before: 0,
                    after: self.samples(seconds),
                    wait: 0,
                };
                return self.keep(plan).await;
            }
            Command::Triggered {
                trigger,
                channel,
                before,
                after,
                wait,
            } => {
                let plan = Plan {
                    trigger: Some((trigger, channel)),
                    before: self.samples(before),
                    after: self.samples(after),
                    wait: self.samples(wait),
                };
                return self.keep(plan).await;
            }
            Command::Discard => {
                self.capture = None;
                return Ok(None);
            }
            Command::EdgeStats(channel) => {
                let c = self.kept()?;
                let s = decode::stats(c, channel);
                let seconds = |n: Option<usize>| n.map(|n| n as f64 / f64::from(c.rate));
                json!({
                    "channel": channel,
                    "starts_high": s.starts_high,
                    "rising_edges": s.rising,
                    "falling_edges": s.falling,
                    "frequency_hz": s.frequency(c.rate),
                    "duty_percent": s.duty(),
                    "shortest_high_s": seconds(s.shortest_high),
                    "shortest_low_s": seconds(s.shortest_low),
                    "recorded_s": seconds(Some(c.samples.len())),
                })
                .to_string()
            }
            Command::EdgeList { channel, from, count } => {
                let c = self.kept()?;
                let mut page = Page::new(from, count);
                for (i, high) in c.edges(channel) {
                    page.push(|| json!([c.time(i), u8::from(high)]));
                }
                json!({
                    "channel": channel,
                    "total_edges": page.total,
                    "from": from,
                    "time_s_and_level": page.rows,
                })
                .to_string()
            }
            Command::Decode { what, from, count } => {
                let used = match &what {
                    Decode::I2c { sda, scl } => vec![Some(*sda), Some(*scl)],
                    Decode::Spi(s) => vec![Some(s.clock), s.mosi, s.miso, s.enable],
                    Decode::Serial(_) => vec![],
                };
                let used: Vec<u8> = used.into_iter().flatten().collect();
                if (1..used.len()).any(|i| used[..i].contains(&used[i])) {
                    return refused("each signal needs its own channel");
                }
                let c = self.kept()?;
                let mut page = Page::new(from, count);
                let columns: &[&str] = match &what {
                    Decode::I2c { sda, scl } => {
                        decode::i2c(c, *sda, *scl, &mut page);
                        &decode::I2C_COLUMNS
                    }
                    Decode::Spi(s) => {
                        decode::spi(c, s, &mut page);
                        &decode::SPI_COLUMNS
                    }
                    Decode::Serial(s) => {
                        if c.rate < 4 * s.baud {
                            return refused(format!(
                                "{} baud needs a capture with at least {} samples/s; this one has {}",
                                s.baud,
                                4 * s.baud,
                                c.rate
                            ));
                        }
                        decode::serial(c, s, &mut page);
                        &decode::SERIAL_COLUMNS
                    }
                };
                json!({ "columns": columns, "rows": page.rows, "from": from, "total_rows": page.total })
                    .to_string()
            }
            Command::Watch(None) => self.watch.to_string(),
            Command::Watch(Some(channel)) => {
                self.watch = channel;
                return Ok(None);
            }
            Command::Window(None) => self.window.to_string(),
            Command::Window(Some(seconds)) => {
                self.window = seconds;
                return Ok(None);
            }
            Command::Frequency => {
                let rate = self.rate;
                self.glance()
                    .await?
                    .frequency(rate)
                    .unwrap_or_default()
                    .to_string()
            }
            Command::Duty => self.glance().await?.duty().unwrap_or_default().to_string(),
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
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run_command(command).await {
            Ok(Some(answer)) => self.responses.push_back(answer),
            Ok(None) => {}
            Err(Error::Protocol(why)) => self.errors.push_back((-200, format!("Execution error; {why}"))),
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
        Err(Error::Unsupported("no logic analyzer block access".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_facade_dialect() {
        for good in [
            "RATE 24000000",
            "CAP:TIME? 0.5",
            "CAP:EDGE? RISING,0,0.001,0.01,5",
            "CAP:PULS? LOW,1,0,0.001,0.001,0.01,5",
            "DEC:SPI? 0,1,-1,3,2,8,0,100",
            "DEC:SER? 0,9600,8,EVEN,0,0,100",
            "WIND 0.001",
        ] {
            assert!(allowed(good), "{good}");
        }
        for bad in [
            "RATE 5000000",
            "CAP:TIME? 0",
            "CAP:TIME? 61",
            "CAP:TIME? NaN",
            "CAP:EDGE? RISING,8,0,0.01,5",
            "CAP:EDGE? BOTH,0,0,0.01,5",
            "CAP:PULS? LOW,1,0.002,0.001,0,0.01,5",
            "DEC:SPI? 0,1,-1,3,4,8,0,100",
            "EDGE:LIST? 0,0,0",
            "EDGE:LIST? 0,0,2001",
            "FROBNICATE",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn every_rate_is_a_whole_fraction_of_the_clock() {
        for rate in RATES {
            assert_eq!(firmware::CLOCK % rate, 0, "{rate}");
            firmware::sampler(firmware::CLOCK / rate);
        }
    }

    #[test]
    fn a_pulse_counts_only_with_its_beginning_and_across_transfers() {
        let mut w = Watcher {
            trigger: Trigger::Pulse {
                high: true,
                min: 0.002,
                max: 0.003,
            },
            channel: 0,
            rate: 1000.0,
            seen: 0,
            level: None,
            last_edge: None,
        };
        // The first has no beginning, the second is too long, the third is right.
        assert_eq!(w.look(&[1, 1, 0, 1, 1, 1, 1, 0, 1]), None);
        assert_eq!(w.look(&[1, 0, 0]), Some(10));
    }
}
