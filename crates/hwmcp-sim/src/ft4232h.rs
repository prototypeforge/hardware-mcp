//! A simulated FT4232H channel, down to the levels of its pins. All of them have
//! pull-ups. Wired to it, and told apart by what each reacts to:
//!
//! - pins 1 and 2 joined, which makes an SPI loopback and one I2C data line;
//! - an I2C memory of 256 bytes at [`MEMORY`], its first byte the index;
//! - a JTAG device with IDCODE [`IDCODE`], which drives pin 2 while it shifts;
//! - TXD wired to RXD.
//!
//! Commands of the engine that it does not know are answered with 0xFA, like
//! the real one's.
use std::collections::VecDeque;
use std::time::Duration;

use hwmcp_core::{Error, Result};
use hwmcp_transport::ftdi::{BitMode, FtdiPort, Line};

pub const MEMORY: u8 = 0x50;
pub const IDCODE: u32 = 0x1234_5A5B;
pub const SERIAL: &str = "SIM";

/// The I2C memory, driven by the edges on its two lines.
struct Memory {
    scl: bool,
    sda: bool,
    /// It pulls SDA low.
    low: bool,
    state: Bus,
    /// Clock pulses of the current byte, 1 to 9.
    clocks: u8,
    shift: u8,
    acknowledged: bool,
    index: u8,
    bytes: [u8; 256],
}

#[derive(Clone, Copy, PartialEq)]
enum Bus {
    Idle,
    Address,
    Index,
    Write,
    Read,
}

impl Memory {
    fn new() -> Self {
        Self {
            scl: true,
            sda: true,
            low: false,
            state: Bus::Idle,
            clocks: 0,
            shift: 0,
            acknowledged: false,
            index: 0,
            bytes: std::array::from_fn(|i| i as u8),
        }
    }

    fn lines(&mut self, scl: bool, master_sda: bool) {
        let sda = master_sda && !self.low;
        if self.scl && scl && sda != self.sda {
            self.low = false;
            self.clocks = 0;
            self.state = if sda { Bus::Idle } else { Bus::Address };
        } else if !self.scl && scl {
            self.rise(sda);
        } else if self.scl && !scl {
            self.fall();
        }
        self.scl = scl;
        self.sda = master_sda && !self.low;
    }

    fn rise(&mut self, sda: bool) {
        if self.state == Bus::Idle {
            return;
        }
        self.clocks += 1;
        if self.clocks == 9 {
            self.acknowledged = !sda;
        } else {
            self.shift = self.shift << 1 | u8::from(sda);
        }
    }

    fn fall(&mut self) {
        match (self.state, self.clocks) {
            (Bus::Idle, _) => self.low = false,
            // The byte to send goes out from the top; then the master acknowledges.
            (Bus::Read, n @ 1..=7) => self.low = self.bytes[usize::from(self.index)] >> (7 - n) & 1 == 0,
            (Bus::Read, 8) => {
                self.low = false;
                self.index = self.index.wrapping_add(1);
            }
            (Bus::Read, 9) => {
                self.clocks = 0;
                if self.acknowledged {
                    self.low = self.bytes[usize::from(self.index)] >> 7 == 0;
                } else {
                    self.state = Bus::Idle;
                }
            }
            (state, 8) => {
                self.low = true;
                self.state = match state {
                    Bus::Address if self.shift >> 1 != MEMORY => {
                        self.low = false;
                        Bus::Idle
                    }
                    Bus::Address if self.shift & 1 == 1 => Bus::Read,
                    Bus::Address => Bus::Index,
                    Bus::Index => {
                        self.index = self.shift;
                        Bus::Write
                    }
                    other => {
                        self.bytes[usize::from(self.index)] = self.shift;
                        self.index = self.index.wrapping_add(1);
                        other
                    }
                };
                if self.state == Bus::Read {
                    // The ninth clock is this device's own acknowledgement.
                    self.acknowledged = true;
                    self.clocks = 8;
                }
            }
            (_, 9) => {
                self.low = false;
                self.clocks = 0;
            }
            _ => {}
        }
    }
}

