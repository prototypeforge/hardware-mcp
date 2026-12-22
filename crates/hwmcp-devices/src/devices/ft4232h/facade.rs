//! One channel of an FTDI FT4232H as I2C, SPI, JTAG, UART or eight pins, and a
//! façade that lets it be driven with text messages like every other instrument.
//!
//! Channels A and B have the MPSSE, a small engine that takes commands in the
//! byte stream (FTDI AN_108); C and D have only the UART and bit-bang mode.
//! Pin numbers are the bits of the channel: 0 is xDBUS0.
//!
//! | Pin | UART | I2C | SPI | JTAG |
//! |---|---|---|---|---|
//! | 0 | TXD | SCL | SCK | TCK |
//! | 1 | RXD | SDA, joined to pin 2 | MOSI | TDI |
//! | 2 | RTS# | SDA, joined to pin 1 | MISO | TDO |
//! | 3 | CTS# | free | CS, low while selected | TMS |
//! | 4 to 7 | DTR#, DSR#, DCD#, RI# | free | free | free |
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `SN?` | `FT4232H` and the chip's serial number |
//! | `STATUS?` | channel, mode, clock and the pins, as JSON |
//! | `TEST?` | send a pattern through the MPSSE's internal loopback; drives no pin |
//! | `PIN:OUT <n> ON\|OFF`, `PIN:IN <n>` | drive a pin, or release it |
//! | `SAFE` | leave every mode, all pins inputs |
//! | `I2C:BEGIN <khz>`, `I2C:SCAN?` | I2C, and the addresses that answer |
//! | `I2C:READ? <addr> <register> <count>` | read from an 8-bit register |
//! | `I2C:WRITE <addr> <hex>` | write bytes |
//! | `I2C:TRANSFER? <addr> <hex> <count>` | write, then read after a repeated start |
//! | `I2C:RECEIVE? <addr> <count>` | read without writing first |
//! | `SPI:BEGIN <khz> <0\|2>` | SPI, in that mode |
//! | `SPI:TRANSFER? <hex>` | full duplex: as many bytes back as sent |
//! | `SPI:READ? <hex> <count>` | write, then read, in one selection |
//! | `SPI:WRITE <hex>` | write only |
//! | `JTAG:BEGIN <khz>`, `JTAG:RESET` | JTAG, and Test-Logic-Reset |
//! | `JTAG:IDS?` | the devices of the chain, from TDO on |
//! | `JTAG:IR? <bits> <hex>`, `JTAG:DR? <bits> <hex>` | shift a register, end in Run-Test/Idle |
//! | `JTAG:IDLE <clocks>` | clock in Run-Test/Idle |
//! | `UART:BEGIN <baud> <8N1 ...>` | UART with these line settings |
//! | `UART:WRITE <hex>`, `UART:READ? <count> <ms>` | send; receive what comes within a time |
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::ftdi::{BitMode, FtdiPort, Line, Parity};
use hwmcp_transport::Transport;
use serde_json::{json, Value};

pub const I2C_KHZ: RangeInclusive<u32> = 10..=1000;
/// SPI and JTAG clock range in kHz.
pub const CLOCK_KHZ: RangeInclusive<u32> = 1..=30_000;
pub const BAUD: RangeInclusive<u32> = 300..=12_000_000;
/// Most bytes in one direction of one command.
pub const MAX_BYTES: usize = 4096;
/// Most devices looked for in a JTAG chain.
const MAX_CHAIN: usize = 16;
/// Bytes per exchange with the MPSSE, below its 2 KiB buffers.
const CHUNK: usize = 1024;

const SCL: u8 = 0b001;
const SDA: u8 = 0b010;
const SDA_IN: u8 = 0b100;
const CS: u8 = 0b1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Model,
    Serial,
    Status,
    Test,
    PinOut {
        pin: u8,
        high: bool,
    },
    PinIn {
        pin: u8,
    },
    Safe,
    I2cBegin {
        khz: u32,
    },
    I2cScan,
    I2cWrite {
        address: u8,
        data: Vec<u8>,
    },
    /// `register`: whether `write` is a register index to report as such.
    I2cRead {
        address: u8,
        write: Vec<u8>,
        count: usize,
        register: bool,
    },
    SpiBegin {
        khz: u32,
        mode: u8,
    },
    SpiTransfer {
        data: Vec<u8>,
    },
    SpiRead {
        data: Vec<u8>,
        count: usize,
    },
    SpiWrite {
        data: Vec<u8>,
    },
    JtagBegin {
        khz: u32,
    },
    JtagReset,
    JtagIds,
    JtagShift {
        instruction: bool,
        bits: usize,
        data: Vec<u8>,
    },
    JtagIdle {
        clocks: usize,
    },
    UartBegin(Line),
    UartWrite {
        data: Vec<u8>,
    },
    UartRead {
        count: usize,
        wait: Duration,
    },
}

