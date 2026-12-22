//! The Ubertooth One's USB protocol, and a façade that lets it be driven with
//! text messages like every other instrument.
//!
//! The Ubertooth is a 2.4 GHz radio on USB. The host steers it with vendor
//! control requests; received data comes out of one bulk endpoint in 64-byte
//! packets. This adapter uses it as a **receiver only**: it reads the device's
//! state, and runs its spectrum scan, which reports one signal strength
//! reading per megahertz.
//!
//! Requests that make the device transmit (test carrier, range test, repeater,
//! jamming, advertising, packet injection), that rewrite radio registers, that
//! reset it or that touch its firmware are deliberately absent from the
//! dialect: there is no message that sends them.
//!
//! The façade's dialect:
//!
//! | Message                         | Meaning                                              |
//! |---------------------------------|------------------------------------------------------|
//! | `BOARD?`                        | `Ubertooth One`, `Ubertooth Zero`, …                 |
//! | `FW?` / `COMPILE?`              | firmware revision / build information                |
//! | `API?`                          | USB API version, e.g. `1.07`                         |
//! | `SERIAL?` / `PARTNUM?`          | microcontroller serial and part number, hexadecimal  |
//! | `CHANnel?` / `CHANnel <MHz>`    | centre frequency in megahertz, 2268 to 2794          |
//! | `MODulation?` / `MODulation <m>`| `BT_BASIC_RATE`, `BT_LOW_ENERGY`, `80211_FHSS`, `NONE` |
//! | `LED:USR?` `LED:RX?` `LED:TX?`  | an LED's state; with `0` or `1` instead of `?`, set it |
//! | `HGM?` / `HGM <0\|1>`            | receive high-gain mode                               |
//! | `PAEN?` / `PALEVEL?` / `V18?`   | amplifier enable, amplifier level, 1.8 V rail (read only) |
//! | `SQUELCH?` / `SQUELCH <n>`      | squelch threshold, -128 to 127                       |
//! | `PING?`                         | `1` when the device answers                          |
//! | `STOP`                          | end whatever the radio is doing                      |
//! | `SPECAN? <start> <stop> <passes>` | scan between two frequencies in hertz: a line `freq peak_dbm average_dbm` per megahertz |
//!
//! Levels are the radio chip's signal strength reading minus 54, the offset
//! its datasheet gives; they are not calibrated.
//!
//! Protocol facts follow the Ubertooth firmware and host library sources
//! (greatscottgadgets/ubertooth). Nothing here has talked to a real device yet.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{Transport, VendorUsb, VendorUsbId};

pub const REQ_PING: u8 = 0;
pub const REQ_GET_USRLED: u8 = 3;
pub const REQ_SET_USRLED: u8 = 4;
pub const REQ_GET_RXLED: u8 = 5;
pub const REQ_SET_RXLED: u8 = 6;
pub const REQ_GET_TXLED: u8 = 7;
pub const REQ_SET_TXLED: u8 = 8;
pub const REQ_GET_1V8: u8 = 9;
pub const REQ_GET_CHANNEL: u8 = 11;
pub const REQ_SET_CHANNEL: u8 = 12;
pub const REQ_GET_SERIAL: u8 = 14;
pub const REQ_GET_PARTNUM: u8 = 15;
pub const REQ_GET_PAEN: u8 = 16;
pub const REQ_GET_HGM: u8 = 18;
pub const REQ_SET_HGM: u8 = 19;
pub const REQ_STOP: u8 = 21;
pub const REQ_GET_MOD: u8 = 22;
pub const REQ_SET_MOD: u8 = 23;
pub const REQ_SPECAN: u8 = 27;
pub const REQ_GET_PALEVEL: u8 = 28;
pub const REQ_GET_REV_NUM: u8 = 33;
pub const REQ_GET_BOARD_ID: u8 = 35;
pub const REQ_SET_SQUELCH: u8 = 36;
pub const REQ_GET_SQUELCH: u8 = 37;
pub const REQ_GET_COMPILE_INFO: u8 = 55;

/// Every request this adapter can send. Anything else never leaves the host.
pub const REQUESTS: &[u8] = &[
    REQ_PING,
    REQ_GET_USRLED,
    REQ_SET_USRLED,
    REQ_GET_RXLED,
    REQ_SET_RXLED,
    REQ_GET_TXLED,
    REQ_SET_TXLED,
    REQ_GET_1V8,
    REQ_GET_CHANNEL,
    REQ_SET_CHANNEL,
    REQ_GET_SERIAL,
    REQ_GET_PARTNUM,
    REQ_GET_PAEN,
    REQ_GET_HGM,
    REQ_SET_HGM,
    REQ_STOP,
    REQ_GET_MOD,
    REQ_SET_MOD,
    REQ_SPECAN,
    REQ_GET_PALEVEL,
    REQ_GET_REV_NUM,
    REQ_GET_BOARD_ID,
    REQ_SET_SQUELCH,
    REQ_GET_SQUELCH,
    REQ_GET_COMPILE_INFO,
];

pub const PACKET_BYTES: usize = 64;
/// Offset of the payload in a received packet, after the 14-byte header.
pub const PACKET_DATA: usize = 14;
/// The packet type that carries spectrum scan readings.
pub const PKT_SPECAN: u8 = 4;
/// Readings in one packet: 3 bytes each, the last 2 payload bytes are unused.
pub const BINS_PER_PACKET: usize = 16;
/// What to subtract from the radio's signal strength reading to get dBm.
pub const RSSI_OFFSET: i32 = 54;

/// The frequencies the firmware accepts for a scan, in megahertz.
/// How long a stopped radio may go on delivering what it had queued.
const HALT_TIME: Duration = Duration::from_secs(3);
/// How long a scan may take: a base, plus time for each packet it needs, up to a limit.
const SCAN_BASE: Duration = Duration::from_secs(5);
const SCAN_PER_PACKET: Duration = Duration::from_millis(50);
const SCAN_LIMIT: Duration = Duration::from_secs(120);

