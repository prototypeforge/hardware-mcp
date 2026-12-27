//! DVB-T sticks with a Realtek RTL2832U and a Rafael Micro R820T or R820T2 tuner
//! as a receiver, and a façade that lets one be driven with text messages like
//! every other instrument. Receive only: the hardware cannot transmit.
//!
//! The RTL2832U is switched past its television demodulator, so it hands over
//! the tuner's signal as 8-bit I/Q samples. Its registers, and the tuner behind
//! its I2C bus, are reached with vendor control requests; the samples come out
//! of bulk endpoint 0x81. The tuner mixes the wanted frequency down to
//! 3.57 MHz, and the RTL2832U takes it from there to zero.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?` | `RTL2832U R820T` |
//! | `STATUS?` | the settings below and whether the tuner is locked, as JSON |
//! | `FREQ <hz>`, `FREQ?` | centre frequency |
//! | `RATE <hz>`, `RATE?` | samples per second, which is also the bandwidth |
//! | `GAIN <db>`, `GAIN AUTO`, `GAIN?` | tuner gain |
//! | `PPM <n>`, `PPM?` | correction of the stick's crystal |
//! | `LEVEL?` | mean power of the whole bandwidth, in dB of full scale |
//! | `IQ? <count>` | samples in a row, I and Q in turn, as JSON |
//! | `SPECAN? <start> <stop> <passes>` | spectrum: a line `freq peak average` per step |
//!
//! Register facts follow the R820T register description and what the Osmocom
//! rtl-sdr project found out about the RTL2832U.
use std::collections::VecDeque;
use std::f64::consts::PI;
use std::ops::RangeInclusive;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{Transport, VendorUsb, VendorUsbId};
use serde_json::json;

pub const IDS: [(u16, u16); 2] = [(0x0bda, 0x2838), (0x0bda, 0x2832)];
/// Both chips run from this crystal.
pub const CRYSTAL: f64 = 28_800_000.0;
/// Where the tuner puts the wanted frequency.
pub const INTERMEDIATE: u64 = 3_570_000;
/// What the R820T is made for.
pub const FREQUENCIES: RangeInclusive<u64> = 24_000_000..=1_766_000_000;
/// Sample rates that work without losing samples: these two ranges.
pub const LOW_RATES: RangeInclusive<u32> = 225_001..=300_000;
pub const HIGH_RATES: RangeInclusive<u32> = 900_001..=2_560_000;
pub const MAX_PASSES: u32 = 100;
/// Most samples one `IQ?` returns.
pub const MAX_SAMPLES: usize = 4096;

/// The I2C address of the tuner, as the RTL2832U takes it.
pub const TUNER: u16 = 0x34;
/// Bytes per bulk read: 8192 samples.
pub const TRANSFER: usize = 16_384;

// The blocks behind the RTL2832U's control requests; the demodulator is block 0.
const USB: u16 = 1;
const SYSTEM: u16 = 2;
const I2C: u16 = 6;
const WRITE: u16 = 0x10;

const PATIENCE: Duration = Duration::from_millis(500);

/// The spectrum: 256 points at 2.56 MS/s are steps of 10 kHz, of which the
/// middle 200, 2 MHz, are used.
const SCAN_RATE: u32 = 2_560_000;
const POINTS: usize = 256;
const FINE: u64 = 10_000;
const HOP: u64 = 2_000_000;