/// The states of a JTAG controller, by their number in `NEXT`.
const RESET: usize = 0;
const CAPTURE_DR: usize = 3;
const SHIFT_DR: usize = 4;
const CAPTURE_IR: usize = 10;
const SHIFT_IR: usize = 11;
const UPDATE_IR: usize = 15;
/// Where TMS 0 and TMS 1 lead: Reset, Idle, Select, Capture, Shift, Exit1,
/// Pause, Exit2 and Update of DR, then the same seven of IR.
const NEXT: [[usize; 2]; 16] = [
    [1, 0],
    [1, 2],
    [3, 9],
    [4, 5],
    [4, 5],
    [6, 8],
    [6, 7],
    [4, 8],
    [1, 2],
    [10, 0],
    [11, 12],
    [11, 12],
    [13, 15],
    [13, 14],
    [11, 15],
    [1, 2],
];
/// Instructions of four bits: IDCODE, and anything else is BYPASS.
const IDCODE_INSTRUCTION: u32 = 0b1110;

struct Tap {
    state: usize,
    instruction: u32,
    shift: u32,
}

impl Tap {
    fn tdo(&self) -> Option<bool> {
        matches!(self.state, SHIFT_DR | SHIFT_IR).then_some(self.shift & 1 == 1)
    }

    fn clock(&mut self, tms: bool, tdi: bool) {
        let identified = self.instruction == IDCODE_INSTRUCTION;
        let into = |shift: u32, bits: u32| shift >> 1 | u32::from(tdi) << (bits - 1);
        match self.state {
            CAPTURE_DR => self.shift = if identified { IDCODE } else { 0 },
            SHIFT_DR => self.shift = into(self.shift, if identified { 32 } else { 1 }),
            CAPTURE_IR => self.shift = 0b0001,
            SHIFT_IR => self.shift = into(self.shift, 4),
            _ => {}
        }
        self.state = NEXT[self.state][usize::from(tms)];
        match self.state {
            RESET => self.instruction = IDCODE_INSTRUCTION,
            UPDATE_IR => self.instruction = self.shift,
            _ => {}
        }
    }
}

struct Chip {
    engine: bool,
    mode: BitMode,
    value: u8,
    direction: u8,
    loopback: bool,
    pending: Vec<u8>,
    out: VecDeque<u8>,
    memory: Memory,
    tap: Tap,
}

/// Channel `letter`; A and B have the engine.
pub fn connect(letter: char) -> Box<dyn FtdiPort> {
    Box::new(Chip {
        engine: matches!(letter, 'A' | 'B'),
        mode: BitMode::Uart,
        value: 0,
        direction: 0,
        loopback: false,
        pending: Vec::new(),
        out: VecDeque::new(),
        memory: Memory::new(),
        tap: Tap {
            state: RESET,
            instruction: IDCODE_INSTRUCTION,
            shift: 0,
        },
    })
}

impl Chip {
    fn driven(&self, pin: u8) -> bool {
        self.direction >> pin & 1 == 0 || self.value >> pin & 1 == 1
    }

    fn levels(&self) -> u8 {
        let joined = self.driven(1) && self.driven(2) && !self.memory.low;
        let sda = if joined { 0b110 } else { 0 };
        let mut levels = (!self.direction | self.value) & !0b110 | sda;
        if let Some(tdo) = self.tap.tdo() {
            levels = levels & !0b100 | u8::from(tdo) << 2;
        }
        levels
    }

    /// Tell the I2C memory what the lines are now.
    fn settle(&mut self) {
        if !self.loopback {
            let sda = self.driven(1) && self.driven(2);
            self.memory.lines(self.driven(0), sda);
        }
    }

    fn put(&mut self, pin: u8, high: bool) {
        self.value = self.value & !(1 << pin) | u8::from(high) << pin;
        self.settle();
    }

    /// One clock pulse; `data` goes on pin 1 before it. Gives what pin 2 was at its first edge.
    fn pulse(&mut self, data: Option<bool>) -> bool {
        if let Some(high) = data {
            self.put(1, high);
        }
        let idle = self.value & 1 == 1;
        let toggle = |chip: &mut Self, high: bool| {
            if high && !chip.loopback && chip.direction & 1 == 1 {
                chip.tap.clock(chip.driven(3), chip.driven(1));
            }
            chip.put(0, high);
        };
        // Sampled while the clock is at its middle, before a device moves on.
        let before = self.levels() >> 2 & 1 == 1;
        toggle(self, !idle);
        let seen = if self.loopback {
            self.value >> 1 & 1 == 1
        } else if self.tap.tdo().is_some() || self.levels() >> 2 & 1 != u8::from(before) {
            before
        } else {
            self.levels() >> 2 & 1 == 1
        };
        toggle(self, idle);
        seen
    }