fn number(s: &str, range: RangeInclusive<u32>, what: &str) -> std::result::Result<u32, String> {
    let n: u32 = s
        .parse()
        .ok()
        .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("{what} {s:?} is not a decimal number"))?;
    if range.contains(&n) {
        Ok(n)
    } else {
        Err(format!(
            "{what} {n} is outside {} to {}",
            range.start(),
            range.end()
        ))
    }
}

fn hex_bytes(s: &str) -> std::result::Result<Vec<u8>, String> {
    if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{s:?} is not a string of hex bytes"));
    }
    if s.len() / 2 > MAX_BYTES {
        return Err(format!("{} bytes, at most {MAX_BYTES}", s.len() / 2));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

fn line(baud: u32, format: &str) -> std::result::Result<Line, String> {
    let [data @ (b'7' | b'8'), parity @ (b'N' | b'E' | b'O'), stop @ (b'1' | b'2')] = format.as_bytes()
    else {
        return Err(format!("{format:?} is not a UART format such as 8N1"));
    };
    Ok(Line {
        baud,
        data_bits: data - b'0',
        parity: match parity {
            b'E' => Parity::Even,
            b'O' => Parity::Odd,
            _ => Parity::None,
        },
        two_stop_bits: *stop == b'2',
    })
}

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let address = |s: &str| number(s, 0x08..=0x77, "address").map(|n| n as u8);
        let count = |s: &str| number(s, 1..=MAX_BYTES as u32, "count").map(|n| n as usize);
        let pin = |s: &str| number(s, 0..=7, "pin").map(|n| n as u8);
        let clock = |s: &str| number(s, CLOCK_KHZ, "speed");
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["SN?"] => Self::Serial,
            ["STATUS?"] => Self::Status,
            ["TEST?"] => Self::Test,
            ["PIN:OUT", n, level @ ("ON" | "OFF")] => Self::PinOut {
                pin: pin(n)?,
                high: *level == "ON",
            },
            ["PIN:IN", n] => Self::PinIn { pin: pin(n)? },
            ["SAFE"] => Self::Safe,
            ["I2C:BEGIN", khz] => Self::I2cBegin {
                khz: number(khz, I2C_KHZ, "speed")?,
            },
            ["I2C:SCAN?"] => Self::I2cScan,
            ["I2C:READ?", a, register, n] => Self::I2cRead {
                address: address(a)?,
                write: vec![number(register, 0..=255, "register")? as u8],
                count: count(n)?,
                register: true,
            },
            ["I2C:WRITE", a, data] => Self::I2cWrite {
                address: address(a)?,
                data: hex_bytes(data)?,
            },
            ["I2C:TRANSFER?", a, data, n] => Self::I2cRead {
                address: address(a)?,
                write: hex_bytes(data)?,
                count: count(n)?,
                register: false,
            },
            ["I2C:RECEIVE?", a, n] => Self::I2cRead {
                address: address(a)?,
                write: Vec::new(),
                count: count(n)?,
                register: false,
            },
            ["SPI:BEGIN", khz, mode @ ("0" | "2")] => Self::SpiBegin {
                khz: clock(khz)?,
                mode: if *mode == "0" { 0 } else { 2 },
            },
            ["SPI:TRANSFER?", data] => Self::SpiTransfer {
                data: hex_bytes(data)?,
            },
            ["SPI:READ?", data, n] => Self::SpiRead {
                data: hex_bytes(data)?,
                count: count(n)?,
            },
            ["SPI:WRITE", data] => Self::SpiWrite {
                data: hex_bytes(data)?,
            },
            ["JTAG:BEGIN", khz] => Self::JtagBegin { khz: clock(khz)? },
            ["JTAG:RESET"] => Self::JtagReset,
            ["JTAG:IDS?"] => Self::JtagIds,
            [register @ ("JTAG:IR?" | "JTAG:DR?"), bits, data] => {
                let bits = number(bits, 1..=(MAX_BYTES * 8) as u32, "bits")? as usize;
                let data = hex_bytes(data)?;
                if data.len() != bits.div_ceil(8) {
                    return Err(format!(
                        "{bits} bits are {} bytes, not {}",
                        bits.div_ceil(8),
                        data.len()
                    ));
                }
                Self::JtagShift {
                    instruction: *register == "JTAG:IR?",
                    bits,
                    data,
                }
            }
            ["JTAG:IDLE", n] => Self::JtagIdle {
                clocks: number(n, 1..=100_000, "clocks")? as usize,
            },
            ["UART:BEGIN", baud, format] => Self::UartBegin(line(number(baud, BAUD, "baud rate")?, format)?),
            ["UART:WRITE", data] => Self::UartWrite {
                data: hex_bytes(data)?,
            },
            ["UART:READ?", n, ms] => Self::UartRead {
                count: count(n)?,
                wait: Duration::from_millis(number(ms, 1..=3000, "time")?.into()),
            },
            _ => return Err(format!("{text:?} is not an FT4232H facade command")),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// As it was found: nothing has been changed.
    Untouched,
    /// All pins are inputs or driven one by one.
    Pins,
    Uart(Line),
    I2c {
        khz: u32,
    },
    Spi {
        khz: u32,
        mode: u8,
    },
    Jtag {
        khz: u32,
    },
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Untouched => "untouched",
            Self::Pins => "pins",
            Self::Uart(_) => "uart",
            Self::I2c { .. } => "i2c",
            Self::Spi { .. } => "spi",
            Self::Jtag { .. } => "jtag",
        }
    }

    /// The pins it uses, from pin 0 on, and what they are.
    fn roles(self) -> &'static [&'static str] {
        match self {
            Self::Untouched | Self::Uart(_) => &["TXD", "RXD", "RTS#", "CTS#", "DTR#", "DSR#", "DCD#", "RI#"],
            Self::Pins => &[],
            Self::I2c { .. } => &["SCL", "SDA", "SDA"],
            Self::Spi { .. } => &["SCK", "MOSI", "MISO", "CS"],
            Self::Jtag { .. } => &["TCK", "TDI", "TDO", "TMS"],
        }
    }
}

