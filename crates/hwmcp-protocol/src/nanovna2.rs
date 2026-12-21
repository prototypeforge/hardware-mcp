//! The binary register protocol of the NanoVNA V2 (S-A-A-2) family, which
//! the LiteVNA also speaks, and a façade that lets such an analyzer be driven
//! with text messages like every other instrument.
//!
//! The device is a USB serial port. The host sends one-byte opcodes followed
//! by a register address and data, all little-endian, with no delimiters;
//! only read opcodes are answered. Sweep data comes out of a FIFO register
//! as 32-byte records holding the raw reference wave and the two received
//! waves for one frequency. The host divides them to get S11 and S21.
//!
//! **The data is uncorrected.** The calibration stored in the device is not
//! applied to what it sends over USB; correcting it is the host's job, and
//! this adapter does not do that yet.
//!
//! The façade's dialect:
//!
//! | Message                           | Meaning                                         |
//! |-----------------------------------|-------------------------------------------------|
//! | `MODEL?`                          | `V2 rev <n>` (or `variant <v> rev <n>`)         |
//! | `FW?`                             | firmware version, `major.minor`                 |
//! | `REG? <addr> [u8\|u16\|u32\|u64]`    | read a register (`u8` by default)               |
//! | `REG <addr> [u8\|u16\|u32\|u64] <v>` | write a register                                |
//! | `SWEEP? <start> <stop> <points>`  | one sweep: a line `freq s11re s11im s21re s21im` per point |
//!
//! Protocol facts follow the NanoVNA V2 firmware and user manual, the LiteVNA
//! user guide and the nanovna-saver implementation. Nothing here has talked
//! to a real device yet.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OP_INDICATE: u8 = 0x0D;
const OP_READ: u8 = 0x10;
const OP_READ2: u8 = 0x11;
const OP_READ4: u8 = 0x12;
const OP_READFIFO: u8 = 0x18;
const OP_WRITE: u8 = 0x20;
const OP_WRITE2: u8 = 0x21;
const OP_WRITE4: u8 = 0x22;
const OP_WRITE8: u8 = 0x23;

pub const REG_SWEEP_START: u8 = 0x00;
pub const REG_SWEEP_STEP: u8 = 0x10;
pub const REG_SWEEP_POINTS: u8 = 0x20;
pub const REG_VALUES_PER_FREQUENCY: u8 = 0x22;
/// Writing 2 here hands the screen back to the device's own interface.
pub const REG_MODE: u8 = 0x26;
pub const REG_FIFO: u8 = 0x30;
pub const REG_VARIANT: u8 = 0xF0;
pub const REG_HARDWARE_REVISION: u8 = 0xF2;
pub const REG_FIRMWARE_MAJOR: u8 = 0xF3;
pub const REG_FIRMWARE_MINOR: u8 = 0xF4;

/// The byte every device of the family answers `INDICATE` with.
pub const INDICATION: u8 = b'2';
/// The device variant all known members of the family report.
pub const VARIANT_V2: u8 = 2;
pub const RECORD_BYTES: usize = 32;
/// A FIFO read is counted in one byte.
const MAX_RECORDS_PER_READ: usize = 255;
pub const MAX_POINTS: u16 = 1024;
/// Time the device is given per point, on top of the caller's patience.
const PER_POINT: Duration = Duration::from_millis(50);
/// Pause after configuring a sweep, as the reference host software leaves.
const SETTLE: Duration = Duration::from_millis(50);

/// How many bytes a register access covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    U8,
    U16,
    U32,
    U64,
}

impl Width {
    fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 => 4,
            Self::U64 => 8,
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_lowercase().as_str() {
            "u8" => Some(Self::U8),
            "u16" => Some(Self::U16),
            "u32" => Some(Self::U32),
            "u64" => Some(Self::U64),
            _ => None,
        }
    }
}

/// One message of the façade's dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Model,
    Firmware,
    Read { address: u8, width: Width },
    Write { address: u8, width: Width, value: u64 },
    Sweep { start: u64, stop: u64, points: u16 },
}