    /// The length of the first command waiting, if all of it is here.
    fn complete(&self) -> Option<usize> {
        let p = &self.pending;
        let length = match *p.first()? {
            0x11 | 0x31 | 0x34 | 0x39 => 4 + usize::from(u16::from_le_bytes([*p.get(1)?, *p.get(2)?])),
            0x13 | 0x3B | 0x4B | 0x6B | 0x80 | 0x86 | 0x20 => 3,
            0x22 => 2,
            _ => 1,
        };
        (p.len() >= length).then_some(length)
    }

    fn execute(&mut self, command: &[u8]) {
        let bit = |byte: u8, n: u8, lsb: bool| byte >> (if lsb { n } else { 7 - n }) & 1 == 1;
        match command[0] {
            op @ (0x11 | 0x31 | 0x34 | 0x39) => {
                let lsb = op == 0x39;
                for &byte in &command[3..] {
                    let mut got = 0;
                    for n in 0..8 {
                        let seen = u8::from(self.pulse(Some(bit(byte, n, lsb))));
                        got = if lsb {
                            got >> 1 | seen << 7
                        } else {
                            got << 1 | seen
                        };
                    }
                    if op != 0x11 {
                        self.out.push_back(got);
                    }
                }
            }
            0x20 => {
                for _ in 0..=u16::from_le_bytes([command[1], command[2]]) {
                    let got = (0..8).fold(0, |got, _| got << 1 | u8::from(self.pulse(None)));
                    self.out.push_back(got);
                }
            }
            0x22 => {
                let got = (0..=command[1]).fold(0, |got, _| got << 1 | u8::from(self.pulse(None)));
                self.out.push_back(got);
            }
            0x13 => {
                for n in 0..=command[1] {
                    self.pulse(Some(bit(command[2], n, false)));
                }
            }
            0x3B => {
                let mut got = 0;
                for n in 0..=command[1] {
                    got = got >> 1 | u8::from(self.pulse(Some(bit(command[2], n, true)))) << 7;
                }
                self.out.push_back(got);
            }
            op @ (0x4B | 0x6B) => {
                let mut got = 0;
                self.put(1, command[2] >> 7 == 1);
                for n in 0..=command[1] {
                    self.put(3, command[2] >> n & 1 == 1);
                    got = got >> 1 | u8::from(self.pulse(None)) << 7;
                }
                if op == 0x6B {
                    self.out.push_back(got);
                }
            }
            0x80 => {
                // A clock driven by hand reaches the JTAG device too, but nobody does that here.
                self.value = command[1];
                self.direction = command[2];
                self.settle();
            }
            0x81 => self.out.push_back(self.levels()),
            0x84 => self.loopback = true,
            0x85 => self.loopback = false,
            0x86 | 0x87 | 0x8A | 0x8C | 0x8D | 0x97 => {}
            unknown => self.out.extend([0xFA, unknown]),
        }
    }
}

impl FtdiPort for Chip {
    fn serial(&self) -> String {
        SERIAL.into()
    }

    fn set_mode(&mut self, mode: BitMode, outputs: u8) -> Result<()> {
        if mode == BitMode::Mpsse && !self.engine {
            return Err(Error::Transport("this channel has no MPSSE".into()));
        }
        self.mode = mode;
        self.direction = outputs;
        self.pending.clear();
        Ok(())
    }

    fn pins(&mut self) -> Result<u8> {
        Ok(match self.mode {
            BitMode::Uart => 0xFF,
            _ => self.levels(),
        })
    }

    fn set_line(&mut self, _: Line) -> Result<()> {
        Ok(())
    }

    fn purge(&mut self) -> Result<()> {
        self.out.clear();
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        match self.mode {
            BitMode::Uart => self.out.extend(bytes),
            BitMode::Bitbang => {
                for &byte in bytes {
                    self.value = byte;
                    self.out.push_back(self.levels());
                }
            }
            BitMode::Mpsse => {
                self.pending.extend_from_slice(bytes);
                while let Some(length) = self.complete() {
                    let command: Vec<u8> = self.pending.drain(..length).collect();
                    self.execute(&command);
                }
            }
        }
        Ok(())
    }