/// Why a command stopped: a broken link, or a refusal that leaves the link usable.
enum Stop {
    Link(Error),
    Refused(i32, String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Link(e)
    }
}

type Step<T> = std::result::Result<T, Stop>;

fn refused<T>(why: impl Into<String>) -> Step<T> {
    Err(Stop::Refused(-200, format!("Execution error; {}", why.into())))
}

fn conflict<T>(why: impl Into<String>) -> Step<T> {
    Err(Stop::Refused(-221, format!("Settings conflict; {}", why.into())))
}

/// The clock divider for at most `khz` from a clock of `base` kHz, and the clock it gives.
fn divider(base: u32, khz: u32) -> (u16, u32) {
    let d = base.div_ceil(khz);
    ((d - 1) as u16, base / d)
}

/// The command that clocks up to seven TMS bits, the lowest first, with TDI high.
fn tms(bits: u8, count: u8) -> [u8; 3] {
    [0x4B, count - 1, bits | 0x80]
}

struct Channel {
    port: Box<dyn FtdiPort>,
    letter: char,
    patience: Duration,
    mode: Mode,
    /// Whether the MPSSE is running, in any mode that uses it.
    engine: bool,
    /// Levels and directions (1 drives) of the pins driven one by one.
    pins: (u8, u8),
    /// Those of the bus in use.
    bus: (u8, u8),
}

impl Channel {
    fn has_engine(&self) -> bool {
        matches!(self.letter, 'A' | 'B')
    }

    fn need_engine(&self) -> Step<()> {
        if self.has_engine() {
            return Ok(());
        }
        conflict(format!(
            "channel {} has only a UART and pins; I2C, SPI, JTAG and the self-test are on channels A and B",
            self.letter
        ))
    }

    /// Send MPSSE commands and read the `expect` bytes they produce.
    fn mpsse(&mut self, commands: &[u8], expect: usize) -> Result<Vec<u8>> {
        if expect == 0 {
            self.port.write(commands)?;
            return Ok(Vec::new());
        }
        // 0x87: send the answer at once.
        self.port.write(&[commands, &[0x87]].concat())?;
        let got = self.port.read(expect, self.patience)?;
        if got.len() < expect {
            return Err(Error::Transport(format!(
                "the FT4232H answered {} of {expect} bytes; reconnect it",
                got.len()
            )));
        }
        Ok(got)
    }

    fn bus_mask(&self) -> u8 {
        match self.mode {
            Mode::I2c { .. } => SCL | SDA | SDA_IN,
            Mode::Spi { .. } | Mode::Jtag { .. } => 0x0F,
            _ => 0,
        }
    }

    /// The command that puts these levels and directions on the bus pins, and
    /// leaves the pins driven one by one as they are.
    fn low(&self, value: u8, direction: u8) -> [u8; 3] {
        let bus = self.bus_mask();
        [
            0x80,
            (value & bus) | (self.pins.0 & !bus),
            (direction & bus) | (self.pins.1 & !bus),
        ]
    }