/// How to find the stick on USB.
pub fn usb_id(serial: Option<String>) -> VendorUsbId {
    VendorUsbId {
        ids: IDS.to_vec(),
        serial,
        interface: 0,
        alternate: 0,
        bulk_in: 0x81,
        bulk_out: None,
        packet: TRANSFER,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Model,
    Status,
    Frequency(Option<u64>),
    Rate(Option<u32>),
    /// `Some(None)` is automatic gain.
    Gain(Option<Option<f64>>),
    Ppm(Option<i32>),
    Level,
    Samples(usize),
    Spectrum {
        start: u64,
        stop: u64,
        passes: u32,
    },
}

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let number = |s: &str| {
            s.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| format!("{s:?} is not a number"))
        };
        let frequency = |s: &str| {
            let hz = number(s)?.round() as u64;
            if FREQUENCIES.contains(&hz) {
                Ok(hz)
            } else {
                Err(format!("{hz} Hz is outside the tuner's 24 to 1766 MHz"))
            }
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["STATUS?"] => Self::Status,
            ["FREQ?"] => Self::Frequency(None),
            ["FREQ", hz] => Self::Frequency(Some(frequency(hz)?)),
            ["RATE?"] => Self::Rate(None),
            ["RATE", hz] => {
                let rate = number(hz)?.round() as u32;
                if !LOW_RATES.contains(&rate) && !HIGH_RATES.contains(&rate) {
                    return Err(format!(
                        "{rate} samples per second is outside 225001 to 300000 and 900001 to 2560000"
                    ));
                }
                Self::Rate(Some(rate))
            }
            ["GAIN?"] => Self::Gain(None),
            ["GAIN", "AUTO"] => Self::Gain(Some(None)),
            ["GAIN", db] => {
                let db = number(db)?;
                if !(0.0..=50.0).contains(&db) {
                    return Err(format!("a gain of {db} dB is outside 0 to 50"));
                }
                Self::Gain(Some(Some(db)))
            }
            ["PPM?"] => Self::Ppm(None),
            ["PPM", n] => Self::Ppm(Some(
                n.parse()
                    .ok()
                    .filter(|n| (-200..=200).contains(n))
                    .ok_or_else(|| format!("{n:?} is not a whole number from -200 to 200"))?,
            )),
            ["LEVEL?"] => Self::Level,
            ["IQ?", n] => Self::Samples(
                n.parse()
                    .ok()
                    .filter(|n| (1..=MAX_SAMPLES).contains(n))
                    .ok_or_else(|| format!("{n:?} is not a number of samples from 1 to {MAX_SAMPLES}"))?,
            ),
            ["SPECAN?", start, stop, passes] => {
                let (start, stop) = (frequency(start)?, frequency(stop)?);
                if start >= stop {
                    return Err("the scan must end above its start".into());
                }
                Self::Spectrum {
                    start,
                    stop,
                    passes: passes
                        .parse()
                        .ok()
                        .filter(|n| (1..=MAX_PASSES).contains(n))
                        .ok_or_else(|| {
                            format!("{passes:?} is not a number of passes from 1 to {MAX_PASSES}")
                        })?,
                }
            }
            _ => return Err(format!("{text:?} is not an RTL-SDR facade command")),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// The tuner's registers 0x05 to 0x1F after power-up, as its maker sets them.
const TUNER_START: [u8; 27] = [
    0x83, 0x32, 0x75, 0xC0, 0x40, 0xD6, 0x6C, 0xF5, 0x63, 0x75, 0x68, 0x6C, 0x83, 0x80, 0x00, 0x0F, 0x00,
    0xC0, 0x30, 0x48, 0xCC, 0x60, 0x00, 0x54, 0xAE, 0x4A, 0xC0,
];
const FIRST: u8 = 0x05;

/// The tracking filter by frequency in MHz: from where, the open-drain bit of
/// register 0x17, the filter's place in 0x1A, and its capacitors in 0x1B.
const FILTERS: [(u64, u8, u8, u8); 18] = [
    (0, 0x08, 0x02, 0xDF),
    (50, 0x08, 0x02, 0xBE),
    (55, 0x08, 0x02, 0x8B),
    (60, 0x08, 0x02, 0x7B),
    (65, 0x08, 0x02, 0x69),
    (70, 0x08, 0x02, 0x58),
    (75, 0x00, 0x02, 0x44),
    (90, 0x00, 0x02, 0x34),
    (110, 0x00, 0x02, 0x24),
    (140, 0x00, 0x02, 0x14),
    (180, 0x00, 0x02, 0x13),
    (250, 0x00, 0x02, 0x11),
    (280, 0x00, 0x02, 0x00),
    (310, 0x00, 0x41, 0x00),
    (450, 0x00, 0x41, 0x00),
    (588, 0x00, 0x40, 0x00),
    (650, 0x00, 0x40, 0x00),
    (2000, 0x00, 0x40, 0x00),
];

/// What each step of the two amplifiers adds, in tenths of a dB.
const LNA_STEPS: [i32; 16] = [0, 9, 13, 40, 38, 13, 31, 22, 26, 31, 26, 14, 19, 5, 35, 13];
const MIXER_STEPS: [i32; 16] = [0, 5, 10, 10, 19, 9, 10, 25, 17, 10, 8, 16, 13, 6, 3, -8];

/// The steps of the two amplifiers that reach `db`, or the most there is, and what they give.
fn gain_steps(db: f64) -> (u8, u8, f64) {
    let wanted = (db * 10.0).round() as i32;
    let (mut lna, mut mixer, mut total) = (0, 0, 0);
    for _ in 0..15 {
        if total >= wanted {
            break;
        }
        lna += 1;
        total += LNA_STEPS[lna];
        if total >= wanted {
            break;
        }
        // The mixer's last step takes gain away.
        if mixer < 14 {
            mixer += 1;
            total += MIXER_STEPS[mixer];
        }
    }
    (lna as u8, mixer as u8, f64::from(total) / 10.0)
}

/// The synthesizer's settings for one oscillator frequency.
#[derive(Debug, PartialEq)]
struct Synthesizer {
    /// The oscillator runs 2 to 64 times as fast, two to this power plus one.
    divider: u8,
    whole: u32,
    fraction: u16,
}

fn synthesizer(oscillator: u64, crystal: f64) -> Option<Synthesizer> {
    // The oscillator itself covers 1.76 to 3.54 GHz.
    let divider = (0..6u8).find(|d| (1_760_000_000..3_540_000_000).contains(&(oscillator << (d + 1))))?;
    let turns = (oscillator << (divider + 1)) as f64 / (2.0 * crystal);
    let steps = (turns * 65536.0).round() as u64;
    let (whole, fraction) = ((steps >> 16) as u32, steps as u16);
    // 13 is the least the counter can do, 63 + 13 the most its bits hold.
    (13..=76).contains(&whole).then_some(Synthesizer {
        divider,
        whole,
        fraction,
    })
}

/// In place, for a number of points that is a power of two.
fn transform(re: &mut [f64], im: &mut [f64], turn: &[(f64, f64)]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut length = 2;
    while length <= n {
        let (half, step) = (length / 2, n / length);
        for start in (0..n).step_by(length) {
            for k in 0..half {
                let (c, s) = turn[k * step];
                let (a, b) = (start + k, start + k + half);
                let (x, y) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                (re[b], im[b]) = (re[a] - x, im[a] - y);
                (re[a], im[a]) = (re[a] + x, im[a] + y);
            }
        }
        length *= 2;
    }
}

/// Turns samples into power per 10 kHz.
struct Analyzer {
    window: Vec<f64>,
    turn: Vec<(f64, f64)>,
    scale: f64,
}

impl Analyzer {
    fn new() -> Self {
        let window: Vec<f64> = (0..POINTS)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / POINTS as f64).cos())
            .collect();
        let energy: f64 = window.iter().map(|w| w * w).sum();
        Self {
            // The steps of a signal add up to its mean power; 1 is full scale.
            scale: 1.0 / (POINTS as f64 * energy),
            turn: (0..POINTS / 2)
                .map(|k| (-2.0 * PI * k as f64 / POINTS as f64).sin_cos())
                .map(|(s, c)| (c, s))
                .collect(),
            window,
        }
    }

    /// Mean power of each step, from the lowest frequency; the middle is at `POINTS / 2`.
    /// `zero`: what the samples are when there is no signal.
    fn power(&self, bytes: &[u8], zero: (f64, f64)) -> Vec<f64> {
        let samples = iq(bytes);
        let (mi, mq) = zero;
        let mut power = vec![0.0; POINTS];
        let mut blocks = 0.0;
        for block in samples.as_chunks::<POINTS>().0 {
            let mut re: Vec<f64> = block
                .iter()
                .zip(&self.window)
                .map(|((i, _), w)| (i - mi) * w)
                .collect();
            let mut im: Vec<f64> = block
                .iter()
                .zip(&self.window)
                .map(|((_, q), w)| (q - mq) * w)
                .collect();
            transform(&mut re, &mut im, &self.turn);
            for (k, (r, i)) in re.iter().zip(&im).enumerate() {
                power[(k + POINTS / 2) % POINTS] += (r * r + i * i) * self.scale;
            }
            blocks += 1.0;
        }
        power.iter().map(|p| p / f64::max(blocks, 1.0)).collect()
    }
}