    fn read(&mut self, count: usize, _: Duration) -> Result<Vec<u8>> {
        let n = count.min(self.out.len());
        Ok(self.out.drain(..n).collect())
    }
}

#[cfg(test)]
mod tests {
    use hwmcp_protocol::ft4232h::Facade;
    use hwmcp_transport::Transport;
    use serde_json::{json, Value};

    use super::*;

    const PATIENCE: Duration = Duration::from_millis(100);

    fn facade(letter: char) -> Facade {
        Facade::new(connect(letter), letter, PATIENCE)
    }

    /// Send a command; its refusal, if any.
    async fn send(f: &mut Facade, message: &str) -> std::result::Result<(), String> {
        f.write_message(message.as_bytes()).await.unwrap();
        f.write_message(b"SYST:ERR?").await.unwrap();
        let error = String::from_utf8(f.read_message(PATIENCE).await.unwrap()).unwrap();
        if error.starts_with("0,") {
            Ok(())
        } else {
            Err(error)
        }
    }

    async fn ask(f: &mut Facade, message: &str) -> Value {
        f.write_message(message.as_bytes()).await.unwrap();
        let Ok(answer) = f.read_message(PATIENCE).await else {
            f.write_message(b"SYST:ERR?").await.unwrap();
            let why = f.read_message(PATIENCE).await.unwrap();
            panic!("{message}: {}", String::from_utf8_lossy(&why));
        };
        serde_json::from_slice(&answer).unwrap()
    }

    #[tokio::test]
    async fn i2c_reaches_the_memory_and_nothing_else() {
        let mut f = facade('A');
        send(&mut f, "I2C:BEGIN 400").await.unwrap();
        assert_eq!(ask(&mut f, "I2C:SCAN?").await, json!([MEMORY]));
        assert_eq!(
            ask(&mut f, "I2C:READ? 80 165 3").await["data"],
            json!([165, 166, 167])
        );
        send(&mut f, "I2C:WRITE 80 10A55A").await.unwrap();
        assert_eq!(ask(&mut f, "I2C:TRANSFER? 80 0F 4").await["hex"], "0FA55A12");
        assert_eq!(ask(&mut f, "I2C:RECEIVE? 80 1").await["hex"], "13");
        // More than one exchange.
        let long = ask(&mut f, "I2C:READ? 80 32 200").await;
        assert_eq!(long["data"][199], 231);
        let refused = send(&mut f, "I2C:WRITE 41 00").await.unwrap_err();
        assert!(refused.contains("nothing acknowledged"), "{refused}");
        assert_eq!(ask(&mut f, "I2C:SCAN?").await, json!([MEMORY]));
    }

    #[tokio::test]
    async fn spi_loops_back_in_both_modes() {
        let mut f = facade('B');
        for mode in [0, 2] {
            send(&mut f, &format!("SPI:BEGIN 1000 {mode}")).await.unwrap();
            assert_eq!(ask(&mut f, "SPI:TRANSFER? 9F00A5FF").await["hex"], "9F00A5FF");
        }
        assert_eq!(ask(&mut f, "SPI:READ? 9F 3").await["hex"], "000000");
        let long = "5A".repeat(3000);
        assert_eq!(ask(&mut f, &format!("SPI:TRANSFER? {long}")).await["hex"], long);
        let status = ask(&mut f, "STATUS?").await;
        assert_eq!(status["mode"], "spi");
        assert_eq!(
            status["pins"][3],
            json!({"pin": 3, "high": true, "output": true, "role": "CS"})
        );
    }

    #[tokio::test]
    async fn jtag_finds_the_device_and_shifts_its_registers() {
        let mut f = facade('A');
        send(&mut f, "JTAG:BEGIN 1000").await.unwrap();
        let ids = ask(&mut f, "JTAG:IDS?").await;
        assert_eq!(ids.as_array().unwrap().len(), 1);
        assert_eq!(ids[0]["idcode"], "0x12345A5B");
        // BYPASS delays by one bit; loading it gives the capture value of the instruction register.
        assert_eq!(ask(&mut f, "JTAG:IR? 4 0F").await["hex"], "01");
        assert_eq!(ask(&mut f, "JTAG:DR? 12 A505").await["hex"], "4A0B");
        assert_eq!(ask(&mut f, "JTAG:DR? 1 01").await["hex"], "00");
        send(&mut f, "JTAG:IDLE 1000").await.unwrap();
        send(&mut f, "JTAG:RESET").await.unwrap();
        assert_eq!(ask(&mut f, "JTAG:DR? 32 00000000").await["hex"], "5B5A3412");
    }

