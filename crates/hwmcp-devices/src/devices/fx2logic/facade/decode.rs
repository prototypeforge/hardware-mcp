//! What eight lines sampled together did: edges, I2C, SPI and serial data.
//! Each byte is one sample, bit n being channel n.

use serde_json::{json, Value};

/// A capture: samples, how fast they were taken, and which one is time zero.
#[derive(Debug, Default)]
pub struct Capture {
    pub samples: Vec<u8>,
    pub rate: u32,
    pub zero: usize,
}

impl Capture {
    pub fn time(&self, sample: usize) -> f64 {
        (sample as f64 - self.zero as f64) / f64::from(self.rate)
    }

    /// The samples at which one of the channels in `mask` differs from the sample before.
    fn changes(&self, mask: u8) -> impl Iterator<Item = usize> + '_ {
        self.samples
            .windows(2)
            .enumerate()
            .filter(move |(_, w)| (w[0] ^ w[1]) & mask != 0)
            .map(|(i, _)| i + 1)
    }

    fn high(&self, sample: usize, channel: u8) -> bool {
        self.samples[sample] >> channel & 1 == 1
    }

    /// When a channel changed, and the level from then on.
    pub fn edges(&self, channel: u8) -> impl Iterator<Item = (usize, bool)> + '_ {
        self.changes(1 << channel)
            .map(move |i| (i, self.high(i, channel)))
    }
}

/// What a channel did over a capture. Times are in samples.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stats {
    pub starts_high: bool,
    pub rising: u64,
    pub falling: u64,
    /// Whole periods, from rising edge to rising edge, their length, and how much of it was high.
    pub periods: u64,
    pub period_time: usize,
    pub high_time: usize,
    pub shortest_high: Option<usize>,
    pub shortest_low: Option<usize>,
}

pub fn stats(capture: &Capture, channel: u8) -> Stats {
    let mut s = Stats {
        starts_high: capture.samples.first().is_some_and(|b| b >> channel & 1 == 1),
        ..Stats::default()
    };
    let (mut last_edge, mut last_rise) = (None, None);
    for (i, high) in capture.edges(channel) {
        // Only pulses with both edges recorded have a known width.
        if let Some(last) = last_edge {
            let slot = if high {
                &mut s.shortest_low
            } else {
                &mut s.shortest_high
            };
            *slot = Some(slot.map_or(i - last, |w| w.min(i - last)));
        }
        if high {
            s.rising += 1;
            if let (Some(rise), Some(fall)) = (last_rise, last_edge) {
                s.periods += 1;
                s.period_time += i - rise;
                s.high_time += fall - rise;
            }
            last_rise = Some(i);
        } else {
            s.falling += 1;
        }
        last_edge = Some(i);
    }
    s
}

impl Stats {
    pub fn frequency(&self, rate: u32) -> Option<f64> {
        (self.periods > 0).then(|| self.periods as f64 * f64::from(rate) / self.period_time as f64)
    }

    /// In percent.
    pub fn duty(&self) -> Option<f64> {
        (self.periods > 0).then_some(100.0 * self.high_time as f64 / self.period_time as f64)
    }
}

/// Counts all rows, keeps one page of them.
pub struct Page {
    from: u64,
    count: usize,
    pub total: u64,
    pub rows: Vec<Value>,
}