/// Samples from -1 to 1.
fn iq(bytes: &[u8]) -> Vec<(f64, f64)> {
    let level = |b: u8| (f64::from(b) - 127.5) / 127.5;
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (level(p[0]), level(p[1])))
        .collect()
}

/// In dB, with a floor below anything 8 bits can show.
fn db(power: f64) -> f64 {
    (10.0 * power.max(1e-15).log10() * 100.0).round() / 100.0
}

/// Steps of a scan: 10 kHz up to 20 MHz wide, 100 kHz up to 200 MHz, else 1 MHz.
pub fn step(start: u64, stop: u64) -> u64 {
    match stop - start {
        0..=20_000_000 => FINE,
        20_000_001..=200_000_000 => 10 * FINE,
        _ => 100 * FINE,
    }
}

pub struct Facade {
    usb: Box<dyn VendorUsb>,
    /// What was last written to the tuner's registers from `FIRST` on.
    tuner: [u8; 27],
    frequency: u64,
    rate: u32,
    /// `None`: automatic.
    gain: Option<f64>,
    ppm: i32,
    locked: bool,
    analyzer: Analyzer,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Switch the stick to delivering samples and set its tuner up at 100 MHz,
    /// 2.048 MS/s and about 30 dB.
    pub async fn connect(usb: Box<dyn VendorUsb>) -> Result<Self> {
        let mut f = Self {
            usb,
            tuner: TUNER_START,
            frequency: 100_000_000,
            rate: 2_048_000,
            gain: None,
            ppm: 0,
            locked: false,
            analyzer: Analyzer::new(),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        f.start_receiver().await?;
        f.repeater(true).await?;
        let id = f.tuner_read(1).await;
        f.repeater(false).await?;
        if !matches!(id.as_deref(), Ok([0x69])) {
            return Err(Error::Unsupported(
                "this RTL2832U stick has no R820T or R820T2 tuner; others are not supported yet".into(),
            ));
        }
        // The tuner delivers one signal at an intermediate frequency, upside
        // down: no zero-IF mode, only the I converter, and turned over.
        f.demod(1, 0xB1, &[0x1A]).await?;
        f.demod(0, 0x08, &[0x4D]).await?;
        f.demod(1, 0x15, &[0x01]).await?;
        f.repeater(true).await?;
        f.start_tuner().await?;
        f.repeater(false).await?;
        f.set_gain(Some(30.0)).await?;
        f.set_rate(f.rate).await?;
        f.tune(f.frequency).await?;
        Ok(f)
    }

    async fn register(&mut self, block: u16, address: u16, data: &[u8]) -> Result<()> {
        self.usb
            .control_write(0, address, block << 8 | WRITE, data, PATIENCE)
            .await
    }

    /// Write a register of the demodulator; two bytes go highest first.
    async fn demod(&mut self, page: u16, address: u16, data: &[u8]) -> Result<()> {
        self.usb
            .control_write(0, address << 8 | 0x20, WRITE | page, data, PATIENCE)
            .await?;
        // A read makes the write take effect before the next one.
        self.usb
            .control_in(0, 0x01 << 8 | 0x20, 0x0A, 1, PATIENCE)
            .await
            .map(drop)
    }

    async fn restart_demod(&mut self) -> Result<()> {
        self.demod(1, 0x01, &[0x14]).await?;
        self.demod(1, 0x01, &[0x10]).await
    }

    async fn start_receiver(&mut self) -> Result<()> {
        // USB: on, 512-byte packets, endpoint held in reset.
        self.register(USB, 0x2000, &[0x09]).await?;
        self.register(USB, 0x2158, &[0x00, 0x02]).await?;
        self.register(USB, 0x2148, &[0x10, 0x02]).await?;
        // Demodulator and converters on.
        self.register(SYSTEM, 0x300B, &[0x22]).await?;
        self.register(SYSTEM, 0x3000, &[0xE8]).await?;
        self.restart_demod().await?;
        // No spectrum inversion, no frequency shift.
        self.demod(1, 0x15, &[0x00]).await?;
        for address in 0x16..=0x1B {
            self.demod(1, address, &[0x00]).await?;
        }
        // The low-pass filter before the output: half of its symmetric
        // coefficients, eight of 8 bits and eight of 12.
        let short: [i8; 8] = [-54, -36, -41, -40, -32, -14, 14, 53];
        let long: [u16; 8] = [101, 156, 215, 273, 327, 372, 404, 421];
        let mut filter: Vec<u8> = short.iter().map(|c| *c as u8).collect();
        for pair in long.as_chunks::<2>().0 {
            filter.extend([
                (pair[0] >> 4) as u8,
                (pair[0] << 4 | pair[1] >> 8) as u8,
                pair[1] as u8,
            ]);
        }
        for (i, byte) in filter.into_iter().enumerate() {
            self.demod(1, 0x1C + i as u16, &[byte]).await?;
        }
        for (page, address, value) in [
            // Samples instead of television, automatic digital gain off.
            (0, 0x19, 0x05),
            // The state machine's hold bits, and its gain loops off.
            (1, 0x93, 0xF0),
            (1, 0x94, 0x0F),
            (1, 0x11, 0x00),
            (1, 0x04, 0x00),
            // No filtering of packets, the default data path.
            (0, 0x61, 0x60),
            (0, 0x06, 0x80),
            // Zero-IF mode with its corrections, and the crystal output off.
            (1, 0xB1, 0x1B),
            (0, 0x0D, 0x83),
        ] {
            self.demod(page, address, &[value]).await?;
        }
        Ok(())
    }

    /// Connect the tuner's I2C bus to the RTL2832U's, or cut it off, which
    /// keeps the traffic's noise away from it.
    async fn repeater(&mut self, on: bool) -> Result<()> {
        self.demod(1, 0x01, &[if on { 0x18 } else { 0x10 }]).await
    }

    /// The tuner's first registers. They come with their bits in reverse order.
    async fn tuner_read(&mut self, count: u16) -> Result<Vec<u8>> {
        self.register(I2C, TUNER, &[0x00]).await?;
        let bytes = self.usb.control_in(0, TUNER, I2C << 8, count, PATIENCE).await?;
        if bytes.len() < usize::from(count) {
            return Err(Error::Protocol(
                "the tuner sent fewer bytes than asked for".into(),
            ));
        }
        Ok(bytes.into_iter().map(u8::reverse_bits).collect())
    }

    /// Change the bits of a tuner register that `mask` has.
    async fn tuner_set(&mut self, address: u8, value: u8, mask: u8) -> Result<()> {
        let kept = &mut self.tuner[usize::from(address - FIRST)];
        *kept = *kept & !mask | value & mask;
        let value = *kept;
        self.register(I2C, TUNER, &[address, value]).await
    }

    async fn tuner_sets(&mut self, changes: &[(u8, u8, u8)]) -> Result<()> {
        for &(address, value, mask) in changes {
            self.tuner_set(address, value, mask).await?;
        }
        Ok(())
    }

    /// Needs the repeater on, as everything below that sets tuner registers.
    async fn start_tuner(&mut self) -> Result<()> {
        self.tuner = TUNER_START;
        for (i, chunk) in TUNER_START.chunks(7).enumerate() {
            let mut message = vec![FIRST + 7 * i as u8];
            message.extend_from_slice(chunk);
            self.register(I2C, TUNER, &message).await?;
        }
        // Calibrate the channel filter, with the oscillator at 56 MHz.
        self.tuner_sets(&[
            (0x0C, 0x00, 0x0F),
            (0x13, 0x31, 0x3F),
            (0x1D, 0x00, 0x38),
            (0x0B, 0x6B, 0x60),
            (0x0F, 0x04, 0x04),
            (0x10, 0x00, 0x03),
        ])
        .await?;
        self.oscillate(56_000_000).await?;
        self.tuner_sets(&[(0x0B, 0x10, 0x10), (0x0B, 0x00, 0x10), (0x0F, 0x00, 0x04)])
            .await?;
        let code = match self.tuner_read(5).await?[4] & 0x0F {
            // It gave up; the widest setting is the safe one.
            0x0F => 0,
            code => code,
        };
        self.tuner_sets(&[
            // The channel filter, 6 MHz wide, its high-pass corner and gain.
            (0x0A, 0x10 | code, 0x1F),
            (0x0B, 0x6B, 0xEF),
            (0x07, 0x00, 0x80),
            (0x06, 0x10, 0x30),
            (0x1E, 0x60, 0x60),
            (0x05, 0x00, 0x80),
            (0x1F, 0x00, 0x80),
            (0x0F, 0x00, 0x80),
            (0x19, 0x60, 0x60),
            // Where the automatic gain of the amplifiers starts and stops.
            (0x1D, 0xE5, 0xC7),
            (0x1C, 0x24, 0xF8),
            (0x0D, 0x53, 0xFF),
            (0x0E, 0x75, 0xFF),
            // The antenna input for air, not cable.
            (0x05, 0x00, 0x60),
            (0x06, 0x00, 0x08),
            // Currents of the synthesizer and the filter.
            (0x11, 0x38, 0x38),
            (0x17, 0x30, 0x30),
            (0x0A, 0x40, 0x60),
            // Speed of the automatic gain.
            (0x06, 0x00, 0x40),
            (0x1D, 0x18, 0x38),
            (0x1C, 0x24, 0x04),
            (0x1E, 0x0E, 0x1F),
            (0x1A, 0x20, 0x30),
        ])
        .await
    }

    fn crystal(&self) -> f64 {
        CRYSTAL * (1.0 + f64::from(self.ppm) / 1e6)
    }

    /// Set the tuner's oscillator and look whether it locks.
    async fn oscillate(&mut self, hz: u64) -> Result<()> {
        let Some(set) = synthesizer(hz, self.crystal()) else {
            return Err(Error::Protocol(format!(
                "the tuner's oscillator does not reach {hz} Hz"
            )));
        };
        // Reference undivided, automatic tuning at its fastest, some current.
        self.tuner_sets(&[(0x10, 0x00, 0x10), (0x1A, 0x00, 0x0C), (0x12, 0x80, 0xE0)])
            .await?;
        let above = (set.whole - 13) as u8;
        let [low, high] = set.fraction.to_le_bytes();
        self.tuner_sets(&[
            (0x10, set.divider << 5, 0xE0),
            (0x14, (above / 4) | ((above % 4) << 6), 0xFF),
            // The fractional part off when there is none.
            (0x12, if set.fraction == 0 { 0x08 } else { 0x00 }, 0x08),
            (0x16, high, 0xFF),
            (0x15, low, 0xFF),
        ])
        .await?;
        for attempt in 0..2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
            self.locked = self.tuner_read(3).await?[2] & 0x40 != 0;
            if self.locked {
                break;
            }
            if attempt == 0 {
                // More current helps it.
                self.tuner_set(0x12, 0x60, 0xE0).await?;
            }
        }
        // Slower automatic tuning from here on.
        self.tuner_set(0x1A, 0x08, 0x08).await
    }

