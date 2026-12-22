//! A simulated RTL2832U stick with an R820T tuner. It keeps the registers that
//! are written and works out from them, not from what the host meant, where it
//! is tuned and how fast it samples. On the air are the carriers in
//! [`CARRIERS`], and noise. Like the real one it reads the tuner's registers
//! with their bits reversed, and sends samples only once its endpoint is let go.
use std::collections::HashMap;
use std::f64::consts::PI;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::rtlsdr::{CRYSTAL, TRANSFER, TUNER};
use hwmcp_transport::VendorUsb;

/// Frequency in hertz and amplitude, 1 being full scale, at any gain.
pub const CARRIERS: [(f64, f64); 2] = [(100_000_000.0, 0.25), (433_920_000.0, 0.1)];

struct Stick {
    demod: HashMap<(u16, u16), Vec<u8>>,
    tuner: [u8; 32],
    repeater: bool,
    running: bool,
    noise: Vec<u8>,
    phase: f64,
}

pub fn connect() -> Box<dyn VendorUsb> {
    // A fixed noise of one step up or down.
    let mut state = 0x2545_F491u32;
    let noise = (0..TRANSFER)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            127 + (state >> 30 & 1) as u8
        })
        .collect();
    Box::new(Stick {
        demod: HashMap::new(),
        tuner: [0; 32],
        repeater: false,
        running: false,
        noise,
        phase: 0.0,
    })
}

impl Stick {
    /// A number spread over demodulator registers of page 1, highest byte first.
    fn number(&self, addresses: &[u16]) -> u32 {
        addresses
            .iter()
            .flat_map(|a| self.demod.get(&(1, *a)).cloned().unwrap_or_default())
            .fold(0, |n, b| n << 8 | u32::from(b))
    }

    fn rate(&self) -> f64 {
        CRYSTAL * 4_194_304.0 / f64::from(self.number(&[0x9F, 0xA1]).max(1))
    }

    /// The tuner's own oscillator, and what it divides down to.
    fn oscillator(&self) -> (f64, f64) {
        let r = &self.tuner;
        let whole = 13 + 4 * u32::from(r[0x14] & 0x3F) + u32::from(r[0x14] >> 6);
        let fraction = if r[0x12] & 0x08 == 0 {
            f64::from(u16::from_be_bytes([r[0x16], r[0x15]])) / 65536.0
        } else {
            0.0
        };
        let own = 2.0 * CRYSTAL * (f64::from(whole) + fraction);
        (own, own / f64::from(2u32 << (r[0x10] >> 5)))
    }

    /// The frequency that comes out as zero.
    fn centre(&self) -> f64 {
        // 22 bits, negative.
        let shift = self.number(&[0x19, 0x1A, 0x1B]) as i32 - (1 << 22);
        let intermediate = -f64::from(shift) * CRYSTAL / 4_194_304.0;
        self.oscillator().1 - intermediate
    }
}

#[async_trait]
impl VendorUsb for Stick {
    async fn control_in(
        &mut self,
        _: u8,
        value: u16,
        index: u16,
        length: u16,
        _: Duration,
    ) -> Result<Vec<u8>> {
        if index >> 8 != 6 {
            return Ok(vec![0; length.into()]);
        }
        if value != TUNER || !self.repeater {
            return Err(Error::Protocol("the device refused the request".into()));
        }
        let mut registers = self.tuner;
        registers[0] = 0x96u8.reverse_bits();
        let locked = (1.76e9..3.54e9).contains(&self.oscillator().0);
        registers[2] = if locked { 0x40 } else { 0 };
        registers[4] = 0x25;
        Ok(registers[..usize::from(length)]
            .iter()
            .map(|b| b.reverse_bits())
            .collect())
    }

    async fn control_out(&mut self, _: u8, _: u16, _: u16, _: Duration) -> Result<()> {
        Err(Error::Protocol("the device refused the request".into()))
    }