    #[tokio::test]
    async fn pins_keep_their_level_beside_a_bus() {
        for letter in ['A', 'C'] {
            let mut f = facade(letter);
            assert_eq!(ask(&mut f, "STATUS?").await["mode"], "untouched");
            send(&mut f, "PIN:OUT 5 OFF").await.unwrap();
            let status = ask(&mut f, "STATUS?").await;
            assert_eq!(
                status["pins"][5],
                json!({"pin": 5, "high": false, "output": true})
            );
            assert_eq!(
                status["pins"][4],
                json!({"pin": 4, "high": true, "output": false})
            );
        }
        let mut f = facade('A');
        send(&mut f, "PIN:OUT 5 OFF").await.unwrap();
        send(&mut f, "I2C:BEGIN 100").await.unwrap();
        assert_eq!(ask(&mut f, "I2C:SCAN?").await, json!([MEMORY]));
        assert_eq!(ask(&mut f, "STATUS?").await["pins"][5]["high"], false);
        let refused = send(&mut f, "PIN:OUT 0 ON").await.unwrap_err();
        assert!(
            refused.starts_with("-221,") && refused.contains("SCL"),
            "{refused}"
        );
        send(&mut f, "SAFE").await.unwrap();
        let status = ask(&mut f, "STATUS?").await;
        assert!(status["pins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["output"] == false));
    }

    #[tokio::test]
    async fn an_i2c_line_held_low_is_reported() {
        let mut chip = connect('A');
        chip.set_mode(BitMode::Mpsse, 0).unwrap();
        let mut f = Facade::new(Box::new(Stuck(chip)), 'A', PATIENCE);
        send(&mut f, "I2C:BEGIN 100").await.unwrap();
        let refused = send(&mut f, "I2C:SCAN?").await.unwrap_err();
        assert!(refused.contains("SCL 0"), "{refused}");
    }

    /// A chip whose pin 0 is held low from outside.
    struct Stuck(Box<dyn FtdiPort>);

    impl FtdiPort for Stuck {
        fn serial(&self) -> String {
            self.0.serial()
        }
        fn set_mode(&mut self, mode: BitMode, outputs: u8) -> Result<()> {
            self.0.set_mode(mode, outputs)
        }
        fn pins(&mut self) -> Result<u8> {
            self.0.pins()
        }
        fn set_line(&mut self, line: Line) -> Result<()> {
            self.0.set_line(line)
        }
        fn purge(&mut self) -> Result<()> {
            self.0.purge()
        }
        fn write(&mut self, bytes: &[u8]) -> Result<()> {
            self.0.write(bytes)
        }
        fn read(&mut self, count: usize, patience: Duration) -> Result<Vec<u8>> {
            let mut got = self.0.read(count, patience)?;
            if let [levels] = got.as_mut_slice() {
                *levels &= !1;
            }
            Ok(got)
        }
    }

    #[tokio::test]
    async fn the_uart_and_the_self_test_and_what_c_does_not_have() {
        let mut f = facade('C');
        for query in ["TEST?", "I2C:SCAN?"] {
            assert!(send(&mut f, query).await.unwrap_err().starts_with("-221,"));
        }
        let refused = send(&mut f, "SPI:BEGIN 100 0").await.unwrap_err();
        assert!(refused.contains("channels A and B"), "{refused}");
        assert!(send(&mut f, "UART:WRITE 00").await.is_err());
        send(&mut f, "UART:BEGIN 115200 8N1").await.unwrap();
        send(&mut f, "UART:WRITE 6869").await.unwrap();
        assert_eq!(
            ask(&mut f, "UART:READ? 10 10").await,
            json!({"count": 2, "hex": "6869", "text": "hi"})
        );
        assert!(send(&mut f, "PIN:OUT 0 ON").await.is_err());
        let mut f = facade('A');
        assert_eq!(ask(&mut f, "TEST?").await, json!({"passed": true, "bytes": 256}));
        send(&mut f, "PIN:OUT 1 ON").await.unwrap();
        assert!(send(&mut f, "TEST?").await.is_err());
    }
}
