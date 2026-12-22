//! A simulated FX2LP with eight wires. It runs the program it is given on a small
//! 8051, and works out from the registers that program writes, not from what the
//! host meant, whether and how fast it samples. On the wires, every 10 ms:
//!
//! | Channel | Signal |
//! |---|---|
//! | 0 | 1 kHz, 25 % high |
//! | 1 | serial data, 115200 baud 8N1: `Hi` |
//! | 2, 3 | I2C data and clock, 100 kHz: 0x10 and 0x42 written to address 0x50, the last not acknowledged |
//! | 4, 5, 6, 7 | SPI mode 0 at 1 MHz, clock, MOSI, MISO, enable: 0x9F 0x00 out, 0x00 0xEF in |
use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::fx2logic::{CPUCS, LOAD};
use hwmcp_transport::VendorUsb;

const RAM: usize = 0x4000;
/// The signals repeat after this many nanoseconds.
const FRAME: u64 = 10_000_000;

struct Chip {
    ram: Vec<u8>,
    held: bool,
    registers: HashMap<u16, u8>,
    /// Nanoseconds between samples, and samples taken so far, while it samples.
    sampling: Option<(f64, u64)>,
    /// Size of a transfer, while the host reads.
    reading: Option<usize>,
    /// Bytes after which the host falls behind.
    limit: u64,
    /// When the wires change within a frame, and what they are from then on.
    wires: Vec<(u64, u8)>,
}

pub fn connect() -> Box<dyn VendorUsb> {
    falling_behind(u64::MAX)
}

/// One whose host reads too slowly after this many samples.
pub fn falling_behind(limit: u64) -> Box<dyn VendorUsb> {
    Box::new(Chip {
        ram: vec![0; RAM],
        held: false,
        registers: HashMap::new(),
        sampling: None,
        reading: None,
        limit,
        wires: signals(),
    })
}

/// Collects changes of single wires.
struct Wires(Vec<(u64, u8, bool)>);

impl Wires {
    fn set(&mut self, at: u64, channel: u8, high: bool) {
        self.0.push((at, channel, high));
    }
}

fn signals() -> Vec<(u64, u8)> {
    let mut w = Wires(Vec::new());
    for n in 0..10 {
        w.set(n * 1_000_000, 0, true);
        w.set(n * 1_000_000 + 250_000, 0, false);
    }
    let mut bits = Vec::new();
    for byte in *b"Hi" {
        bits.push(false);
        bits.extend((0..8).map(|n| byte >> n & 1 == 1));
        bits.push(true);
    }
    for (n, bit) in (0u64..).zip(bits) {
        w.set(2_000_000 + n * 1_000_000_000 / 115_200, 1, bit);
    }
    // I2C: data moves in the middle of the low half of the clock.
    let (sda, scl) = (2, 3);
    let mut t = 3_000_000;
    w.set(t, sda, false);
    for (byte, ack) in [(0xA0u8, true), (0x10, true), (0x42, false)] {
        for n in 0..9 {
            w.set(t + 5_000, scl, false);
            w.set(t + 7_500, sda, if n < 8 { byte << n & 0x80 != 0 } else { !ack });
            w.set(t + 10_000, scl, true);
            t += 10_000;
        }
    }
    w.set(t + 5_000, scl, false);
    w.set(t + 7_500, sda, false);
    w.set(t + 10_000, scl, true);
    w.set(t + 15_000, sda, true);
    // SPI
    let t = 5_000_000;
    w.set(t, 7, false);
    let (out, inn) = (0x9F00u16, 0x00EFu16);
    for n in 0u32..16 {
        let at = t + 1_000 + u64::from(n) * 1_000;
        w.set(at, 5, out << n & 0x8000 != 0);
        w.set(at, 6, inn << n & 0x8000 != 0);
        w.set(at + 500, 4, true);
        w.set(at + 1_000, 4, false);
    }
    w.set(t + 18_000, 5, false);
    w.set(t + 18_000, 6, false);
    w.set(t + 18_000, 7, true);

    w.0.sort_by_key(|(at, ..)| *at);
    // At rest: the serial line, I2C and enable high.
    let mut state = 0b1000_1110;
    let mut wires = vec![(0, state)];
    for (at, channel, high) in w.0 {
        state = state & !(1 << channel) | u8::from(high) << channel;
        match wires.last_mut() {
            Some(last) if last.0 == at => last.1 = state,
            _ => wires.push((at, state)),
        }
    }
    wires
}