    async fn tune(&mut self, hz: u64) -> Result<()> {
        let oscillator = hz + INTERMEDIATE;
        let (_, drain, place, capacitors) = *FILTERS
            .iter()
            .rev()
            .find(|(from, ..)| oscillator / 1_000_000 >= *from)
            .unwrap_or(&FILTERS[0]);
        self.repeater(true).await?;
        self.tuner_sets(&[
            (0x17, drain, 0x08),
            (0x1A, place, 0xC3),
            (0x1B, capacitors, 0xFF),
            (0x10, 0x00, 0x0B),
            (0x08, 0x00, 0x3F),
            (0x09, 0x00, 0x3F),
        ])
        .await?;
        let done = self.oscillate(oscillator).await;
        self.repeater(false).await?;
        done?;
        self.frequency = hz;
        if self.locked {
            Ok(())
        } else {
            Err(Error::Protocol(format!("the tuner did not lock at {hz} Hz")))
        }
    }

    async fn set_rate(&mut self, rate: u32) -> Result<()> {
        // The resampler's ratio, and the shift from the intermediate frequency to zero.
        let ratio = (CRYSTAL * 4_194_304.0 / f64::from(rate)) as u32 & 0x0FFF_FFFC;
        let shift = -((INTERMEDIATE as f64 * 4_194_304.0 / self.crystal()) as i32);
        self.demod(1, 0x9F, &((ratio >> 16) as u16).to_be_bytes()).await?;
        self.demod(1, 0xA1, &(ratio as u16).to_be_bytes()).await?;
        let trim = (-f64::from(self.ppm) * 16_777_216.0 / 1e6) as i16;
        self.demod(1, 0x3F, &[trim as u8]).await?;
        self.demod(1, 0x3E, &[(trim >> 8) as u8 & 0x3F]).await?;
        self.demod(1, 0x19, &[(shift >> 16) as u8 & 0x3F]).await?;
        self.demod(1, 0x1A, &[(shift >> 8) as u8]).await?;
        self.demod(1, 0x1B, &[shift as u8]).await?;
        self.restart_demod().await?;
        self.rate = rate;
        Ok(())
    }