    /// Put the pins as `bus` and `pins` say.
    fn apply(&mut self) -> Result<()> {
        if self.engine {
            let [set, value, direction] = self.low(self.bus.0, self.bus.1);
            // Read back, so the change is made when this returns.
            return self.mpsse(&[set, value, direction, 0x81], 1).map(drop);
        }
        // The level first, while the pin is still as it was, then the direction.
        self.port.write(&[self.pins.0])?;
        std::thread::sleep(Duration::from_millis(5));
        self.port.set_mode(BitMode::Bitbang, self.pins.1)?;
        self.port.write(&[self.pins.0])?;
        std::thread::sleep(Duration::from_millis(5));
        self.port.purge()
    }

    /// Start the MPSSE, or bit-bang mode on C and D, with every pin an input.
    fn start_engine(&mut self) -> Result<()> {
        if self.engine {
            return Ok(());
        }
        self.pins = (0, 0);
        self.bus = (0, 0);
        self.port.set_mode(BitMode::Uart, 0)?;
        self.port.purge()?;
        if !self.has_engine() {
            self.port.set_line(Line {
                baud: 9600,
                data_bits: 8,
                parity: Parity::None,
                two_stop_bits: false,
            })?;
            return self.port.set_mode(BitMode::Bitbang, 0);
        }
        self.port.set_mode(BitMode::Mpsse, 0)?;
        std::thread::sleep(Duration::from_millis(20));
        // A command it does not have is answered with 0xFA and the command.
        self.port.write(&[0xAA, 0x87])?;
        let answer = self.port.read(2, self.patience)?;
        if answer != [0xFA, 0xAA] {
            return Err(Error::Protocol(format!(
                "the FT4232H's MPSSE did not start (it answered {:?})",
                hex(&answer)
            )));
        }
        self.engine = true;
        // Every pin an input, no loopback, no adaptive clock.
        self.mpsse(&[0x80, 0, 0, 0x85, 0x97], 0).map(drop)
    }

    /// Change to a mode of the MPSSE. Pins driven one by one stay so unless the bus needs them.
    fn begin(&mut self, mode: Mode, bus: (u8, u8), clock: u16, three_phase: bool) -> Step<()> {
        self.need_engine()?;
        self.start_engine()?;
        self.mode = mode;
        self.bus = bus;
        let mask = self.bus_mask();
        self.pins.0 &= !mask;
        self.pins.1 &= !mask;
        let [low, high] = clock.to_le_bytes();
        let phases = if three_phase { 0x8C } else { 0x8D };
        // 0x8A: from the 60 MHz clock.
        self.mpsse(&[0x8A, phases, 0x86, low, high], 0)?;
        self.apply()?;
        Ok(())
    }

    fn levels(&mut self) -> Result<u8> {
        if self.engine {
            Ok(self.mpsse(&[0x81], 1)?[0])
        } else {
            self.port.pins()
        }
    }

    fn status(&mut self) -> Result<Value> {
        let levels = self.levels()?;
        let bus = self.bus_mask();
        let roles = self.mode.roles();
        let driven = match self.mode {
            // The UART drives TXD, RTS# and DTR#.
            Mode::Untouched | Mode::Uart(_) => 0b1_0101,
            _ => (self.pins.1 & !bus) | (self.bus.1 & bus),
        };
        let pins: Vec<Value> = (0..8)
            .map(|n| {
                let mut pin = json!({
                    "pin": n,
                    "high": levels >> n & 1 == 1,
                    "output": driven >> n & 1 == 1,
                });
                if let Some(role) = roles.get(n) {
                    pin["role"] = json!(role);
                }
                pin
            })
            .collect();
        let mut out = json!({"channel": self.letter.to_string(), "mode": self.mode.name(), "pins": pins});
        match self.mode {
            Mode::I2c { khz } | Mode::Jtag { khz } => out["clock_khz"] = json!(khz),
            Mode::Spi { khz, mode } => {
                out["clock_khz"] = json!(khz);
                out["spi_mode"] = json!(mode);
            }
            Mode::Uart(line) => out["baud"] = json!(line.baud),
            Mode::Untouched | Mode::Pins => {}
        }
        Ok(out)
    }