impl Page {
    pub fn new(from: u64, count: usize) -> Self {
        Self {
            from,
            count,
            total: 0,
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, row: impl FnOnce() -> Value) {
        if self.total >= self.from && self.rows.len() < self.count {
            self.rows.push(row());
        }
        self.total += 1;
    }
}

fn hex(value: u64) -> String {
    format!("0x{value:02X}")
}

pub const I2C_COLUMNS: [&str; 5] = ["time_s", "type", "value", "read", "ack"];

pub fn i2c(c: &Capture, sda: u8, scl: u8, page: &mut Page) {
    // Bits of the byte in progress and when it began; none outside a transfer.
    let mut byte: Option<(u32, u16, usize)> = None;
    let mut address_next = false;
    for i in c.changes(1 << sda | 1 << scl) {
        let clock = (c.high(i - 1, scl), c.high(i, scl));
        let data = c.high(i, sda);
        match clock {
            // The clock stays high and the data line moves: start or stop.
            (true, true) => {
                if let Some((bits, _, began)) = byte {
                    // The clock pulse of the start or stop itself has been taken for one bit.
                    if bits > 1 {
                        page.push(|| {
                            json!([
                                c.time(began),
                                "incomplete",
                                format!("{} bits", bits - 1),
                                null,
                                null
                            ])
                        });
                    }
                }
                let kind = match (data, byte.is_some()) {
                    (true, _) => "stop",
                    (false, true) => "repeated start",
                    (false, false) => "start",
                };
                page.push(|| json!([c.time(i), kind, null, null, null]));
                byte = (!data).then_some((0, 0, i));
                address_next = !data;
            }
            (false, true) => {
                let Some((bits, value, began)) = byte else {
                    continue;
                };
                if bits < 8 {
                    let began = if bits == 0 { i } else { began };
                    byte = Some((bits + 1, value << 1 | u16::from(data), began));
                } else {
                    let ack = !data;
                    page.push(|| {
                        if address_next {
                            let read = value & 1 == 1;
                            json!([c.time(began), "address", hex(u64::from(value >> 1)), read, ack])
                        } else {
                            json!([c.time(began), "data", hex(u64::from(value)), null, ack])
                        }
                    });
                    address_next = false;
                    byte = Some((0, 0, i));
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spi {
    pub clock: u8,
    pub mosi: Option<u8>,
    pub miso: Option<u8>,
    pub enable: Option<u8>,
    pub mode: u8,
    pub bits: u32,
}

pub const SPI_COLUMNS: [&str; 4] = ["time_s", "type", "mosi", "miso"];

pub fn spi(c: &Capture, s: &Spi, page: &mut Page) {
    // Modes 0 and 3 take data on the rising edge.
    let rising = matches!(s.mode, 0 | 3);
    let selected = |i: usize| s.enable.is_none_or(|e| !c.high(i, e));
    let (mut out, mut inn, mut bits, mut began) = (0u64, 0u64, 0, 0);
    let mask = 1 << s.clock | s.enable.map_or(0, |e| 1 << e);
    for i in c.changes(mask) {
        if selected(i) != selected(i - 1) {
            if bits > 0 {
                page.push(|| {
                    json!([
                        c.time(began),
                        "incomplete",
                        format!("{bits} bits"),
                        format!("{bits} bits")
                    ])
                });
            }
            (out, inn, bits) = (0, 0, 0);
            let kind = if selected(i) { "enable" } else { "disable" };
            page.push(|| json!([c.time(i), kind, null, null]));
            continue;
        }
        let edge = c.high(i, s.clock) != c.high(i - 1, s.clock) && c.high(i, s.clock) == rising;
        if !edge || !selected(i) {
            continue;
        }
        if bits == 0 {
            began = i;
        }
        // Data that moves with the clock's sampling edge is the old one still.
        let bit = |channel: Option<u8>| channel.map_or(0, |ch| u64::from(c.high(i - 1, ch)));
        out = out << 1 | bit(s.mosi);
        inn = inn << 1 | bit(s.miso);
        bits += 1;
        if bits == s.bits {
            page.push(|| {
                json!([
                    c.time(began),
                    "data",
                    s.mosi.map(|_| hex(out)),
                    s.miso.map(|_| hex(inn))
                ])
            });
            (out, inn, bits) = (0, 0, 0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Parity {
    None,
    Even,
    Odd,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Serial {
    pub channel: u8,
    pub baud: u32,
    pub bits: u32,
    pub parity: Parity,
    pub inverted: bool,
}

pub const SERIAL_COLUMNS: [&str; 3] = ["time_s", "value", "error"];

pub fn serial(c: &Capture, s: &Serial, page: &mut Page) {
    let bit = f64::from(c.rate) / f64::from(s.baud);
    let mark = |i: usize| c.high(i, s.channel) != s.inverted;
    let parity_bits = u32::from(s.parity != Parity::None);
    let mut free_from = 0;
    for (start, high) in c.edges(s.channel) {
        if start < free_from || high != s.inverted {
            continue;
        }
        // The middle of bit n, the start bit being 0.
        let middle = |n: u32| (start as f64 + (f64::from(n) + 0.5) * bit) as usize;
        let stop = middle(1 + s.bits + parity_bits);
        if stop >= c.samples.len() {
            break;
        }
        if mark(middle(0)) {
            // Too short to be a start bit.
            continue;
        }
        let value = (0..s.bits).fold(0u64, |v, n| v | u64::from(mark(middle(1 + n))) << n);
        let ones = value.count_ones() + u32::from(parity_bits == 1 && mark(middle(1 + s.bits)));
        let error = if !mark(stop) {
            Some("framing")
        } else if s.parity == Parity::Even && ones % 2 == 1 || s.parity == Parity::Odd && ones % 2 == 0 {
            Some("parity")
        } else {
            None
        };
        page.push(|| json!([c.time(start), hex(value), error]));
        free_from = stop;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples from what the channels are at, each kept for some samples.
    fn capture(parts: &[(u8, usize)]) -> Capture {
        Capture {
            samples: parts
                .iter()
                .flat_map(|(v, n)| std::iter::repeat_n(*v, *n))
                .collect(),
            rate: 1000,
            zero: 0,
        }
    }

    #[test]
    fn stats_use_whole_periods_only() {
        let c = capture(&[(0, 5), (1, 2), (0, 8), (1, 2), (0, 8), (1, 1)]);
        let s = stats(&c, 0);
        assert_eq!((s.rising, s.falling, s.starts_high), (3, 2, false));
        assert_eq!((s.frequency(c.rate), s.duty()), (Some(100.0), Some(20.0)));
        assert_eq!((s.shortest_high, s.shortest_low), (Some(2), Some(8)));
        let still = stats(&capture(&[(1, 9)]), 0);
        assert_eq!((still.starts_high, still.frequency(1000)), (true, None));
        assert_eq!(stats(&Capture::default(), 0), Stats::default());
    }

    #[test]
    fn serial_reports_framing_and_parity() {
        // 100 baud at 1000 samples/s: 0x41, least significant bit first, with one stop bit.
        let frame = |bits: &[u8]| {
            let mut parts = vec![(1, 15)];
            parts.extend(bits.iter().map(|b| (*b, 10)));
            parts.push((1, 30));
            capture(&parts)
        };
        let run = |c: &Capture, bits, parity| {
            let mut page = Page::new(0, 9);
            let line = Serial {
                channel: 0,
                baud: 100,
                bits,
                parity,
                inverted: false,
            };
            serial(c, &line, &mut page);
            page.rows
        };
        let good = frame(&[0, 1, 0, 0, 0, 0, 0, 1, 0, 1]);
        assert_eq!(run(&good, 8, Parity::None), [json!([0.015, "0x41", null])]);
        // Seven data bits and a parity bit of 0: even.
        assert_eq!(run(&good, 7, Parity::Even), [json!([0.015, "0x41", null])]);
        assert_eq!(run(&good, 7, Parity::Odd), [json!([0.015, "0x41", "parity"])]);
        let broken = frame(&[0, 1, 0, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!(run(&broken, 8, Parity::None), [json!([0.015, "0x41", "framing"])]);
    }

    #[test]
    fn i2c_reports_a_byte_cut_short() {
        // SDA is channel 0, SCL channel 1: start, two bits, stop.
        let c = capture(&[
            (3, 3),
            (2, 2),
            (0, 2),
            (1, 1),
            (3, 2),
            (1, 2),
            (0, 1),
            (2, 2),
            (0, 2),
            (2, 2),
            (3, 3),
        ]);
        let mut page = Page::new(0, 9);
        i2c(&c, 0, 1, &mut page);
        let kinds: Vec<_> = page.rows.iter().map(|r| (r[1].clone(), r[2].clone())).collect();
        assert_eq!(
            kinds,
            [
                (json!("start"), Value::Null),
                (json!("incomplete"), json!("2 bits")),
                (json!("stop"), Value::Null),
            ]
        );
    }

    #[test]
    fn a_page_counts_all_rows() {
        let mut page = Page::new(1, 2);
        (0..5).for_each(|n| page.push(|| json!(n)));
        assert_eq!((page.total, page.rows), (5, vec![json!(1), json!(2)]));
    }
}