pub const SPECAN_MHZ: std::ops::RangeInclusive<u32> = 2049..=3072;
/// The frequencies the firmware tunes to as a centre frequency, in megahertz.
pub const CHANNEL_MHZ: std::ops::RangeInclusive<u32> = 2268..=2794;
pub const MAX_PASSES: u32 = 200;

pub const MODULATIONS: [&str; 4] = ["BT_BASIC_RATE", "BT_LOW_ENERGY", "80211_FHSS", "NONE"];
pub const BOARDS: [&str; 3] = ["Ubertooth Zero", "Ubertooth One", "ToorCon 13 Badge"];

const CONTROL: Duration = Duration::from_millis(1000);
const SQUELCH_CONTROL: Duration = Duration::from_millis(3000);
/// How long a quiet bulk endpoint is waited on before it counts as drained.
const DRAIN: Duration = Duration::from_millis(100);
/// Stale packets read at most when emptying the endpoint.
const DRAIN_LIMIT: usize = 512;

/// How to find the device on USB.
pub fn usb_id(serial: Option<String>) -> VendorUsbId {
    VendorUsbId {
        // Ubertooth One, Ubertooth Zero.
        ids: vec![(0x1d50, 0x6002), (0x1d50, 0x6000)],
        serial,
        interface: 0,
        alternate: 0,
        bulk_in: 0x82,
        bulk_out: None,
        packet: PACKET_BYTES,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Led {
    User,
    Rx,
    Tx,
}

impl Led {
    fn requests(self) -> (u8, u8) {
        match self {
            Self::User => (REQ_GET_USRLED, REQ_SET_USRLED),
            Self::Rx => (REQ_GET_RXLED, REQ_SET_RXLED),
            Self::Tx => (REQ_GET_TXLED, REQ_SET_TXLED),
        }
    }
}

/// One message of the façade's dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Board,
    Firmware,
    Compile,
    Api,
    Serial,
    PartNumber,
    Channel,
    SetChannel(u16),
    Modulation,
    SetModulation(u16),
    Led(Led),
    SetLed(Led, bool),
    HighGain,
    SetHighGain(bool),
    AmplifierEnabled,
    AmplifierLevel,
    Rail1V8,
    Squelch,
    SetSquelch(i8),
    Ping,
    Stop,
    /// A scan between two frequencies in megahertz.
    Specan {
        low: u16,
        high: u16,
        passes: u32,
    },
}

fn flag(word: &str) -> std::result::Result<bool, String> {
    match word.to_ascii_uppercase().as_str() {
        "1" | "ON" => Ok(true),
        "0" | "OFF" => Ok(false),
        _ => Err(format!("{word:?} is not 0 or 1")),
    }
}

impl Command {
    /// `Ok(None)`: not a message of this dialect.
    pub fn parse(message: &str) -> std::result::Result<Option<Self>, String> {
        let mut words = message.split_whitespace();
        let Some(header) = words.next() else {
            return Err("empty message".into());
        };
        let args: Vec<&str> = words.collect();
        let is = |pattern: &str| hwmcp_protocol::scpi::header_matches(pattern, header);
        let count = |n: usize| {
            if args.len() == n {
                Ok(())
            } else {
                Err(format!("{header} takes {n} argument(s), got {}", args.len()))
            }
        };
        let query = |command: Self| count(0).map(|()| Some(command));

        if is("BOARD?") {
            return query(Self::Board);
        }
        if is("FW?") {
            return query(Self::Firmware);
        }
        if is("COMPILE?") {
            return query(Self::Compile);
        }
        if is("API?") {
            return query(Self::Api);
        }
        if is("SERIAL?") {
            return query(Self::Serial);
        }
        if is("PARTNUM?") {
            return query(Self::PartNumber);
        }
        if is("CHANnel?") {
            return query(Self::Channel);
        }
        if is("CHANnel") {
            count(1)?;
            let mhz: u32 = args[0]
                .parse()
                .map_err(|_| format!("{:?} is not a whole number of megahertz", args[0]))?;
            if !CHANNEL_MHZ.contains(&mhz) {
                return Err(format!(
                    "{mhz} MHz is outside {} to {} MHz",
                    CHANNEL_MHZ.start(),
                    CHANNEL_MHZ.end()
                ));
            }
            return Ok(Some(Self::SetChannel(mhz as u16)));
        }
        if is("MODulation?") {
            return query(Self::Modulation);
        }
        if is("MODulation") {
            count(1)?;
            let index = MODULATIONS
                .iter()
                .position(|m| m.eq_ignore_ascii_case(args[0]))
                .ok_or_else(|| format!("{:?} is not one of {}", args[0], MODULATIONS.join(", ")))?;
            return Ok(Some(Self::SetModulation(index as u16)));
        }
        for (name, led) in [("LED:USR", Led::User), ("LED:RX", Led::Rx), ("LED:TX", Led::Tx)] {
            if is(&format!("{name}?")) {
                return query(Self::Led(led));
            }
            if is(name) {
                count(1)?;
                return Ok(Some(Self::SetLed(led, flag(args[0])?)));
            }
        }
        if is("HGM?") {
            return query(Self::HighGain);
        }
        if is("HGM") {
            count(1)?;
            return Ok(Some(Self::SetHighGain(flag(args[0])?)));
        }
        if is("PAEN?") {
            return query(Self::AmplifierEnabled);
        }
        if is("PALEVEL?") {
            return query(Self::AmplifierLevel);
        }
        if is("V18?") {
            return query(Self::Rail1V8);
        }
        if is("SQUELCH?") {
            return query(Self::Squelch);
        }
        if is("SQUELCH") {
            count(1)?;
            let level: i8 = args[0]
                .parse()
                .map_err(|_| format!("{:?} is not a whole number from -128 to 127", args[0]))?;
            return Ok(Some(Self::SetSquelch(level)));
        }
        if is("PING?") {
            return query(Self::Ping);
        }
        if is("STOP") {
            return query(Self::Stop);
        }
        if is("SPECAN?") {
            count(3)?;
            let hertz = |word: &str| -> std::result::Result<f64, String> {
                word.parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| format!("{word:?} is not a frequency in hertz"))
            };
            // The device steps in whole megahertz; widen to the grid so the asked range is covered.
            let low = (hertz(args[0])? / 1e6).floor();
            let high = (hertz(args[1])? / 1e6).ceil();
            let inside =
                |mhz: f64| mhz >= f64::from(*SPECAN_MHZ.start()) && mhz <= f64::from(*SPECAN_MHZ.end());
            if !inside(low) || !inside(high) {
                return Err(format!(
                    "a scan must stay within {} to {} MHz",
                    SPECAN_MHZ.start(),
                    SPECAN_MHZ.end()
                ));
            }
            if low >= high {
                return Err("the stop frequency must be above the start frequency".into());
            }
            let passes: u32 = args[2]
                .parse()
                .ok()
                .filter(|p| (1..=MAX_PASSES).contains(p))
                .ok_or_else(|| format!("{:?} is not a number of passes from 1 to {MAX_PASSES}", args[2]))?;
            return Ok(Some(Self::Specan {
                low: low as u16,
                high: high as u16,
                passes,
            }));
        }
        Ok(None)
    }
}