    fn self_test(&mut self) -> Step<Value> {
        self.need_engine()?;
        if !matches!(self.mode, Mode::Untouched | Mode::Pins) {
            return conflict(format!(
                "the channel is in {} mode; run system.safe_state first",
                self.mode.name()
            ));
        }
        if self.pins.1 & 0x0F != 0 {
            return conflict("one of pins 0 to 3 is an output; run system.safe_state first");
        }
        self.start_engine()?;
        self.mode = Mode::Pins;
        let pattern: Vec<u8> = (0..=255).collect();
        // Loopback on, 1 MHz, send and receive 256 bytes, loopback off.
        let mut commands = vec![0x84, 0x8A, 0x8D, 0x86, 29, 0, 0x31, 255, 0];
        commands.extend(&pattern);
        commands.push(0x85);
        let got = self.mpsse(&commands, pattern.len())?;
        // The clock and data pins were inputs all along; put their levels back.
        self.apply()?;
        let wrong = got.iter().zip(&pattern).filter(|(a, b)| a != b).count();
        if wrong > 0 {
            return refused(format!(
                "{wrong} of 256 bytes came back wrong through the internal loopback"
            ));
        }
        Ok(json!({"passed": true, "bytes": 256}))
    }

    fn pin(&mut self, pin: u8, drive: Option<bool>) -> Step<()> {
        let bit = 1 << pin;
        if let Mode::Uart(_) = self.mode {
            return conflict("the UART uses the pins; run system.safe_state first");
        }
        if self.bus_mask() & bit != 0 {
            return conflict(format!(
                "pin {pin} is {} in {} mode",
                self.mode.roles()[usize::from(pin)],
                self.mode.name()
            ));
        }
        if self.mode == Mode::Untouched {
            self.start_engine()?;
            self.mode = Mode::Pins;
        }
        self.pins.0 &= !bit;
        self.pins.1 &= !bit;
        if let Some(high) = drive {
            self.pins.0 |= if high { bit } else { 0 };
            self.pins.1 |= bit;
        }
        self.apply()?;
        Ok(())
    }

    fn safe(&mut self) -> Result<()> {
        self.start_engine()?;
        self.mode = Mode::Pins;
        self.pins = (0, 0);
        self.bus = (0, 0);
        self.apply()
    }

    // I2C. Both lines are released while the bus is idle. SDA is driven low, or
    // by the engine inside a byte; SCL is driven while the bus is held.

    fn i2c_khz(&self) -> Step<u32> {
        match self.mode {
            Mode::I2c { khz } => Ok(khz),
            _ => conflict("the channel is not in I2C mode; call i2c.begin first"),
        }
    }

    /// `low` repeated for half a clock, at about 0.1 us each.
    fn hold(&self, out: &mut Vec<u8>, value: u8, direction: u8, khz: u32) {
        let set = self.low(value, direction);
        for _ in 0..(5000 / khz).clamp(5, 500) {
            out.extend_from_slice(&set);
        }
    }

    fn i2c_start(&mut self, khz: u32) -> Step<()> {
        let lines = self.levels()?;
        if lines & (SCL | SDA | SDA_IN) != SCL | SDA | SDA_IN {
            return refused(format!(
                "the idle I2C lines are not high (SCL {}, SDA {} and {}); check the pull-ups, the power \
                 of the target and the wiring",
                lines & 1,
                lines >> 1 & 1,
                lines >> 2 & 1
            ));
        }
        let mut c = Vec::new();
        self.hold(&mut c, SCL, SCL, khz);
        self.hold(&mut c, SCL, SCL | SDA, khz);
        self.hold(&mut c, 0, SCL | SDA, khz);
        c.push(0x81);
        let lines = self.mpsse(&c, 1)?[0];
        if lines & SDA_IN != 0 {
            self.i2c_stop(khz)?;
            return refused("SDA does not reach pin 2; join pins 1 and 2 of the channel to SDA");
        }
        Ok(())
    }

    fn i2c_restart(&self, out: &mut Vec<u8>, khz: u32) {
        self.hold(out, 0, SCL, khz);
        self.hold(out, SCL, SCL, khz);
        self.hold(out, SCL, SCL | SDA, khz);
        self.hold(out, 0, SCL | SDA, khz);
    }

    fn i2c_stop(&mut self, khz: u32) -> Result<()> {
        let mut c = Vec::new();
        self.hold(&mut c, 0, SCL | SDA, khz);
        self.hold(&mut c, SCL, SCL | SDA, khz);
        self.hold(&mut c, SCL, SCL, khz);
        self.hold(&mut c, 0, 0, khz);
        c.push(0x81);
        self.mpsse(&c, 1).map(drop)
    }

    /// Send `before` and one byte; true if it was acknowledged.
    fn i2c_byte(&mut self, mut before: Vec<u8>, byte: u8) -> Result<bool> {
        before.extend(self.low(0, SCL | SDA));
        // Eight bits out on the falling edge, then SDA released and one bit in.
        before.extend([0x11, 0, 0, byte]);
        before.extend(self.low(0, SCL));
        before.extend([0x22, 0]);
        Ok(self.mpsse(&before, 1)?[0] & 1 == 0)
    }