impl Chip {
    /// Run the program in RAM until it stays in one place.
    fn execute(&mut self) {
        let mut pc = 0usize;
        let mut a = 0u8;
        let (mut pointer, mut other, mut selected) = ([0u8; 2], [0u8; 2], false);
        for _ in 0..100_000 {
            let [op, x, y] = [self.ram[pc], self.ram[pc + 1], self.ram[pc + 2]];
            let jump = |length: usize, by: u8| (pc + length).wrapping_add_signed(isize::from(by as i8));
            let active = if selected { &mut other } else { &mut pointer };
            match op {
                0x00 => pc += 1,
                0x90 => {
                    *active = [x, y];
                    pc += 3;
                }
                0xA3 => {
                    *active = (u16::from_be_bytes(*active) + 1).to_be_bytes();
                    pc += 1;
                }
                0xE0 => {
                    a = self.ram[usize::from(u16::from_be_bytes(*active))];
                    pc += 1;
                }
                0xF0 => {
                    self.registers.insert(u16::from_be_bytes(*active), a);
                    pc += 1;
                }
                0x60 => pc = if a == 0 { jump(2, x) } else { pc + 2 },
                0x80 => {
                    let to = jump(2, x);
                    if to == pc {
                        return;
                    }
                    pc = to;
                }
                0x75 => {
                    assert_eq!(x, 0x86, "only DPS is set to a constant");
                    selected = y & 1 == 1;
                    pc += 3;
                }
                0xF5 => {
                    match x {
                        0x84 => other[1] = a,
                        0x85 => other[0] = a,
                        0xBB => self.trigger(a),
                        _ => panic!("the simulated chip has no register {x:02X}"),
                    }
                    pc += 2;
                }
                _ => panic!("the simulated chip does not know instruction {op:02X} at {pc:04X}"),
            }
        }
        panic!("the program does not end");
    }

    fn register(&self, address: u16) -> u8 {
        self.registers.get(&address).copied().unwrap_or_default()
    }

    /// Start the waveform engine: follow the states once around, as long as nothing is full.
    fn trigger(&mut self, how: u8) {
        assert_eq!(how, 0x06, "a read into endpoint 6");
        let clock = match self.register(0xE601) & 0xC3 {
            0xC2 => 48e6,
            0x82 => 30e6,
            other => panic!("IFCONFIG {other:02X} does not run the GPIF from an internal clock"),
        };
        // Endpoint 6: bulk IN, eight bits wide, passed on by itself in full packets; "full" is looked at.
        assert_eq!(self.register(0xE614) & 0xF8, 0xE0);
        assert_eq!(self.register(0xE61A) & 0x09, 0x08);
        assert_eq!([self.register(0xE624), self.register(0xE625)], [2, 0]);
        assert_eq!(self.register(0xE6E2), 2);
        let (mut state, mut cycles, mut samples) = (0u16, 0u32, 0);
        loop {
            let of = |field: u16| self.register(0xE400 + field + state);
            let (length, opcode, output, logic) = (of(0x00), of(0x08), of(0x10), of(0x18));
            assert_eq!(output, 0, "no pin is driven");
            samples += u32::from(opcode >> 1 & 1);
            if opcode & 1 == 1 {
                cycles += 1;
                assert_eq!(logic, 0x36, "it decides on the full flag");
                let full = u16::from(length >> 3 & 7);
                assert_eq!(
                    self.register(0xE400 + full),
                    (full << 3 | full) as u8,
                    "a dead end"
                );
                state = u16::from(length & 7);
            } else {
                cycles += if length == 0 { 256 } else { u32::from(length) };
                state += 1;
            }
            assert!(state < 7, "it runs into the idle state");
            if state == 0 {
                break;
            }
        }
        assert_eq!(samples, 1);
        self.sampling = Some((f64::from(cycles) * 1e9 / clock, 0));
    }
}

#[async_trait]
impl VendorUsb for Chip {
    async fn control_in(
        &mut self,
        request: u8,
        value: u16,
        _index: u16,
        length: u16,
        _timeout: Duration,
    ) -> Result<Vec<u8>> {
        if request != LOAD || !self.held {
            return Err(Error::Protocol("the device refused the request".into()));
        }
        let at = usize::from(value);
        Ok(self.ram[at..at + usize::from(length)].to_vec())
    }