    async fn control_write(&mut self, _: u8, value: u16, index: u16, data: &[u8], _: Duration) -> Result<()> {
        let refused = || Error::Protocol("the device refused the request".into());
        match index >> 8 {
            0 => {
                let (page, address) = (index & 0x0F, value >> 8);
                if (page, address) == (1, 0x01) {
                    self.repeater = data[0] & 0x08 != 0;
                }
                self.demod.insert((page, address), data.to_vec());
            }
            1 if value == 0x2148 => self.running = data == [0, 0],
            1 | 2 => {}
            6 if value == TUNER && self.repeater && data.len() <= 8 => {
                let first = usize::from(data[0]);
                self.tuner
                    .get_mut(first..first + data.len() - 1)
                    .ok_or_else(refused)?
                    .copy_from_slice(&data[1..]);
            }
            _ => return Err(refused()),
        }
        Ok(())
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        if !self.running {
            return Err(Error::Timeout(timeout.as_millis() as u64));
        }
        let mut bytes = self.noise.clone();
        let (rate, centre) = (self.rate(), self.centre());
        for (hz, amplitude) in CARRIERS {
            let turn = (hz - centre) / rate;
            if turn.abs() >= 0.5 {
                continue;
            }
            for pair in bytes.as_chunks_mut::<2>().0 {
                let (s, c) = (2.0 * PI * self.phase).sin_cos();
                pair[0] = (f64::from(pair[0]) + 127.5 * amplitude * c).round() as u8;
                pair[1] = (f64::from(pair[1]) + 127.5 * amplitude * s).round() as u8;
                self.phase = (self.phase + turn).fract();
            }
        }
        Ok(bytes)
    }

    fn release(&self) -> u16 {
        0x0100
    }
}

#[cfg(test)]
mod tests {
    use hwmcp_protocol::rtlsdr::Facade;
    use hwmcp_transport::Transport;

    use super::*;

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes()).await.unwrap();
        String::from_utf8(f.read_message(Duration::ZERO).await.unwrap()).unwrap()
    }

    /// Frequency and average level of the strongest step.
    fn strongest(text: &str) -> (f64, f64) {
        text.lines()
            .map(|l| {
                let f: Vec<f64> = l.split(' ').map(|w| w.parse().unwrap()).collect();
                (f[0], f[2])
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
    }

    #[tokio::test]
    async fn carriers_show_where_they_are_in_every_width_of_scan() {
        let mut f = Facade::connect(connect()).await.unwrap();
        for (range, step, wanted) in [
            ("99000000 103000000", 1e4, 100e6),
            ("88000000 188000000", 1e5, 100e6),
            ("300000000 600000000", 1e6, 434e6),
            ("433000000 434500000", 1e4, 433.92e6),
        ] {
            let text = ask(&mut f, &format!("SPECAN? {range} 2")).await;
            let (hz, level) = strongest(&text);
            assert!((hz - wanted).abs() < 1.0, "{range}: {hz}");
            let expected = if wanted == 100e6 { -12.04 } else { -20.0 };
            // At 10 kHz the carrier is spread over neighbouring steps.
            let allowed = if step == 1e4 { 2.5 } else { 0.5 };
            assert!((level - expected).abs() < allowed, "{range}: {level}");
        }
        // The scan leaves the settings as they were.
        assert_eq!(ask(&mut f, "FREQ?").await, "100000000");
        assert_eq!(ask(&mut f, "RATE?").await, "2048000");
    }

    #[tokio::test]
    async fn level_samples_and_settings() {
        let mut f = Facade::connect(connect()).await.unwrap();
        let on: f64 = ask(&mut f, "LEVEL?").await.parse().unwrap();
        assert!((on + 12.0).abs() < 0.3, "{on}");
        f.write_message(b"FREQ 200000000").await.unwrap();
        let off: f64 = ask(&mut f, "LEVEL?").await.parse().unwrap();
        assert!(off < -40.0, "{off}");
        f.write_message(b"GAIN 40").await.unwrap();
        assert!(ask(&mut f, "GAIN?").await.parse::<f64>().unwrap() >= 40.0);
        f.write_message(b"PPM 50").await.unwrap();
        f.write_message(b"RATE 250000").await.unwrap();
        let answer = ask(&mut f, "IQ? 4").await;
        assert!(answer.contains("\"samples\":4") && answer.contains("\"sample_rate_hz\":250000"));
        assert!(ask(&mut f, "STATUS?").await.contains("\"locked\":true"));
        f.shut_down().await.unwrap();
    }
}