    fn i2c_bytes_in(&mut self, count: usize) -> Result<Vec<u8>> {
        let mut data = Vec::with_capacity(count);
        while data.len() < count {
            let n = (count - data.len()).min(128);
            let mut c = Vec::new();
            for i in 0..n {
                c.extend(self.low(0, SCL));
                c.extend([0x20, 0, 0]);
                if data.len() + i + 1 < count {
                    c.extend(self.low(0, SCL | SDA));
                    c.extend([0x13, 0, 0x00]);
                } else {
                    // The last byte is not acknowledged: SDA stays released.
                    c.extend([0x13, 0, 0xFF]);
                }
                c.extend(self.low(0, SCL));
            }
            data.extend(self.mpsse(&c, n)?);
        }
        Ok(data)
    }

    /// START, address, `write`, and with `count` a repeated START and a read; STOP always.
    fn i2c(&mut self, address: u8, write: &[u8], count: usize) -> Step<Vec<u8>> {
        let khz = self.i2c_khz()?;
        self.i2c_start(khz)?;
        let done = self.i2c_body(khz, address, write, count);
        if !matches!(done, Err(Stop::Link(_))) {
            self.i2c_stop(khz)?;
        }
        done
    }

    fn i2c_body(&mut self, khz: u32, address: u8, write: &[u8], count: usize) -> Step<Vec<u8>> {
        let silent = || {
            refused(format!(
                "nothing acknowledged I2C address {address} (0x{address:02X})"
            ))
        };
        let mut before = Vec::new();
        if !write.is_empty() {
            if !self.i2c_byte(Vec::new(), address << 1)? {
                return silent();
            }
            for (i, &byte) in write.iter().enumerate() {
                if !self.i2c_byte(Vec::new(), byte)? {
                    return refused(format!(
                        "I2C address {address} did not acknowledge byte {} of {}; the ones before it were taken",
                        i + 1,
                        write.len()
                    ));
                }
            }
            if count == 0 {
                return Ok(Vec::new());
            }
            self.i2c_restart(&mut before, khz);
        }
        if !self.i2c_byte(before, address << 1 | 1)? {
            return silent();
        }
        Ok(self.i2c_bytes_in(count)?)
    }

    fn i2c_scan(&mut self) -> Step<Vec<u8>> {
        let khz = self.i2c_khz()?;
        let mut found = Vec::new();
        for address in 0x08..=0x77 {
            self.i2c_start(khz)?;
            if self.i2c_byte(Vec::new(), address << 1)? {
                found.push(address);
            }
            self.i2c_stop(khz)?;
        }
        Ok(found)
    }

    /// One selection: `data` out, and the bytes that came in meanwhile.
    fn spi(&mut self, data: &[u8]) -> Step<Vec<u8>> {
        let Mode::Spi { mode, .. } = self.mode else {
            return conflict("the channel is not in SPI mode; call spi.begin first");
        };
        // Mode 0 changes data on the falling edge and samples on the rising one;
        // mode 2 the other way round.
        let shift = if mode == 0 { 0x31 } else { 0x34 };
        let (idle, direction) = self.bus;
        let select = self.low(idle & !CS, direction);
        self.mpsse(&select, 0)?;
        let mut got = Vec::with_capacity(data.len());
        for chunk in data.chunks(CHUNK) {
            let [low, high] = ((chunk.len() - 1) as u16).to_le_bytes();
            let mut c = vec![shift, low, high];
            c.extend_from_slice(chunk);
            got.extend(self.mpsse(&c, chunk.len())?);
        }
        self.apply()?;
        Ok(got)
    }

    fn need_jtag(&self) -> Step<()> {
        match self.mode {
            Mode::Jtag { .. } => Ok(()),
            _ => conflict("the channel is not in JTAG mode; call jtag.begin first"),
        }
    }

    fn jtag_reset(&mut self) -> Step<()> {
        self.need_jtag()?;
        // Five ones reach Test-Logic-Reset from anywhere, a zero Run-Test/Idle.
        self.mpsse(&[&tms(0b01_1111, 6)[..], &[0x81]].concat(), 1)?;
        Ok(())
    }