/// The readings of one spectrum scan packet: (megahertz, raw signal strength).
/// `None` when the packet is not scan data (a keep-alive, or another type).
pub fn specan_bins(packet: &[u8]) -> Option<Vec<(u16, i8)>> {
    if packet.len() < PACKET_BYTES || packet[0] != PKT_SPECAN {
        return None;
    }
    Some(
        packet[PACKET_DATA..PACKET_DATA + 3 * BINS_PER_PACKET]
            .as_chunks::<3>()
            .0
            .iter()
            // The frequency is big-endian, unlike the rest of the protocol.
            .map(|bin| (u16::from_be_bytes([bin[0], bin[1]]), bin[2] as i8))
            .collect(),
    )
}

/// Readings gathered over whole passes of a scan.
#[derive(Debug)]
pub struct Accumulator {
    low: u16,
    high: u16,
    started: bool,
    passes: u32,
    peak: Vec<i8>,
    sum: Vec<i64>,
    count: Vec<u32>,
}

impl Accumulator {
    pub fn new(low: u16, high: u16) -> Self {
        let bins = usize::from(high - low) + 1;
        Self {
            low,
            high,
            started: false,
            passes: 0,
            peak: vec![i8::MIN; bins],
            sum: vec![0; bins],
            count: vec![0; bins],
        }
    }

    /// Whole passes seen so far.
    pub fn passes(&self) -> u32 {
        self.passes
    }

    /// Take one reading. Readings before the first start of a pass are left
    /// out, so every frequency is measured the same number of times.
    pub fn add(&mut self, mhz: u16, raw: i8) -> Result<()> {
        if !(self.low..=self.high).contains(&mhz) {
            return Err(Error::Protocol(format!(
                "the scan reported {mhz} MHz, outside the {} to {} MHz asked for",
                self.low, self.high
            )));
        }
        if !self.started {
            if mhz != self.low {
                return Ok(());
            }
            self.started = true;
        }
        let bin = usize::from(mhz - self.low);
        self.peak[bin] = self.peak[bin].max(raw);
        self.sum[bin] += i64::from(raw);
        self.count[bin] += 1;
        if mhz == self.high {
            self.passes += 1;
        }
        Ok(())
    }

    /// One line per megahertz: frequency in hertz, peak and mean level in dBm.
    pub fn lines(&self) -> Result<String> {
        let mut out = Vec::with_capacity(self.peak.len());
        for bin in 0..self.peak.len() {
            let mhz = u32::from(self.low) + bin as u32;
            if self.count[bin] == 0 {
                return Err(Error::Protocol(format!("the scan never reported {mhz} MHz")));
            }
            let peak = i32::from(self.peak[bin]) - RSSI_OFFSET;
            let mean = self.sum[bin] as f64 / f64::from(self.count[bin]) - f64::from(RSSI_OFFSET);
            out.push(format!("{} {peak} {mean:.1}", u64::from(mhz) * 1_000_000));
        }
        Ok(out.join("\n"))
    }
}

/// The text face of an Ubertooth.
pub struct UbertoothFacade {
    usb: Box<dyn VendorUsb>,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
    patience: Duration,
}

impl UbertoothFacade {
    /// Take over a device: end whatever an earlier program left running and
    /// check that it answers like an Ubertooth.
    pub async fn connect(usb: Box<dyn VendorUsb>, patience: Duration) -> Result<Self> {
        let mut facade = Self {
            usb,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
            patience,
        };
        facade.halt().await?;
        facade.get(REQ_GET_BOARD_ID, 1).await.map_err(|e| match e {
            Error::Protocol(why) => Error::Protocol(format!(
                "the device does not answer like an Ubertooth ({why}); it may be in firmware-update mode"
            )),
            other => other,
        })?;
        Ok(facade)
    }

    async fn get(&mut self, request: u8, length: u16) -> Result<Vec<u8>> {
        debug_assert!(REQUESTS.contains(&request));
        let data = self.usb.control_in(request, 0, 0, length, CONTROL).await?;
        if data.is_empty() && length > 0 {
            return Err(Error::Protocol(format!("request {request} returned no data")));
        }
        Ok(data)
    }

    async fn set(&mut self, request: u8, value: u16, index: u16, timeout: Duration) -> Result<()> {
        debug_assert!(REQUESTS.contains(&request));
        self.usb.control_out(request, value, index, timeout).await
    }

