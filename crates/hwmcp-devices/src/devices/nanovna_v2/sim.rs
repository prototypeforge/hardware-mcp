//! A simulated network analyzer speaking the binary register protocol of the
//! NanoVNA V2 family (which the LiteVNA uses too). The device under test is
//! the same band-pass filter as the shell analyzer's.
//!
//! Like the real devices it answers only read opcodes, sweeps continuously,
//! and hands out raw waves: the reference wave is deliberately not 1, so a
//! host that forgets to divide by it gets visibly wrong numbers. After the
//! FIFO is cleared the next record is not the first point of the sweep.

use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

use hwmcp_sim::vna::filter;

/// What register 0xF0 reports. Real devices report 2; this is "S" for simulator.
pub const VARIANT: u8 = 0x53;
pub const HARDWARE_REVISION: u8 = 1;
pub const FIRMWARE: (u8, u8) = (0, 1);
pub const BATTERY_MILLIVOLTS: u16 = 4100;
/// The raw reference wave in every record.
pub const REFERENCE: [f64; 2] = [30_000_000.0, -40_000_000.0];
/// Where in the sweep the device happens to be when the FIFO is cleared.
pub const RESUMES_AT: u16 = 3;

const RECORD_BYTES: usize = 32;

struct Analyzer {
    registers: [u8; 256],
    /// The sweep point the next FIFO record carries.
    next: u16,
}

impl Analyzer {
    fn new() -> Self {
        let mut analyzer = Self {
            registers: [0; 256],
            next: 0,
        };
        analyzer.store(0x00, &100_000_000u64.to_le_bytes());
        analyzer.store(0x10, &1_000_000u64.to_le_bytes());
        analyzer.store(0x20, &101u16.to_le_bytes());
        analyzer.store(0x22, &1u16.to_le_bytes());
        analyzer.store(0x5C, &BATTERY_MILLIVOLTS.to_le_bytes());
        analyzer.store(0xF0, &[VARIANT, 1, HARDWARE_REVISION, FIRMWARE.0, FIRMWARE.1]);
        analyzer
    }

    fn store(&mut self, address: u8, bytes: &[u8]) {
        for (offset, byte) in bytes.iter().enumerate() {
            self.registers[usize::from(address).wrapping_add(offset) % 256] = *byte;
        }
    }

    fn load(&self, address: u8, count: usize) -> Vec<u8> {
        (0..count)
            .map(|offset| self.registers[usize::from(address).wrapping_add(offset) % 256])
            .collect()
    }

    fn number(&self, address: u8, count: usize) -> u64 {
        let mut bytes = [0u8; 8];
        bytes[..count].copy_from_slice(&self.load(address, count));
        u64::from_le_bytes(bytes)
    }

    fn points(&self) -> u16 {
        (self.number(0x20, 2) as u16).max(1)
    }

    fn write(&mut self, address: u8, bytes: &[u8]) {
        // The identity block is read-only.
        if address < 0xF0 {
            self.store(address, bytes);
        }
        if address == 0x30 {
            self.next = RESUMES_AT % self.points();
        }
    }

    /// The next record of the continuous sweep.
    fn record(&mut self) -> [u8; RECORD_BYTES] {
        let index = self.next;
        self.next = (index + 1) % self.points();
        let frequency = self.number(0x00, 8) as f64 + self.number(0x10, 8) as f64 * f64::from(index);
        let (s11, s21) = filter(frequency);
        let [c, d] = REFERENCE;
        let times = |[a, b]: [f64; 2]| [a * c - b * d, a * d + b * c];
        let mut record = [0u8; RECORD_BYTES];
        let waves = [REFERENCE, times(s11), times(s21)];
        for (i, value) in waves.iter().flatten().enumerate() {
            record[i * 4..i * 4 + 4].copy_from_slice(&(value.round() as i32).to_le_bytes());
        }
        record[24..26].copy_from_slice(&index.to_le_bytes());
        record
    }
}

async fn serve(mut stream: DuplexStream) -> std::io::Result<()> {
    let mut analyzer = Analyzer::new();
    loop {
        let opcode = stream.read_u8().await?;
        match opcode {
            0x0D => stream.write_all(b"2").await?,
            0x10..=0x12 => {
                let address = stream.read_u8().await?;
                let count = 1 << (opcode - 0x10);
                stream.write_all(&analyzer.load(address, count)).await?;
            }
            0x18 => {
                let address = stream.read_u8().await?;
                let count = match stream.read_u8().await? {
                    0 => usize::from(analyzer.points()),
                    n => usize::from(n),
                };
                if address == 0x30 {
                    let mut reply = Vec::with_capacity(count * RECORD_BYTES);
                    for _ in 0..count {
                        reply.extend_from_slice(&analyzer.record());
                    }
                    stream.write_all(&reply).await?;
                }
            }
            0x20..=0x23 => {
                let address = stream.read_u8().await?;
                let mut data = vec![0u8; 1 << (opcode - 0x20)];
                stream.read_exact(&mut data).await?;
                analyzer.write(address, &data);
            }
            0x28 => {
                let _address = stream.read_u8().await?;
                let mut data = vec![0u8; usize::from(stream.read_u8().await?)];
                stream.read_exact(&mut data).await?;
            }
            // No-ops and anything unknown are skipped, as the device's parser does.
            _ => {}
        }
    }
}

/// Start a simulated analyzer and return the serial line to it.
/// Must be called from within a tokio runtime; the analyzer stops when the line is dropped.
pub fn connect() -> BoxStream {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let _ = serve(theirs).await;
    });
    Box::new(ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_continue_from_where_the_sweep_was_and_wrap() {
        let mut analyzer = Analyzer::new();
        analyzer.write(0x20, &5u16.to_le_bytes());
        analyzer.write(0x30, &[0]);
        let indexes: Vec<u16> = (0..7)
            .map(|_| {
                let record = analyzer.record();
                u16::from_le_bytes([record[24], record[25]])
            })
            .collect();
        assert_eq!(indexes, [3, 4, 0, 1, 2, 3, 4]);
    }

    #[test]
    fn the_identity_block_cannot_be_overwritten() {
        let mut analyzer = Analyzer::new();
        analyzer.write(0xF0, &[9]);
        assert_eq!(analyzer.load(0xF0, 1), [VARIANT]);
        assert_eq!(analyzer.number(0x5C, 2), u64::from(BATTERY_MILLIVOLTS));
    }
}