    /// From Run-Test/Idle through Shift-IR or Shift-DR and back.
    fn jtag_shift(&mut self, instruction: bool, bits: usize, data: &[u8]) -> Step<Vec<u8>> {
        self.need_jtag()?;
        let enter = if instruction {
            tms(0b0011, 4)
        } else {
            tms(0b001, 3)
        };
        self.mpsse(&enter, 0)?;
        // The last bit leaves the Shift state, so it goes out with TMS.
        let (whole, rest) = ((bits - 1) / 8, (bits - 1) % 8);
        let mut got = Vec::with_capacity(data.len());
        for chunk in data[..whole].chunks(CHUNK) {
            let [low, high] = ((chunk.len() - 1) as u16).to_le_bytes();
            let mut c = vec![0x39, low, high];
            c.extend_from_slice(chunk);
            got.extend(self.mpsse(&c, chunk.len())?);
        }
        let last = data[whole];
        let mut c = Vec::new();
        if rest > 0 {
            c.extend([0x3B, rest as u8 - 1, last]);
        }
        c.extend([0x6B, 0, (last >> rest & 1) << 7 | 1]);
        c.extend(tms(0b01, 2));
        let tail = self.mpsse(&c, 1 + usize::from(rest > 0))?;
        // Bits come in from the top.
        let mut byte = (tail[tail.len() - 1] >> 7) << rest;
        if rest > 0 {
            byte |= tail[0] >> (8 - rest);
        }
        got.push(byte);
        Ok(got)
    }

    fn jtag_ids(&mut self) -> Step<Value> {
        self.jtag_reset()?;
        // After a reset each device has its IDCODE in place, or one 0 bit if it has none.
        let ones = vec![0xFF; 4 * (MAX_CHAIN + 1)];
        let got = self.jtag_shift(false, ones.len() * 8, &ones)?;
        let bit = |n: usize| got[n / 8] >> (n % 8) & 1;
        let (mut at, mut found) = (0, Vec::new());
        while at + 32 <= got.len() * 8 && found.len() <= MAX_CHAIN {
            if bit(at) == 0 {
                found.push(json!({"idcode": null}));
                at += 1;
                continue;
            }
            let id = (0..32).fold(0u32, |id, n| id | u32::from(bit(at + n)) << n);
            if id == u32::MAX {
                return Ok(Value::Array(found));
            }
            found.push(json!({
                "idcode": format!("0x{id:08X}"),
                "manufacturer": id >> 1 & 0x7FF,
                "part": id >> 12 & 0xFFFF,
                "version": id >> 28,
            }));
            at += 32;
        }
        refused(format!(
            "TDO does not show the end of a chain of up to {MAX_CHAIN} devices; it starts with {}",
            hex(&got[..8])
        ))
    }

    fn jtag_idle(&mut self, clocks: usize) -> Step<()> {
        self.need_jtag()?;
        let mut left = clocks;
        while left > 0 {
            let mut c = Vec::new();
            while left > 0 && c.len() < CHUNK {
                let n = left.min(7);
                c.extend(tms(0, n as u8));
                left -= n;
            }
            c.push(0x81);
            self.mpsse(&c, 1)?;
        }
        Ok(())
    }

    fn need_uart(&self) -> Step<()> {
        match self.mode {
            Mode::Uart(_) => Ok(()),
            _ => conflict("the channel is not in UART mode; call uart.begin first"),
        }
    }

    fn uart_begin(&mut self, line: Line) -> Result<()> {
        self.engine = false;
        self.pins = (0, 0);
        self.bus = (0, 0);
        self.port.set_mode(BitMode::Uart, 0)?;
        self.port.set_line(line)?;
        self.port.purge()?;
        self.mode = Mode::Uart(line);
        Ok(())
    }

    fn run(&mut self, command: Command) -> Step<Option<String>> {
        let answer = match command {
            Command::Model => json!("FT4232H"),
            Command::Serial => json!(self.port.serial()),
            Command::Status => self.status()?,
            Command::Test => self.self_test()?,
            Command::I2cScan => json!(self.i2c_scan()?),
            Command::I2cRead {
                address,
                write,
                count,
                register,
            } => {
                let data = self.i2c(address, &write, count)?;
                let mut out = json!({"address": address, "data": data, "hex": hex(&data)});
                if register {
                    out["register"] = json!(write[0]);
                } else if !write.is_empty() {
                    out["written"] = json!(hex(&write));
                }
                out
            }
            Command::SpiTransfer { data } => {
                let got = self.spi(&data)?;
                json!({"data": got, "hex": hex(&got)})
            }
            Command::SpiRead { mut data, count } => {
                let skip = data.len();
                data.resize(skip + count, 0);
                let got = self.spi(&data)?.split_off(skip);
                json!({"data": got, "hex": hex(&got)})
            }
            Command::JtagIds => self.jtag_ids()?,
            Command::JtagShift {
                instruction,
                bits,
                data,
            } => json!({"bits": bits, "hex": hex(&self.jtag_shift(instruction, bits, &data)?)}),
            Command::UartRead { count, wait } => {
                self.need_uart()?;
                let got = self.port.read(count, wait)?;
                json!({"count": got.len(), "hex": hex(&got), "text": String::from_utf8_lossy(&got)})
            }
            change => {
                self.change(change)?;
                return Ok(None);
            }
        };
        Ok(Some(match answer {
            Value::String(text) => text,
            other => other.to_string(),
        }))
    }