    /// Stop the radio and throw away what it already queued.
    async fn halt(&mut self) -> Result<()> {
        self.set(REQ_STOP, 0, 0, CONTROL).await?;
        let deadline = tokio::time::Instant::now() + HALT_TIME;
        for _ in 0..DRAIN_LIMIT {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            match self.usb.bulk_in(DRAIN).await {
                Ok(_) => {}
                Err(Error::Timeout(_)) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Err(Error::Protocol(
            "the device keeps sending data after being told to stop".into(),
        ))
    }

    async fn bit(&mut self, request: u8) -> Result<String> {
        Ok(u8::from(self.get(request, 1).await?[0] != 0).to_string())
    }

    /// A length-prefixed string, as the firmware revision and build information come.
    fn text(data: &[u8], length_at: usize) -> Result<String> {
        let length = usize::from(*data.get(length_at).ok_or_else(|| short("a string"))?);
        let bytes = data
            .get(length_at + 1..length_at + 1 + length)
            .ok_or_else(|| short("a string"))?;
        // A C string may carry its terminator along.
        let bytes = bytes.split(|b| *b == 0).next().unwrap_or_default();
        Ok(String::from_utf8_lossy(bytes).trim().to_string())
    }

    async fn scan(&mut self, low: u16, high: u16, passes: u32) -> Result<String> {
        self.halt().await?;
        if let Err(failed) = self.set(REQ_SPECAN, low, high, CONTROL).await {
            // A request that timed out may still have been taken: the radio may be scanning.
            let _ = self.halt().await;
            return Err(failed);
        }
        let outcome = self.collect(low, high, passes).await;
        // Whatever happened, the radio must not be left scanning.
        let halted = self.halt().await;
        let lines = outcome?;
        halted?;
        Ok(lines)
    }

    async fn collect(&mut self, low: u16, high: u16, passes: u32) -> Result<String> {
        let mut readings = Accumulator::new(low, high);
        let bins = u64::from(high - low) + 1;
        // One pass too many covers the partial pass the scan may start in.
        let needed = (u64::from(passes) + 1) * bins.div_ceil(BINS_PER_PACKET as u64) + 4;
        // Keep-alives and other packets may sit between scan packets.
        let budget = needed * 4 + 64;
        // Packets that trickle in one per timeout would keep the count satisfied for hours.
        let allowed = (SCAN_BASE + SCAN_PER_PACKET * needed.min(u64::from(u32::MAX)) as u32).min(SCAN_LIMIT);
        let deadline = tokio::time::Instant::now() + allowed;
        for _ in 0..budget {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Protocol(format!(
                    "the scan did not complete {passes} pass(es) in {} s",
                    allowed.as_secs()
                )));
            }
            let packet = self.usb.bulk_in(self.patience).await?;
            let Some(found) = specan_bins(&packet) else {
                continue;
            };
            for (mhz, raw) in found {
                readings.add(mhz, raw)?;
                if readings.passes() == passes {
                    return readings.lines();
                }
            }
        }
        Err(Error::Protocol(format!(
            "the scan did not complete {passes} pass(es) in {budget} packets"
        )))
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(match command {
            Command::Board => {
                let id = self.get(REQ_GET_BOARD_ID, 1).await?[0];
                Some(match BOARDS.get(usize::from(id)) {
                    Some(name) => (*name).to_string(),
                    None => format!("board {id}"),
                })
            }
            Command::Firmware => {
                let data = self.get(REQ_GET_REV_NUM, 258).await?;
                Some(if data.len() == 2 {
                    // Firmware from before git revisions: a bare number.
                    u16::from_le_bytes([data[0], data[1]]).to_string()
                } else {
                    Self::text(&data, 2)?
                })
            }
            Command::Compile => Some(Self::text(&self.get(REQ_GET_COMPILE_INFO, 256).await?, 0)?),
            Command::Api => {
                let release = self.usb.release();
                Some(format!("{:x}.{:02x}", release >> 8, release & 0xFF))
            }
            Command::Serial => {
                let data = self.get(REQ_GET_SERIAL, 17).await?;
                if data.len() < 17 || data[0] != 0 {
                    return Err(Error::Protocol(
                        "the device could not read its serial number".into(),
                    ));
                }
                Some(data[1..17].iter().map(|b| format!("{b:02x}")).collect())
            }
            Command::PartNumber => {
                let data = self.get(REQ_GET_PARTNUM, 5).await?;
                if data.len() < 5 || data[0] != 0 {
                    return Err(Error::Protocol(
                        "the device could not read its part number".into(),
                    ));
                }
                Some(format!(
                    "{:X}",
                    u32::from_le_bytes([data[1], data[2], data[3], data[4]])
                ))
            }
            Command::Channel => {
                let data = self.get(REQ_GET_CHANNEL, 2).await?;
                let low = data[0];
                let high = *data.get(1).ok_or_else(|| short("the channel"))?;
                Some(u16::from_le_bytes([low, high]).to_string())
            }
            Command::SetChannel(mhz) => {
                self.set(REQ_SET_CHANNEL, mhz, 0, CONTROL).await?;
                None
            }
            Command::Modulation => {
                let id = self.get(REQ_GET_MOD, 1).await?[0];
                Some(match MODULATIONS.get(usize::from(id)) {
                    Some(name) => (*name).to_string(),
                    None => return Err(Error::Protocol(format!("unknown modulation number {id}"))),
                })
            }
            Command::SetModulation(index) => {
                self.set(REQ_SET_MOD, index, 0, CONTROL).await?;
                None
            }
            Command::Led(led) => Some(self.bit(led.requests().0).await?),
            Command::SetLed(led, on) => {
                self.set(led.requests().1, u16::from(on), 0, CONTROL).await?;
                None
            }
            Command::HighGain => Some(self.bit(REQ_GET_HGM).await?),
            Command::SetHighGain(on) => {
                self.set(REQ_SET_HGM, u16::from(on), 0, CONTROL).await?;
                None
            }
            Command::AmplifierEnabled => Some(self.bit(REQ_GET_PAEN).await?),
            Command::AmplifierLevel => Some(self.get(REQ_GET_PALEVEL, 1).await?[0].to_string()),
            Command::Rail1V8 => Some(self.bit(REQ_GET_1V8).await?),
            Command::Squelch => Some((self.get(REQ_GET_SQUELCH, 1).await?[0] as i8).to_string()),
            Command::SetSquelch(level) => {
                // The level travels as a signed byte in the low half of the value.
                self.set(REQ_SET_SQUELCH, u16::from(level as u8), 0, SQUELCH_CONTROL)
                    .await?;
                None
            }
            Command::Ping => {
                debug_assert!(REQUESTS.contains(&REQ_PING));
                self.usb.control_in(REQ_PING, 0, 0, 0, CONTROL).await?;
                Some("1".into())
            }
            Command::Stop => {
                self.halt().await?;
                None
            }
            Command::Specan { low, high, passes } => Some(self.scan(low, high, passes).await?),
        })
    }
}

