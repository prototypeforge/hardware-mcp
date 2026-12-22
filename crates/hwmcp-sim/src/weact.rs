//! A simulated WeAct Studio Power Monitor Mini V1 with firmware V1.0.2.0, fed by
//! a USB-PD source offering 5, 9, 12, 15 and 20 V at 3 A, with a load drawing
//! 0.5 A. A PD request moves the output to the step asked for at once; the real
//! one takes a moment. Writes are not answered, like the real one's.
use hwmcp_protocol::weact::*;
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

pub const SERIAL_NUMBER: &str = "0123456789AB";
pub const AMPS: f64 = 0.5;
const STEPS: [u16; 5] = [5000, 9000, 12000, 15000, 20000];

struct Meter {
    started: Instant,
    counted_from: Instant,
    step: u8,
    peak_mv: u32,
}

impl Meter {
    fn millivolts(&self) -> u32 {
        u32::from(STEPS[usize::from(self.step) - 1])
    }

    fn answer(&mut self, command: u8) -> Option<Vec<u8>> {
        let mv = self.millivolts();
        self.peak_mv = self.peak_mv.max(mv);
        let tenth_ma = (AMPS * 10_000.0) as i32;
        let mw = (f64::from(mv) * AMPS) as u32;
        let hours = self.counted_from.elapsed().as_secs_f64() / 3600.0;
        let mut data = match command {
            WHO_AM_I => b"WeAct Studio Power Monitor Mini V1".to_vec(),
            VERSION => b"V1.0.2.0_0A0B0C0D".to_vec(),
            SERIAL => SERIAL_NUMBER.as_bytes().to_vec(),
            LIVE => [mv.to_le_bytes(), tenth_ma.to_le_bytes(), mw.to_le_bytes()].concat(),
            PEAK => [
                self.peak_mv.to_le_bytes(),
                tenth_ma.to_le_bytes(),
                ((f64::from(self.peak_mv) * AMPS) as u32).to_le_bytes(),
            ]
            .concat(),
            ENERGY => [
                ((AMPS * 1000.0 * hours) as u32).to_le_bytes(),
                ((f64::from(mv) * AMPS * hours) as u32).to_le_bytes(),
            ]
            .concat(),
            UPTIME => (self.started.elapsed().as_secs() as u32).to_le_bytes().to_vec(),
            INPUT => vec![1],
            SHUNT => vec![5],
            PDO_COUNTS => vec![STEPS.len() as u8, 0, 0],
            FIXED_PDOS => STEPS
                .iter()
                .flat_map(|v| [v.to_le_bytes(), 3000u16.to_le_bytes()].concat())
                .collect(),
            PPS_PDOS | AVS_PDOS => Vec::new(),
            PD_STEP => [vec![self.step], (mv as u16).to_le_bytes().to_vec()].concat(),
            PD_STEP_CURRENT => [
                vec![self.step],
                (mv as u16).to_le_bytes().to_vec(),
                3000u16.to_le_bytes().to_vec(),
            ]
            .concat(),
            _ => return None,
        };
        let mut bytes = vec![command | 0x80];
        if answer_length(command).is_none() {
            bytes.push(data.len() as u8);
        }
        bytes.append(&mut data);
        bytes.push(0x0A);
        Some(bytes)
    }
}

pub fn connect() -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let now = Instant::now();
        let mut meter = Meter {
            started: now - std::time::Duration::from_secs(1000),
            counted_from: now,
            step: 1,
            peak_mv: 0,
        };
        let mut byte = [0u8; 1];
        loop {
            if peer.read_exact(&mut byte).await.is_err() {
                return;
            }
            let command = byte[0];
            // Writes carry data of a known length before their 0x0A.
            let data_length = match command {
                CLEAR => 0,
                PD_STEP => 3,
                PD_STEP_CURRENT => 5,
                _ => 0,
            };
            let mut rest = vec![0u8; data_length + 1];
            if peer.read_exact(&mut rest).await.is_err() {
                return;
            }
            let out = if command & 0x80 != 0 {
                meter.answer(command & 0x7F)
            } else {
                match command {
                    CLEAR => {
                        meter.counted_from = Instant::now();
                        meter.peak_mv = 0;
                    }
                    PD_STEP | PD_STEP_CURRENT => {
                        let step = rest[0];
                        let mv = u16::from_le_bytes([rest[1], rest[2]]);
                        if let Some(at) = STEPS.iter().position(|&v| v == mv) {
                            if usize::from(step) == at + 1 {
                                meter.step = step;
                            }
                        }
                    }
                    _ => {}
                }
                None
            };
            if let Some(out) = out {
                if peer.write_all(&out).await.is_err() {
                    return;
                }
            }
        }
    });
    Box::new(host)
}