    async fn set_gain(&mut self, gain: Option<f64>) -> Result<()> {
        self.repeater(true).await?;
        self.gain = match gain {
            None => {
                // Both amplifiers on their own, the last stage at 26.5 dB.
                self.tuner_sets(&[(0x05, 0x00, 0x10), (0x07, 0x10, 0x10), (0x0C, 0x0B, 0x9F)])
                    .await?;
                None
            }
            Some(wanted) => {
                let (lna, mixer, reached) = gain_steps(wanted);
                self.tuner_sets(&[
                    (0x05, 0x10 | lna, 0x1F),
                    (0x07, mixer, 0x1F),
                    // The last stage at 16.3 dB.
                    (0x0C, 0x08, 0x9F),
                ])
                .await?;
                Some(reached)
            }
        };
        self.repeater(false).await
    }

    /// Empty the stick's buffer and skip what it held from before.
    async fn fresh(&mut self) -> Result<()> {
        self.register(USB, 0x2148, &[0x10, 0x02]).await?;
        self.register(USB, 0x2148, &[0x00, 0x00]).await?;
        for _ in 0..2 {
            self.block().await?;
        }
        Ok(())
    }

    async fn block(&mut self) -> Result<Vec<u8>> {
        let bytes = self.usb.bulk_in(Duration::from_millis(1000)).await?;
        if bytes.len() < TRANSFER {
            return Err(Error::Protocol(format!(
                "the stick sent {} of {TRANSFER} bytes",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    async fn spectrum(&mut self, start: u64, stop: u64, passes: u32) -> Result<String> {
        let (frequency, rate) = (self.frequency, self.rate);
        self.set_rate(SCAN_RATE).await?;
        let scanned = self.scan(start, stop, passes).await;
        // Back to what was set, also after a failure that left the link alive.
        if !matches!(scanned, Err(Error::Transport(_))) {
            self.set_rate(rate).await?;
            self.tune(frequency).await?;
        }
        scanned
    }

    /// What the samples are when there is no signal, which would show as one in
    /// the middle of every hop. A carrier that happens to be in the middle must
    /// not count, so this is the median over a few places near `hz`.
    async fn zero(&mut self, hz: u64) -> Result<(f64, f64)> {
        let (mut i, mut q) = (Vec::new(), Vec::new());
        for n in 0..5 {
            self.tune(hz + n * 37_000).await?;
            self.fresh().await?;
            let samples = iq(&self.block().await?);
            let count = samples.len() as f64;
            i.push(samples.iter().map(|s| s.0).sum::<f64>() / count);
            q.push(samples.iter().map(|s| s.1).sum::<f64>() / count);
        }
        i.sort_by(f64::total_cmp);
        q.sort_by(f64::total_cmp);
        Ok((i[2], q[2]))
    }

    async fn scan(&mut self, start: u64, stop: u64, passes: u32) -> Result<String> {
        let step = step(start, stop);
        let count = ((stop - start) / step + 1) as usize;
        // Each step is the power within half a step on both sides.
        let low = if step == FINE { start } else { start - step / 2 };
        let end = start + (count as u64 - 1) * step + step / 2;
        let mut peak = vec![0.0f64; count];
        let mut sum = vec![0.0f64; count];
        let zero = self.zero(start.min(*FREQUENCIES.end() - HOP)).await?;
        let mut hops = Vec::new();
        let mut from = low;
        while from < end {
            hops.push(from);
            from += HOP;
        }
        // A step may lie on the edge of two hops, so passes are kept apart until the end.
        let mut held = vec![vec![0.0f64; count]; passes as usize];
        for from in hops {
            let centre = (from + HOP / 2).min(*FREQUENCIES.end());
            self.tune(centre).await?;
            self.fresh().await?;
            for pass in &mut held {
                let bytes = self.block().await?;
                let power = self.analyzer.power(&bytes, zero);
                for n in 0..HOP / FINE {
                    let hz = from + n * FINE;
                    let k = ((hz + step / 2 - start) / step) as usize;
                    let at = (hz as i64 - centre as i64) / FINE as i64 + (POINTS / 2) as i64;
                    if let (Some(total), Some(p)) = (pass.get_mut(k), power.get(at as usize)) {
                        *total += p;
                    }
                }
            }
        }
        for pass in &held {
            for ((peak, sum), p) in peak.iter_mut().zip(&mut sum).zip(pass) {
                *peak = peak.max(*p);
                *sum += p;
            }
        }
        Ok((0..count)
            .map(|k| {
                format!(
                    "{} {:.2} {:.2}\n",
                    start + k as u64 * step,
                    db(peak[k]),
                    db(sum[k] / f64::from(passes))
                )
            })
            .collect())
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(Some(match command {
            Command::Model => "RTL2832U R820T".into(),
            Command::Status => json!({
                "frequency_hz": self.frequency,
                "sample_rate_hz": self.rate,
                "gain_db": self.gain.map_or(json!("auto"), |g| json!(g)),
                "ppm": self.ppm,
                "locked": self.locked,
            })
            .to_string(),
            Command::Frequency(None) => self.frequency.to_string(),
            Command::Rate(None) => self.rate.to_string(),
            Command::Gain(None) => self.gain.map_or("AUTO".into(), |g| g.to_string()),
            Command::Ppm(None) => self.ppm.to_string(),
            Command::Level => {
                self.fresh().await?;
                let samples = iq(&self.block().await?);
                let power = samples.iter().map(|(i, q)| i * i + q * q).sum::<f64>() / samples.len() as f64;
                db(power).to_string()
            }
            Command::Samples(count) => {
                self.fresh().await?;
                let mut bytes = self.block().await?;
                bytes.truncate(2 * count);
                let clipped = bytes.iter().filter(|b| matches!(b, 0 | 255)).count();
                json!({
                    "frequency_hz": self.frequency,
                    "sample_rate_hz": self.rate,
                    "samples": count,
                    "format": "unsigned 8 bit, I then Q, 127.5 is zero",
                    "clipped": clipped,
                    "hex": bytes.iter().map(|b| format!("{b:02X}")).collect::<String>(),
                })
                .to_string()
            }
            Command::Spectrum { start, stop, passes } => self.spectrum(start, stop, passes).await?,
            Command::Frequency(Some(hz)) => {
                self.tune(hz).await?;
                return Ok(None);
            }
            Command::Rate(Some(rate)) => {
                self.set_rate(rate).await?;
                return Ok(None);
            }
            Command::Gain(Some(gain)) => {
                self.set_gain(gain).await?;
                return Ok(None);
            }
            Command::Ppm(Some(ppm)) => {
                self.ppm = ppm;
                self.set_rate(self.rate).await?;
                self.tune(self.frequency).await?;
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
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await {
            Ok(Some(answer)) => self.responses.push_back(answer),
            Ok(None) => {}
            // A stick that refuses is reported like an instrument's error; a
            // dead bus is the caller's to handle.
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
        Err(Error::Unsupported("no RTL-SDR block access".into()))
    }

    /// Switch the demodulator and the converters off, so the stick stays cool.
    async fn shut_down(&mut self) -> Result<()> {
        self.register(USB, 0x2148, &[0x10, 0x02]).await?;
        self.register(SYSTEM, 0x3000, &[0x20]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("FREQ 100000000"),
            Ok(Command::Frequency(Some(100_000_000)))
        );
        assert_eq!(Command::parse("GAIN AUTO"), Ok(Command::Gain(Some(None))));
        assert_eq!(
            Command::parse("SPECAN? 88000000 108000000 4"),
            Ok(Command::Spectrum {
                start: 88_000_000,
                stop: 108_000_000,
                passes: 4
            })
        );
        for bad in [
            "FREQ 1000000",
            "FREQ 2000000000",
            "FREQ NaN",
            "RATE 500000",
            "RATE 3200000",
            "GAIN 60",
            "PPM 1.5",
            "IQ? 0",
            "IQ? 5000",
            "SPECAN? 100000000 90000000 1",
            "SPECAN? 90000000 100000000 0",
            "*IDN?",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn the_synthesizer_reaches_every_frequency_closely() {
        for mhz in (24..=1766).step_by(7) {
            let hz = mhz * 1_000_000 + INTERMEDIATE;
            let s = synthesizer(hz, CRYSTAL).unwrap_or_else(|| panic!("{hz}"));
            let turns = f64::from(s.whole) + f64::from(s.fraction) / 65536.0;
            let got = 2.0 * CRYSTAL * turns / f64::from(2u32 << s.divider);
            assert!((got - hz as f64).abs() < 250.0, "{hz}: {got}");
        }
        assert_eq!(synthesizer(20_000_000, CRYSTAL), None);
    }

    #[test]
    fn gains_reach_what_was_asked_for() {
        assert_eq!(gain_steps(0.0), (0, 0, 0.0));
        let mut last = 0.0;
        for db in 0..=50 {
            let (lna, mixer, reached) = gain_steps(f64::from(db));
            assert!(lna <= 15 && mixer <= 14 && reached >= last);
            assert!(reached >= f64::from(db) || (lna, mixer) == (15, 14), "{db}");
            last = reached;
        }
    }

    #[test]
    fn a_tone_shows_at_its_frequency_with_its_power() {
        // A quarter of full scale is -12 dB; 32 steps above the middle.
        let bytes: Vec<u8> = (0..TRANSFER / 2)
            .flat_map(|n| {
                let phase = 2.0 * PI * 32.0 * n as f64 / POINTS as f64;
                [phase.cos(), phase.sin()].map(|x| (127.5 + 127.5 * 0.25 * x).round() as u8)
            })
            .collect();
        let power = Analyzer::new().power(&bytes, (0.0, 0.0));
        let around: f64 = power[POINTS / 2 + 30..=POINTS / 2 + 34].iter().sum();
        assert!((db(around) + 12.04).abs() < 0.1, "{}", db(around));
        assert!(db(power[POINTS / 2 - 32]) < -50.0);
    }
}