fn short(what: &str) -> Error {
    Error::Protocol(format!("the device's answer is too short to hold {what}"))
}

#[async_trait]
impl Transport for UbertoothFacade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(message);
        let text = text.trim();
        let header = text.split_whitespace().next().unwrap_or("");
        if hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", header) {
            self.responses.push_back(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{}\"", message.replace('"', "'")),
                None => "0,\"No error\"".into(),
            });
            return Ok(());
        }
        match Command::parse(text) {
            Ok(Some(command)) => match self.run(command).await {
                Ok(Some(answer)) => self.responses.push_back(answer),
                Ok(None) => {}
                // A device that refuses or sends nonsense is reported like an
                // instrument error; a dead bus is the caller's to handle.
                Err(Error::Protocol(why)) => self.errors.push_back((-230, why)),
                Err(e) => return Err(e),
            },
            Ok(None) => self.errors.push_back((
                -113,
                format!("Undefined header; {header:?} is not an Ubertooth command of this adapter"),
            )),
            Err(why) => self.errors.push_back((-102, format!("Syntax error; {why}"))),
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
        Err(Error::Unsupported(
            "the Ubertooth adapter has no binary block data".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What went over the (fake) bus.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Sent {
        In(u8, u16, u16, u16),
        Out(u8, u16, u16),
    }

    /// A device that answers control requests from a table and plays back bulk transfers.
    struct Scripted {
        sent: Arc<Mutex<Vec<Sent>>>,
        answers: Vec<(u8, Result<Vec<u8>>)>,
        bulk: VecDeque<Vec<u8>>,
        refuse_out: Option<u8>,
        /// Once the script is used up: a keep-alive packet this often, for ever.
        trickle: Option<Duration>,
    }

    fn scripted(
        answers: Vec<(u8, Result<Vec<u8>>)>,
        bulk: Vec<Vec<u8>>,
    ) -> (Scripted, Arc<Mutex<Vec<Sent>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let device = Scripted {
            sent: sent.clone(),
            answers,
            bulk: bulk.into(),
            refuse_out: None,
            trickle: None,
        };
        (device, sent)
    }

    #[async_trait]
    impl VendorUsb for Scripted {
        async fn control_in(
            &mut self,
            request: u8,
            value: u16,
            index: u16,
            length: u16,
            _: Duration,
        ) -> Result<Vec<u8>> {
            self.sent
                .lock()
                .unwrap()
                .push(Sent::In(request, value, index, length));
            if request == REQ_GET_BOARD_ID && !self.answers.iter().any(|(r, _)| *r == request) {
                return Ok(vec![1]);
            }
            let at = self
                .answers
                .iter()
                .position(|(r, _)| *r == request)
                .unwrap_or_else(|| panic!("unexpected request {request}"));
            self.answers.remove(at).1
        }

        async fn control_out(&mut self, request: u8, value: u16, index: u16, _: Duration) -> Result<()> {
            self.sent.lock().unwrap().push(Sent::Out(request, value, index));
            match self.refuse_out {
                Some(refused) if refused == request => {
                    Err(Error::Protocol("the device refused the request".into()))
                }
                _ => Ok(()),
            }
        }

        async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
            if let (true, Some(every)) = (self.bulk.is_empty(), self.trickle) {
                tokio::time::sleep(every).await;
                return Ok(vec![3]);
            }
            self.bulk
                .pop_front()
                .filter(|packet| !packet.is_empty())
                .ok_or(Error::Timeout(timeout.as_millis() as u64))
        }

        fn release(&self) -> u16 {
            0x0107
        }
    }

    fn specan_packet(bins: &[(u16, i8)]) -> Vec<u8> {
        assert_eq!(bins.len(), BINS_PER_PACKET);
        let mut packet = vec![0u8; PACKET_BYTES];
        packet[0] = PKT_SPECAN;
        for (i, (mhz, raw)) in bins.iter().enumerate() {
            packet[PACKET_DATA + 3 * i..PACKET_DATA + 3 * i + 2].copy_from_slice(&mhz.to_be_bytes());
            packet[PACKET_DATA + 3 * i + 2] = *raw as u8;
        }
        packet
    }

    async fn facade(device: Scripted) -> UbertoothFacade {
        UbertoothFacade::connect(Box::new(device), Duration::from_millis(50))
            .await
            .unwrap()
    }

    async fn ask(facade: &mut UbertoothFacade, message: &str) -> String {
        facade.write_message(message.as_bytes()).await.unwrap();
        String::from_utf8(facade.read_message(Duration::from_millis(1)).await.unwrap()).unwrap()
    }

    async fn error(facade: &mut UbertoothFacade) -> String {
        ask(facade, "SYST:ERR?").await
    }

    /// The numbers below are copied from the firmware's `ubertooth_usb_commands` list and its
    /// packet layout, so a slip in a constant here cannot hide behind tests that use the constant.
    #[test]
    fn request_numbers_and_packet_layout_match_the_firmware() {
        let sendable = [
            (REQ_PING, 0),
            (REQ_GET_USRLED, 3),
            (REQ_SET_USRLED, 4),
            (REQ_GET_RXLED, 5),
            (REQ_SET_RXLED, 6),
            (REQ_GET_TXLED, 7),
            (REQ_SET_TXLED, 8),
            (REQ_GET_1V8, 9),
            (REQ_GET_CHANNEL, 11),
            (REQ_SET_CHANNEL, 12),
            (REQ_GET_SERIAL, 14),
            (REQ_GET_PARTNUM, 15),
            (REQ_GET_PAEN, 16),
            (REQ_GET_HGM, 18),
            (REQ_SET_HGM, 19),
            (REQ_STOP, 21),
            (REQ_GET_MOD, 22),
            (REQ_SET_MOD, 23),
            (REQ_SPECAN, 27),
            (REQ_GET_PALEVEL, 28),
            (REQ_GET_REV_NUM, 33),
            (REQ_GET_BOARD_ID, 35),
            (REQ_SET_SQUELCH, 36),
            (REQ_GET_SQUELCH, 37),
            (REQ_GET_COMPILE_INFO, 55),
        ];
        for (constant, firmware) in sendable {
            assert_eq!(constant, firmware);
        }
        let mut numbers: Vec<u8> = sendable.iter().map(|(c, _)| *c).collect();
        let mut listed = REQUESTS.to_vec();
        numbers.sort_unstable();
        listed.sort_unstable();
        assert_eq!(numbers, listed);
        assert_eq!(
            (PACKET_BYTES, PACKET_DATA, PKT_SPECAN, BINS_PER_PACKET),
            (64, 14, 4, 16)
        );
        assert_eq!(RSSI_OFFSET, 54);
        assert_eq!((SPECAN_MHZ, CHANNEL_MHZ), (2049..=3072, 2268..=2794));
        let id = usb_id(None);
        assert_eq!(id.ids, [(0x1d50, 0x6002), (0x1d50, 0x6000)]);
        assert_eq!((id.interface, id.bulk_in, id.packet), (0, 0x82, 64));
    }

    #[test]
    fn the_dialect_is_parsed() {
        let parse = Command::parse;
        assert_eq!(parse("BOARD?"), Ok(Some(Command::Board)));
        assert_eq!(parse("fw?"), Ok(Some(Command::Firmware)));
        assert_eq!(parse("CHAN?"), Ok(Some(Command::Channel)));
        assert_eq!(parse("channel 2402"), Ok(Some(Command::SetChannel(2402))));
        assert_eq!(parse("MOD bt_low_energy"), Ok(Some(Command::SetModulation(1))));
        assert_eq!(parse("MODULATION?"), Ok(Some(Command::Modulation)));
        assert_eq!(parse("LED:USR 1"), Ok(Some(Command::SetLed(Led::User, true))));
        assert_eq!(parse("LED:RX off"), Ok(Some(Command::SetLed(Led::Rx, false))));
        assert_eq!(parse("LED:TX?"), Ok(Some(Command::Led(Led::Tx))));
        assert_eq!(parse("HGM 1"), Ok(Some(Command::SetHighGain(true))));
        assert_eq!(parse("SQUELCH -20"), Ok(Some(Command::SetSquelch(-20))));
        assert_eq!(parse("STOP"), Ok(Some(Command::Stop)));
        assert_eq!(
            parse("SPECAN? 2402000000 2480000000 5"),
            Ok(Some(Command::Specan {
                low: 2402,
                high: 2480,
                passes: 5
            }))
        );
        // Frequencies off the megahertz grid widen the scan; they do not shrink it.
        assert_eq!(
            parse("SPECAN? 2.4025e9 2.4795e9 1"),
            Ok(Some(Command::Specan {
                low: 2402,
                high: 2480,
                passes: 1
            }))
        );
        assert_eq!(parse("*IDN?"), Ok(None));
        assert_eq!(parse("TXTEST"), Ok(None));
    }

    #[test]
    fn what_the_device_would_mishandle_is_refused_before_it_is_sent() {
        let refused = |message: &str| Command::parse(message).unwrap_err();
        // The firmware clamps an out-of-range channel, and above 2794 switches to hopping.
        assert!(refused("CHAN 2267").contains("outside"));
        assert!(refused("CHAN 2795").contains("outside"));
        assert!(refused("CHAN 2402.5").contains("whole number"));
        assert!(refused("MOD FM").contains("not one of"));
        assert!(refused("LED:USR 2").contains("not 0 or 1"));
        assert!(refused("SQUELCH 128").contains("-128 to 127"));
        assert!(refused("SPECAN? 2.0e9 2.48e9 1").contains("2049 to 3072"));
        assert!(refused("SPECAN? 2.4e9 3.1e9 1").contains("2049 to 3072"));
        assert!(refused("SPECAN? 2.48e9 2.40e9 1").contains("above the start"));
        assert!(refused("SPECAN? 2.40e9 2.40e9 1").contains("above the start"));
        assert!(refused("SPECAN? 2.4e9 2.48e9 0").contains("passes"));
        assert!(refused("SPECAN? 2.4e9 2.48e9 201").contains("passes"));
        assert!(refused("SPECAN? 2.4e9 2.48e9").contains("3 argument"));
        assert!(refused("BOARD? 1").contains("0 argument"));
    }

    #[test]
    fn no_message_reaches_a_request_outside_the_receive_only_set() {
        // Transmit test, range test, repeater, raw symbols, packet injection, jamming, advertising,
        // register writes, amplifier settings, reset, and everything that touches the firmware.
        for forbidden in [
            2u8, 10, 13, 17, 20, 24, 25, 26, 29, 30, 31, 38, 54, 58, 59, 60, 65, 68, 71,
        ] {
            assert!(
                !REQUESTS.contains(&forbidden),
                "request {forbidden} must not be sendable"
            );
        }
        assert_eq!(REQUESTS.len(), 25);
    }

    #[test]
    fn scan_packets_are_decoded_with_big_endian_frequencies() {
        let mut bins = vec![(2402u16, -20i8); BINS_PER_PACKET];
        bins[1] = (2480, 5);
        let packet = specan_packet(&bins);
        assert_eq!(packet[PACKET_DATA..PACKET_DATA + 3], [0x09, 0x62, 0xEC]);
        assert_eq!(specan_bins(&packet).unwrap()[..2], [(2402, -20), (2480, 5)]);
        // A keep-alive, a packet of another type, a truncated packet.
        assert_eq!(specan_bins(&[3]), None);
        let mut other = packet.clone();
        other[0] = 1;
        assert_eq!(specan_bins(&other), None);
        assert_eq!(specan_bins(&packet[..63]), None);
    }

    #[test]
    fn readings_are_gathered_over_whole_passes_only() {
        let mut readings = Accumulator::new(2400, 2402);
        // The tail of a pass that was already running is left out.
        readings.add(2401, 100).unwrap();
        readings.add(2402, 100).unwrap();
        assert_eq!(readings.passes(), 0);
        for (mhz, raw) in [
            (2400, -40),
            (2401, -10),
            (2402, -40),
            (2400, -42),
            (2401, -30),
            (2402, -41),
        ] {
            readings.add(mhz, raw).unwrap();
        }
        assert_eq!(readings.passes(), 2);
        assert_eq!(
            readings.lines().unwrap(),
            "2400000000 -94 -95.0\n2401000000 -64 -74.0\n2402000000 -94 -94.5"
        );
        assert!(readings.add(2403, 0).unwrap_err().to_string().contains("outside"));
    }

    #[test]
    fn a_frequency_the_scan_skipped_is_an_error_not_a_gap() {
        let mut readings = Accumulator::new(2400, 2402);
        readings.add(2400, -40).unwrap();
        readings.add(2402, -40).unwrap();
        assert_eq!(readings.passes(), 1);
        assert!(readings
            .lines()
            .unwrap_err()
            .to_string()
            .contains("never reported 2401"));
    }

    #[tokio::test]
    async fn connecting_stops_the_radio_and_discards_what_was_queued() {
        let stale = specan_packet(&[(2402, 0); BINS_PER_PACKET]);
        let (device, sent) = scripted(vec![], vec![stale.clone(), stale, vec![]]);
        facade(device).await;
        assert_eq!(
            *sent.lock().unwrap(),
            [Sent::Out(REQ_STOP, 0, 0), Sent::In(REQ_GET_BOARD_ID, 0, 0, 1)]
        );
    }

    #[tokio::test]
    async fn a_device_that_refuses_the_board_request_is_not_an_ubertooth() {
        let (device, _) = scripted(
            vec![(
                REQ_GET_BOARD_ID,
                Err(Error::Protocol("the device refused the request".into())),
            )],
            vec![],
        );
        let Err(e) = UbertoothFacade::connect(Box::new(device), Duration::from_millis(50)).await else {
            panic!("connected");
        };
        assert!(e.to_string().contains("does not answer like an Ubertooth"), "{e}");
    }

    #[tokio::test]
    async fn queries_decode_the_firmwares_answers() {
        let mut serial = vec![0u8];
        serial.extend(0x10u8..0x20);
        let mut revision = vec![0, 0, 13];
        revision.extend_from_slice(b"2020-12-R1\0\0\0");
        let mut compile = vec![9];
        compile.extend_from_slice(b"built now");
        let (device, sent) = scripted(
            vec![
                (REQ_GET_BOARD_ID, Ok(vec![1])),
                (REQ_GET_BOARD_ID, Ok(vec![1])),
                (REQ_GET_BOARD_ID, Ok(vec![9])),
                (REQ_GET_REV_NUM, Ok(revision)),
                (REQ_GET_REV_NUM, Ok(vec![0x39, 0x30])),
                (REQ_GET_COMPILE_INFO, Ok(compile)),
                (REQ_GET_SERIAL, Ok(serial)),
                (REQ_GET_PARTNUM, Ok(vec![0, 0x18, 0x11, 0x00, 0x25])),
                (REQ_GET_CHANNEL, Ok(vec![0x89, 0x09])),
                (REQ_GET_MOD, Ok(vec![1])),
                (REQ_GET_SQUELCH, Ok(vec![0xEC])),
                (REQ_GET_PALEVEL, Ok(vec![7])),
                (REQ_GET_HGM, Ok(vec![1])),
                (REQ_PING, Ok(vec![])),
            ],
            vec![],
        );
        let mut facade = facade(device).await;
        assert_eq!(ask(&mut facade, "BOARD?").await, "Ubertooth One");
        assert_eq!(ask(&mut facade, "BOARD?").await, "board 9");
        assert_eq!(ask(&mut facade, "FW?").await, "2020-12-R1");
        // Old firmware answers with a bare 16-bit number.
        assert_eq!(ask(&mut facade, "FW?").await, "12345");
        assert_eq!(ask(&mut facade, "COMPILE?").await, "built now");
        assert_eq!(ask(&mut facade, "API?").await, "1.07");
        assert_eq!(
            ask(&mut facade, "SERIAL?").await,
            "101112131415161718191a1b1c1d1e1f"
        );
        assert_eq!(ask(&mut facade, "PARTNUM?").await, "25001118");
        assert_eq!(ask(&mut facade, "CHAN?").await, "2441");
        assert_eq!(ask(&mut facade, "MOD?").await, "BT_LOW_ENERGY");
        assert_eq!(ask(&mut facade, "SQUELCH?").await, "-20");
        assert_eq!(ask(&mut facade, "PALEVEL?").await, "7");
        assert_eq!(ask(&mut facade, "HGM?").await, "1");
        assert_eq!(ask(&mut facade, "PING?").await, "1");
        assert_eq!(error(&mut facade).await, "0,\"No error\"");
        assert!(sent.lock().unwrap().contains(&Sent::In(REQ_GET_SERIAL, 0, 0, 17)));
        assert!(sent.lock().unwrap().contains(&Sent::In(REQ_PING, 0, 0, 0)));
    }

    #[tokio::test]
    async fn settings_travel_in_the_value_field() {
        let (device, sent) = scripted(vec![], vec![]);
        let mut facade = facade(device).await;
        for message in [
            "CHAN 2402",
            "MOD NONE",
            "LED:USR 1",
            "LED:TX 0",
            "HGM 1",
            "SQUELCH -20",
        ] {
            facade.write_message(message.as_bytes()).await.unwrap();
        }
        assert_eq!(error(&mut facade).await, "0,\"No error\"");
        assert_eq!(
            sent.lock().unwrap()[2..],
            [
                Sent::Out(REQ_SET_CHANNEL, 2402, 0),
                Sent::Out(REQ_SET_MOD, 3, 0),
                Sent::Out(REQ_SET_USRLED, 1, 0),
                Sent::Out(REQ_SET_TXLED, 0, 0),
                Sent::Out(REQ_SET_HGM, 1, 0),
                Sent::Out(REQ_SET_SQUELCH, 0x00EC, 0),
            ]
        );
    }

    #[tokio::test]
    async fn problems_are_queued_as_instrument_errors() {
        let (mut device, sent) = scripted(vec![(REQ_GET_SERIAL, Ok(vec![1; 17]))], vec![]);
        device.refuse_out = Some(REQ_SET_MOD);
        let mut facade = facade(device).await;
        let before = sent.lock().unwrap().len();
        facade.write_message(b"TXTEST").await.unwrap();
        facade.write_message(b"CHAN 9999").await.unwrap();
        // Nothing went to the device for either.
        assert_eq!(sent.lock().unwrap().len(), before);
        facade.write_message(b"MOD NONE").await.unwrap();
        facade.write_message(b"SERIAL?").await.unwrap();
        assert!(error(&mut facade).await.starts_with("-113,\"Undefined header"));
        assert!(error(&mut facade)
            .await
            .starts_with("-102,\"Syntax error; 9999 MHz is outside"));
        assert_eq!(
            error(&mut facade).await,
            "-230,\"the device refused the request\""
        );
        assert!(error(&mut facade)
            .await
            .starts_with("-230,\"the device could not read its serial"));
        assert_eq!(error(&mut facade).await, "0,\"No error\"");
        assert!(matches!(
            facade.read_message(Duration::from_millis(7)).await,
            Err(Error::Timeout(7))
        ));
    }

    /// Packets of a scan from 2400 to 2409 MHz that started before the host listened.
    fn running_scan(passes: usize) -> Vec<Vec<u8>> {
        let stream: Vec<(u16, i8)> = (0..passes * 10 + 32)
            .map(|i| {
                let mhz = 2400 + ((i + 7) % 10) as u16;
                // 2405 MHz is busy on the second whole pass only.
                let busy = mhz == 2405 && (i + 7) / 10 == 2;
                (mhz, if busy { -10 } else { -40 })
            })
            .collect();
        stream
            .as_chunks::<BINS_PER_PACKET>()
            .0
            .iter()
            .map(|bins| specan_packet(bins))
            .collect()
    }

    #[tokio::test]
    async fn a_scan_is_started_gathered_and_always_stopped() {
        let mut bulk = vec![vec![]]; // quiet when connecting
        bulk.push(vec![]); // quiet before the scan
        let mut packets = running_scan(3);
        packets.insert(1, vec![3]); // a keep-alive in between
        bulk.extend(packets);
        let (device, sent) = scripted(vec![], bulk);
        let mut facade = facade(device).await;
        let answer = ask(&mut facade, "SPECAN? 2400000000 2409000000 3").await;
        let lines: Vec<&str> = answer.lines().collect();
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[0], "2400000000 -94 -94.0");
        assert_eq!(lines[5], "2405000000 -64 -84.0");
        assert_eq!(lines[9], "2409000000 -94 -94.0");
        assert_eq!(
            sent.lock().unwrap()[2..],
            [
                Sent::Out(REQ_STOP, 0, 0),
                Sent::Out(REQ_SPECAN, 2400, 2409),
                Sent::Out(REQ_STOP, 0, 0),
            ]
        );
        assert_eq!(error(&mut facade).await, "0,\"No error\"");
    }

    #[tokio::test]
    async fn a_scan_that_dies_is_still_stopped() {
        // The device falls silent after one packet.
        let (device, sent) = scripted(vec![], vec![vec![], vec![], running_scan(1).remove(0)]);
        let mut facade = facade(device).await;
        let outcome = facade.write_message(b"SPECAN? 2400000000 2409000000 3").await;
        assert!(matches!(outcome, Err(Error::Timeout(_))), "{outcome:?}");
        assert_eq!(sent.lock().unwrap().last(), Some(&Sent::Out(REQ_STOP, 0, 0)));
    }

    #[tokio::test]
    async fn a_scan_the_device_refuses_is_an_instrument_error() {
        let (mut device, sent) = scripted(vec![], vec![]);
        device.refuse_out = Some(REQ_SPECAN);
        let mut facade = facade(device).await;
        facade
            .write_message(b"SPECAN? 2400000000 2409000000 1")
            .await
            .unwrap();
        assert_eq!(
            error(&mut facade).await,
            "-230,\"the device refused the request\""
        );
        // A request that failed may still have been taken, so the radio is stopped anyway.
        assert_eq!(
            sent.lock().unwrap()[2..],
            [
                Sent::Out(REQ_STOP, 0, 0),
                Sent::Out(REQ_SPECAN, 2400, 2409),
                Sent::Out(REQ_STOP, 0, 0),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_that_never_finishes_ends_by_the_clock() {
        // One packet a second that is not scan data: each read succeeds, no pass completes.
        let (mut device, sent) = scripted(vec![], vec![vec![], vec![]]);
        device.trickle = Some(Duration::from_secs(1));
        let mut facade = facade(device).await;
        let started = tokio::time::Instant::now();
        let outcome = facade.write_message(b"SPECAN? 2400000000 2409000000 1").await;
        let why = match outcome {
            Err(Error::Protocol(why)) => why,
            Ok(()) => error(&mut facade).await,
            other => panic!("{other:?}"),
        };
        // By the clock, not by the count of packets, which would take a minute and a half here.
        assert!(why.contains("did not complete 1 pass(es) in 5 s"), "{why}");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        assert!(sent.lock().unwrap().contains(&Sent::Out(REQ_STOP, 0, 0)));
        let stops = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|s| **s == Sent::Out(REQ_STOP, 0, 0))
            .count();
        assert_eq!(stops, 3, "stopped when connecting, before the scan and after it");
    }

    #[tokio::test]
    async fn a_scan_reporting_a_foreign_frequency_fails_instead_of_guessing() {
        let mut packet = running_scan(1).remove(0);
        // Corrupt the fourth reading (the first one counted): 2400 MHz becomes 2500.
        packet[PACKET_DATA + 9..PACKET_DATA + 11].copy_from_slice(&2500u16.to_be_bytes());
        let (device, sent) = scripted(vec![], vec![vec![], vec![], packet]);
        let mut facade = facade(device).await;
        facade
            .write_message(b"SPECAN? 2400000000 2409000000 1")
            .await
            .unwrap();
        assert!(error(&mut facade).await.contains("2500 MHz, outside"));
        assert_eq!(sent.lock().unwrap().last(), Some(&Sent::Out(REQ_STOP, 0, 0)));
    }
}