    /// The commands that have no answer.
    fn change(&mut self, command: Command) -> Step<()> {
        match command {
            Command::PinOut { pin, high } => self.pin(pin, Some(high))?,
            Command::PinIn { pin } => self.pin(pin, None)?,
            Command::Safe => self.safe()?,
            Command::I2cBegin { khz } => {
                // Three clock phases per bit: a bit takes half as long again.
                let (d, khz) = divider(20_000, khz);
                self.begin(Mode::I2c { khz }, (0, 0), d, true)?;
            }
            Command::I2cWrite { address, data } => drop(self.i2c(address, &data, 0)?),
            Command::SpiBegin { khz, mode } => {
                let (d, khz) = divider(30_000, khz);
                let idle = if mode == 0 { CS } else { CS | 1 };
                self.begin(Mode::Spi { khz, mode }, (idle, 0b1011), d, false)?;
            }
            Command::SpiWrite { data } => drop(self.spi(&data)?),
            Command::JtagBegin { khz } => {
                let (d, khz) = divider(30_000, khz);
                self.begin(Mode::Jtag { khz }, (CS, 0b1011), d, false)?;
                self.jtag_reset()?;
            }
            Command::JtagReset => self.jtag_reset()?,
            Command::JtagIdle { clocks } => self.jtag_idle(clocks)?,
            Command::UartBegin(line) => self.uart_begin(line)?,
            Command::UartWrite { data } => {
                self.need_uart()?;
                self.port.write(&data)?;
            }
            _ => unreachable!("answered by run"),
        }
        Ok(())
    }
}

pub struct Facade {
    /// Gone after a failed exchange: the engine's state is not known any more.
    channel: Option<Channel>,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Take an open channel, `A` to `D`. Nothing is changed.
    pub fn new(port: Box<dyn FtdiPort>, letter: char, patience: Duration) -> Self {
        Self {
            channel: Some(Channel {
                port,
                letter,
                patience,
                mode: Mode::Untouched,
                engine: false,
                pins: (0, 0),
                bus: (0, 0),
            }),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        }
    }

    /// Run on a thread that may block. If the caller is cancelled, the command
    /// ends by itself and the channel is closed.
    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        let mut channel = self
            .channel
            .take()
            .ok_or_else(|| Error::Transport("reconnect the FT4232H after a failed exchange".into()))?;
        let (channel, done) = tokio::task::spawn_blocking(move || {
            let done = channel.run(command);
            (channel, done)
        })
        .await
        .map_err(|e| Error::Transport(format!("FT4232H task failed: {e}")))?;
        let answer = match done {
            Err(Stop::Link(e)) => return Err(e),
            Err(Stop::Refused(code, why)) => {
                self.errors.push_back((code, why));
                None
            }
            Ok(answer) => answer,
        };
        self.channel = Some(channel);
        Ok(answer)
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
        if !self.responses.is_empty() {
            return Err(Error::Unsupported("expected one FT4232H query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        if let Some(answer) = self.run(command).await? {
            self.responses.push_back(answer);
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
        Err(Error::Unsupported("no FT4232H block access".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("JTAG:DR? 9 FF01"),
            Ok(Command::JtagShift {
                instruction: false,
                bits: 9,
                data: vec![0xFF, 1]
            })
        );
        assert_eq!(
            Command::parse("UART:BEGIN 115200 7E2"),
            Ok(Command::UartBegin(Line {
                baud: 115_200,
                data_bits: 7,
                parity: Parity::Even,
                two_stop_bits: true
            }))
        );
        for bad in [
            "PIN:OUT 8 ON",
            "PIN:OUT 1 HIGH",
            "I2C:BEGIN 2000",
            "I2C:WRITE 7 00",
            "I2C:READ? 80 0 0",
            "SPI:BEGIN 1000 1",
            "SPI:BEGIN 40000 0",
            "SPI:WRITE 0",
            "JTAG:DR? 9 FF",
            "JTAG:DR? 0 FF",
            "UART:BEGIN 115200 9N1",
            "UART:READ? 1 5000",
            "*IDN?",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn clocks_are_never_faster_than_asked_for() {
        assert_eq!(divider(30_000, 30_000), (0, 30_000));
        assert_eq!(divider(30_000, 1), (29_999, 1));
        assert_eq!(divider(20_000, 400), (49, 400));
        for khz in I2C_KHZ {
            assert!(divider(20_000, khz).1 <= khz);
        }
    }
}