    async fn control_out(&mut self, _: u8, _: u16, _: u16, _: Duration) -> Result<()> {
        Err(Error::Protocol("the device refused the request".into()))
    }

    async fn control_write(
        &mut self,
        request: u8,
        value: u16,
        _index: u16,
        data: &[u8],
        _timeout: Duration,
    ) -> Result<()> {
        match (request, value, data) {
            (LOAD, CPUCS, [hold]) => {
                let was_held = std::mem::replace(&mut self.held, hold & 1 == 1);
                if was_held && !self.held {
                    self.sampling = None;
                    self.execute();
                }
            }
            // Its RAM can only be reached while the processor is held.
            (LOAD, at, data) if self.held && at.is_multiple_of(2) => {
                let at = usize::from(at);
                self.ram[at..at + data.len()].copy_from_slice(data);
            }
            _ => return Err(Error::Protocol("the device refused the request".into())),
        }
        Ok(())
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn stream_start(&mut self, _transfers: usize, size: usize) -> Result<()> {
        assert!(self.sampling.is_none(), "reading starts before sampling");
        self.reading = Some(size);
        Ok(())
    }

    async fn stream_next(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let (Some(size), Some((step, taken))) = (self.reading, &mut self.sampling) else {
            return Err(Error::Timeout(timeout.as_millis() as u64));
        };
        if *taken + size as u64 > self.limit {
            return Err(Error::Timeout(timeout.as_millis() as u64));
        }
        let mut place = 0;
        let mut data = Vec::with_capacity(size);
        for n in *taken..*taken + size as u64 {
            let at = (n as f64 * *step) as u64 % FRAME;
            if at < self.wires[place].0 {
                place = 0;
            }
            while self.wires.get(place + 1).is_some_and(|next| next.0 <= at) {
                place += 1;
            }
            data.push(self.wires[place].1);
        }
        *taken += size as u64;
        Ok(data)
    }

    async fn stream_stop(&mut self) -> Result<()> {
        self.reading = None;
        Ok(())
    }

    fn packet_size(&self) -> usize {
        512
    }

    fn release(&self) -> u16 {
        0x0001
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmcp_protocol::fx2logic::Facade;
    use hwmcp_transport::Transport;

    async fn ask(facade: &mut Facade, message: &str) -> String {
        facade.write_message(message.as_bytes()).await.unwrap();
        let reply = match facade.read_message(Duration::ZERO).await {
            Ok(reply) => reply,
            Err(_) => {
                facade.write_message(b"SYST:ERR?").await.unwrap();
                facade.read_message(Duration::ZERO).await.unwrap()
            }
        };
        String::from_utf8(reply).unwrap()
    }

    #[tokio::test]
    async fn a_capture_the_computer_cannot_follow_is_refused_and_the_next_one_works() {
        let mut facade = Facade::connect(falling_behind(100_000)).await.unwrap();
        let refusal = ask(&mut facade, "CAP:TIME? 0.5").await;
        assert!(refusal.contains("did not keep up"), "{refusal}");
        let capture = ask(&mut facade, "CAP:TIME? 0.05").await;
        assert!(capture.contains("\"samples\":50000"), "{capture}");
    }

    #[tokio::test]
    async fn an_analyzer_that_sends_nothing_is_reported() {
        let mut facade = Facade::connect(falling_behind(0)).await.unwrap();
        assert!(ask(&mut facade, "LEV?").await.contains("sends no samples"));
    }

    #[tokio::test]
    async fn every_rate_measures_the_same_frequency() {
        let mut facade = Facade::connect(connect()).await.unwrap();
        for rate in hwmcp_protocol::fx2logic::RATES {
            facade
                .write_message(format!("RATE {rate}").as_bytes())
                .await
                .unwrap();
            ask(&mut facade, "CAP:TIME? 0.01").await;
            let stats: serde_json::Value =
                serde_json::from_str(&ask(&mut facade, "EDGE:STAT? 0").await).unwrap();
            let frequency = stats["frequency_hz"].as_f64().unwrap();
            assert!((frequency - 1000.0).abs() < 1.0, "{rate}: {frequency}");
        }
    }
}