impl Command {
    pub fn is_query(&self) -> bool {
        !matches!(self, Self::Write { .. })
    }

    /// Parse a message. `Ok(None)` means the header is not part of the
    /// dialect; `Err` explains what is wrong with one that is.
    pub fn parse(message: &str) -> std::result::Result<Option<Self>, String> {
        let mut words = message.split_whitespace();
        let header = words.next().unwrap_or("").to_ascii_uppercase();
        let rest: Vec<&str> = words.collect();
        let number = |text: &str| -> std::result::Result<u64, String> {
            let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => text.parse(),
            };
            parsed.map_err(|_| format!("{text:?} is not a whole number"))
        };
        let address = |text: &str| -> std::result::Result<u8, String> {
            u8::try_from(number(text)?).map_err(|_| format!("register address {text} is beyond 0xFF"))
        };
        match (header.as_str(), rest.as_slice()) {
            ("MODEL?", []) => Ok(Some(Self::Model)),
            ("FW?", []) => Ok(Some(Self::Firmware)),
            ("MODEL?" | "FW?", _) => Err("takes no arguments".into()),
            ("REG?", [a]) => Ok(Some(Self::Read {
                address: address(a)?,
                width: Width::U8,
            })),
            ("REG?", [a, w]) => Ok(Some(Self::Read {
                address: address(a)?,
                width: Width::parse(w).ok_or_else(|| format!("{w:?} is not u8, u16, u32 or u64"))?,
            })),
            ("REG?", _) => Err("expected REG? <address> [u8|u16|u32|u64]".into()),
            ("REG", [a, rest @ ..]) => {
                let (width, value) = match rest {
                    [v] => (Width::U8, v),
                    [w, v] => (
                        Width::parse(w).ok_or_else(|| format!("{w:?} is not u8, u16, u32 or u64"))?,
                        v,
                    ),
                    _ => return Err("expected REG <address> [u8|u16|u32|u64] <value>".into()),
                };
                let value = number(value)?;
                if width != Width::U64 && value >> (8 * width.bytes()) != 0 {
                    return Err(format!(
                        "{value} does not fit the register's {} byte(s)",
                        width.bytes()
                    ));
                }
                Ok(Some(Self::Write {
                    address: address(a)?,
                    width,
                    value,
                }))
            }
            ("REG", _) => Err("expected REG <address> [u8|u16|u32|u64] <value>".into()),
            ("SWEEP?", [start, stop, points]) => {
                let (start, stop) = (number(start)?, number(stop)?);
                let points = u16::try_from(number(points)?)
                    .ok()
                    .filter(|p| (2..=MAX_POINTS).contains(p))
                    .ok_or_else(|| format!("a sweep takes 2 to {MAX_POINTS} points"))?;
                if start == 0 || start >= stop {
                    return Err("a sweep needs 0 < start < stop, in hertz".into());
                }
                Ok(Some(Self::Sweep { start, stop, points }))
            }
            ("SWEEP?", _) => Err("expected SWEEP? <start Hz> <stop Hz> <points>".into()),
            _ => Ok(None),
        }
    }
}

/// One FIFO record: the waves measured at one frequency.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Record {
    /// Reference (outgoing) wave on port 1.
    pub forward: [f64; 2],
    /// Wave reflected back into port 1.
    pub reflected: [f64; 2],
    /// Wave arriving at port 2.
    pub through: [f64; 2],
    /// Which point of the sweep this is.
    pub index: u16,
}

impl Record {
    pub fn decode(bytes: &[u8; RECORD_BYTES]) -> Self {
        let int = |at: usize| {
            f64::from(i32::from_le_bytes([
                bytes[at],
                bytes[at + 1],
                bytes[at + 2],
                bytes[at + 3],
            ]))
        };
        Self {
            forward: [int(0), int(4)],
            reflected: [int(8), int(12)],
            through: [int(16), int(20)],
            index: u16::from_le_bytes([bytes[24], bytes[25]]),
        }
    }

    /// S11 and S21: the received waves relative to the reference.
    /// `None` when the reference is zero, which no working device sends.
    pub fn s_parameters(&self) -> Option<([f64; 2], [f64; 2])> {
        let [c, d] = self.forward;
        let power = c * c + d * d;
        if power == 0.0 {
            return None;
        }
        let over = |[a, b]: [f64; 2]| [(a * c + b * d) / power, (b * c - a * d) / power];
        Some((over(self.reflected), over(self.through)))
    }
}

/// The text face of a V2-family analyzer.
pub struct V2Facade {
    stream: BoxStream,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
    patience: Duration,
    /// A read timed out: its bytes may still arrive, and the protocol has no
    /// framing to tell them from the answer to the next read.
    out_of_step: bool,
}

/// A line with nothing arriving for this long has nothing more in flight.
const QUIET: Duration = Duration::from_millis(20);
/// How long to keep discarding input from a device that does not go quiet.
const DISCARD_FOR: Duration = Duration::from_millis(500);

impl V2Facade {
    /// Wrap a serial line and check that a V2-family device is on it.
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let mut facade = Self {
            stream,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
            patience,
            out_of_step: false,
        };
        facade.regain_step().await?;
        Ok(facade)
    }

    /// Get the device and this adapter to the start of a command with nothing in
    /// flight: at connect, and again after any read that timed out.
    async fn regain_step(&mut self) -> Result<()> {
        // Whatever is unread, from an earlier program or an answer that came late,
        // would be taken for answers. A device that never stops sending is not one of these.
        let deadline = tokio::time::Instant::now() + DISCARD_FOR;
        let mut stale = [0u8; 256];
        while let Ok(read) = tokio::time::timeout(QUIET, self.stream.read(&mut stale)).await {
            match read {
                Ok(0) => return Err(Error::Transport("the serial line closed".into())),
                Ok(_) => {}
                Err(e) => return Err(Error::Transport(format!("cannot read from the analyzer: {e}"))),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Protocol(
                    "the device keeps sending data nobody asked for; it is not a NanoVNA V2 \
                     waiting for commands"
                        .into(),
                ));
            }
        }
        // Eight no-ops bring the device's parser back to the start of a command.
        self.send(&[0; 8]).await?;
        self.send(&[OP_INDICATE]).await?;
        let mut answer = [0u8; 1];
        let patience = self.patience;
        match self.receive(&mut answer, patience).await {
            Ok(()) if answer[0] == INDICATION => {
                self.out_of_step = false;
                Ok(())
            }
            Ok(()) => Err(Error::Protocol(
                "the device does not answer like a NanoVNA V2 or LiteVNA; a classic NanoVNA \
                 (NanoVNA-H, -H4) has a text shell instead: connect to it with shell://"
                    .into(),
            )),
            Err(Error::Timeout(_)) => Err(Error::Protocol(
                "no answer to the NanoVNA V2 handshake; check the port, and that the device is \
                 not in its firmware-update mode"
                    .into(),
            )),
            Err(e) => Err(e),
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let io = |e: std::io::Error| Error::Transport(format!("cannot write to the analyzer: {e}"));
        self.stream.write_all(bytes).await.map_err(io)?;
        self.stream.flush().await.map_err(io)
    }

    async fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> Result<()> {
        match tokio::time::timeout(timeout, self.stream.read_exact(buffer)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(Error::Transport(format!("cannot read from the analyzer: {e}"))),
            Err(_) => {
                self.out_of_step = true;
                Err(Error::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn read(&mut self, address: u8, width: Width) -> Result<u64> {
        let mut value = [0u8; 8];
        match width {
            Width::U8 => self.send(&[OP_READ, address]).await?,
            Width::U16 => self.send(&[OP_READ2, address]).await?,
            Width::U32 => self.send(&[OP_READ4, address]).await?,
            // There is no 8-byte read; the two halves are separate registers.
            Width::U64 => {
                self.send(&[OP_READ4, address, OP_READ4, address.wrapping_add(4)])
                    .await?
            }
        }
        let patience = self.patience;
        self.receive(&mut value[..width.bytes()], patience).await?;
        Ok(u64::from_le_bytes(value))
    }

    async fn write(&mut self, address: u8, width: Width, value: u64) -> Result<()> {
        let opcode = match width {
            Width::U8 => OP_WRITE,
            Width::U16 => OP_WRITE2,
            Width::U32 => OP_WRITE4,
            Width::U64 => OP_WRITE8,
        };
        let mut message = vec![opcode, address];
        message.extend_from_slice(&value.to_le_bytes()[..width.bytes()]);
        self.send(&message).await
    }

    async fn sweep(&mut self, start: u64, stop: u64, points: u16) -> Result<String> {
        let count = usize::from(points);
        let step = (stop - start) / (u64::from(points) - 1);
        // The device forgets these when it goes back to its own screen, so set them every time.
        self.write(REG_SWEEP_START, Width::U64, start).await?;
        self.write(REG_SWEEP_STEP, Width::U64, step).await?;
        self.write(REG_SWEEP_POINTS, Width::U16, u64::from(points))
            .await?;
        self.write(REG_VALUES_PER_FREQUENCY, Width::U16, 1).await?;
        tokio::time::sleep(SETTLE).await;
        // The sweep runs continuously; drop what was measured with the old settings.
        self.write(REG_FIFO, Width::U8, 0).await?;

        // Records arrive in sweep order but may start anywhere in the sweep.
        let mut lines: Vec<Option<String>> = vec![None; count];
        let (mut filled, mut read) = (0, 0);
        let result = loop {
            if filled == count {
                break Ok(());
            }
            if read >= 3 * count {
                break Err(Error::Protocol(format!(
                    "the analyzer sent {read} records but only {filled} of {count} sweep points"
                )));
            }
            let batch = (count - filled).min(MAX_RECORDS_PER_READ);
            self.send(&[OP_READFIFO, REG_FIFO, batch as u8]).await?;
            let mut data = vec![0u8; batch * RECORD_BYTES];
            let timeout = self.patience + PER_POINT * batch as u32;
            if let Err(e) = self.receive(&mut data, timeout).await {
                break Err(e);
            }
            read += batch;
            for bytes in data.as_chunks::<RECORD_BYTES>().0 {
                let record = Record::decode(bytes);
                let Some(slot) = lines.get_mut(usize::from(record.index)) else {
                    continue;
                };
                let Some((s11, s21)) = record.s_parameters() else {
                    continue;
                };
                if slot.is_none() {
                    filled += 1;
                }
                let frequency = start + step * u64::from(record.index);
                *slot = Some(format!("{frequency} {} {} {} {}", s11[0], s11[1], s21[0], s21[1]));
            }
        };
        // Hand the screen back whether or not the sweep worked.
        self.write(REG_MODE, Width::U8, 2).await?;
        result?;
        Ok(lines.into_iter().flatten().collect::<Vec<_>>().join("\n"))
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(match command {
            Command::Model => {
                let variant = self.read(REG_VARIANT, Width::U8).await?;
                let revision = self.read(REG_HARDWARE_REVISION, Width::U8).await?;
                Some(match variant == u64::from(VARIANT_V2) {
                    true => format!("V2 rev {revision}"),
                    false => format!("variant {variant} rev {revision}"),
                })
            }
            Command::Firmware => {
                let major = self.read(REG_FIRMWARE_MAJOR, Width::U8).await?;
                let minor = self.read(REG_FIRMWARE_MINOR, Width::U8).await?;
                Some(format!("{major}.{minor}"))
            }
            Command::Read { address, width } => Some(self.read(address, width).await?.to_string()),
            Command::Write {
                address,
                width,
                value,
            } => {
                self.write(address, width, value).await?;
                None
            }
            Command::Sweep { start, stop, points } => Some(self.sweep(start, stop, points).await?),
        })
    }
}

#[async_trait]
impl Transport for V2Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(message);
        let text = text.trim();
        let header = text.split_whitespace().next().unwrap_or("");
        if crate::scpi::header_matches("SYSTem:ERRor?", header) {
            self.responses.push_back(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{}\"", message.replace('"', "'")),
                None => "0,\"No error\"".into(),
            });
            return Ok(());
        }
        let command = Command::parse(text);
        if self.out_of_step && matches!(command, Ok(Some(_))) {
            self.regain_step().await?;
        }
        match command {
            Ok(Some(command)) => match self.run(command).await {
                Ok(Some(answer)) => self.responses.push_back(answer),
                Ok(None) => {}
                // A device that sends nonsense is reported like an instrument error;
                // a dead line is the caller's to handle.
                Err(Error::Protocol(why)) => self.errors.push_back((-230, why)),
                Err(e) => return Err(e),
            },
            Ok(None) => self.errors.push_back((
                -113,
                format!("Undefined header; {header:?} is not a NanoVNA V2 command"),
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
            "the NanoVNA V2 protocol has no binary block data".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(message: &str) -> std::result::Result<Option<Command>, String> {
        Command::parse(message)
    }

    #[test]
    fn the_dialect_is_parsed() {
        assert_eq!(parse("MODEL?"), Ok(Some(Command::Model)));
        assert_eq!(parse("fw?"), Ok(Some(Command::Firmware)));
        assert_eq!(
            parse("REG? 0xF2"),
            Ok(Some(Command::Read {
                address: 0xF2,
                width: Width::U8
            }))
        );
        assert_eq!(
            parse("REG? 92 u16"),
            Ok(Some(Command::Read {
                address: 92,
                width: Width::U16
            }))
        );
        assert_eq!(
            parse("REG 0x26 2"),
            Ok(Some(Command::Write {
                address: 0x26,
                width: Width::U8,
                value: 2
            }))
        );
        assert_eq!(
            parse("REG 0x00 u64 6300000000"),
            Ok(Some(Command::Write {
                address: 0,
                width: Width::U64,
                value: 6_300_000_000
            }))
        );
        assert_eq!(
            parse("SWEEP? 50000 900000000 101"),
            Ok(Some(Command::Sweep {
                start: 50_000,
                stop: 900_000_000,
                points: 101
            }))
        );
        assert_eq!(parse("scan? 1 2 3"), Ok(None));
        assert_eq!(parse("*IDN?"), Ok(None));
    }

    #[test]
    fn mistakes_in_the_dialect_are_explained() {
        for bad in [
            "MODEL? 1",
            "REG?",
            "REG? 0x100",
            "REG? 1 u7",
            "REG 1",
            "REG 1 u8 256",
            "REG 1 u16 65536",
            "REG 1 u8 -1",
            "REG 1 u8 2 3",
            "SWEEP? 1 2",
            "SWEEP? 100 100 11",
            "SWEEP? 200 100 11",
            "SWEEP? 0 100 11",
            "SWEEP? 100 200 1",
            "SWEEP? 100 200 1025",
            "SWEEP? 1e6 2e6 11",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_record_is_decoded_and_referenced_to_the_outgoing_wave() {
        let mut bytes = [0u8; RECORD_BYTES];
        let values: [i32; 6] = [3000, -4000, 3000, -4000, 8000, 6000];
        for (i, value) in values.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[24..26].copy_from_slice(&517u16.to_le_bytes());
        let record = Record::decode(&bytes);
        assert_eq!(record.index, 517);
        assert_eq!(record.forward, [3000.0, -4000.0]);
        let (s11, s21) = record.s_parameters().unwrap();
        // Reflected equals forward: S11 = 1. Through is forward times 2j: S21 = 2j.
        assert!((s11[0] - 1.0).abs() < 1e-12 && s11[1].abs() < 1e-12, "{s11:?}");
        assert!(s21[0].abs() < 1e-12 && (s21[1] - 2.0).abs() < 1e-12, "{s21:?}");
    }

    #[test]
    fn a_record_without_a_reference_gives_no_s_parameters() {
        assert!(Record::decode(&[0; RECORD_BYTES]).s_parameters().is_none());
    }
}
