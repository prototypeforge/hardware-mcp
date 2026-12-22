//! A simulated TI CC Debugger with a CC2531 on its cable. The debug commands
//! are run one by one on a small 8051 that has the instructions a debugger
//! uses, RAM, the flash with its controller, and the DMA channel that feeds it.
//! As in the real chip, writing flash can only clear bits, a locked chip
//! answers nothing but its status and an erase, and an erase is only taken
//! first after a reset.
use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::ccdebugger::*;
use hwmcp_transport::VendorUsb;

pub const CHIP: u16 = 0x2531;
const FLASH: usize = 256 * 1024;

struct Target {
    locked: bool,
    halted: bool,
    /// No other command came since the reset.
    fresh: bool,
    /// Polls of the status until an erase is done.
    erasing: u8,
    a: u8,
    pointer: u16,
    sfr: [u8; 256],
    ram: Vec<u8>,
    flash: Vec<u8>,
    flash_address: [u8; 2],
    dma_config: [u8; 2],
    bank: u8,
    armed: bool,
}

struct Debugger {
    target: Option<Target>,
    kept: [u8; 16],
    handed: Vec<u8>,
    out: VecDeque<Vec<u8>>,
}

fn connect_to(target: Option<Target>) -> Box<dyn VendorUsb> {
    Box::new(Debugger {
        target,
        kept: [0; 16],
        handed: Vec::new(),
        out: VecDeque::new(),
    })
}

/// A debugger with a chip whose flash holds a counting pattern.
pub fn connect() -> Box<dyn VendorUsb> {
    connect_to(Some(Target::new(false)))
}

/// One whose chip is locked against debugging.
pub fn connect_locked() -> Box<dyn VendorUsb> {
    connect_to(Some(Target::new(true)))
}

/// One with nothing on its cable.
pub fn connect_empty() -> Box<dyn VendorUsb> {
    connect_to(None)
}

impl Target {
    fn new(locked: bool) -> Self {
        Self {
            locked,
            halted: false,
            fresh: false,
            erasing: 0,
            a: 0x5A,
            pointer: 0x1234,
            sfr: [0; 256],
            ram: vec![0; 0x2000],
            flash: (0..FLASH).map(|i| (i ^ (i >> 8)) as u8).collect(),
            flash_address: [0; 2],
            dma_config: [0; 2],
            bank: 0,
            armed: false,
        }
    }

    fn status(&mut self) -> u8 {
        let busy = self.erasing > 0;
        self.erasing = self.erasing.saturating_sub(1);
        0x02 | if busy { ERASE_BUSY } else { 0 }
            | if self.halted { CPU_HALTED } else { 0 }
            | if self.locked { LOCKED } else { 0 }
    }

    fn load(&self, address: u16) -> u8 {
        let at = usize::from(address);
        match address {
            0..0x2000 => self.ram[at],
            REVISION => 0x24,
            CHIP_INFO => 0x48,
            BANK_SELECT => self.bank,
            BANK.. => self.flash[usize::from(self.bank & 7) * 0x8000 + at - 0x8000],
            _ => 0,
        }
    }

    fn store(&mut self, address: u16, value: u8) {
        match address {
            0..0x2000 => self.ram[usize::from(address)] = value,
            0x6271 | 0x6272 => self.flash_address[usize::from(address - FLASH_ADDRESS)] = value,
            0x70D4 | 0x70D5 => self.dma_config[usize::from(address - DMA0_CONFIG)] = value,
            BANK_SELECT => self.bank = value,
            DMA_ARM => self.armed = value & 1 != 0,
            FLASH_CONTROL => self.flash_run(value),
            _ => {}
        }
    }

    fn flash_run(&mut self, what: u8) {
        let at = usize::from(u16::from_le_bytes(self.flash_address)) * 4;
        if what & FLASH_ERASE != 0 {
            let page = at / 2048 * 2048;
            self.flash[page..page + 2048].fill(0xFF);
        } else if what == FLASH_WRITE && self.armed {
            let d = usize::from(u16::from_le_bytes(self.dma_config));
            let word = |i: usize| usize::from(u16::from_be_bytes([self.ram[d + i], self.ram[d + i + 1]]));
            let (source, destination, count) = (word(0), word(2), word(4));
            if destination == usize::from(FLASH_DATA) && self.ram[d + 6] == 18 {
                for i in 0..count {
                    // Writing can only clear bits.
                    self.flash[at + i] &= self.ram[source + i];
                }
            }
            self.armed = false;
        }
    }

    /// Run one instruction; the chip returns its accumulator.
    fn instruction(&mut self, code: &[u8]) -> u8 {
        match *code {
            [0xE5, 0x82] => self.a = self.pointer as u8,
            [0xE5, 0x83] => self.a = (self.pointer >> 8) as u8,
            [0xE5, address] => self.a = self.sfr[usize::from(address)],
            [0x74, value] => self.a = value,
            [0x75, address, value] => self.sfr[usize::from(address)] = value,
            [0x90, high, low] => self.pointer = u16::from_be_bytes([high, low]),
            [0xE0] => self.a = self.load(self.pointer),
            [0xF0] => self.store(self.pointer, self.a),
            [0xA3] => self.pointer = self.pointer.wrapping_add(1),
            _ => {}
        }
        self.a
    }

    fn command(&mut self, command: &[u8]) -> u8 {
        let fresh = std::mem::take(&mut self.fresh);
        match command[0] {
            READ_STATUS => {
                self.fresh = fresh;
                return self.status();
            }
            CHIP_ERASE if fresh => {
                self.flash.fill(0xFF);
                self.locked = false;
                self.erasing = 2;
            }
            _ if self.locked => {}
            HALT => self.halted = true,
            RESUME => self.halted = false,
            // 0x54 with the number of bytes of the instruction in its lowest bits.
            0x55..=0x57 if self.halted => return self.instruction(&command[1..]),
            _ => {}
        }
        self.status()
    }
}

impl Debugger {
    /// Take the debug commands apart by the byte in front of each.
    fn execute(&mut self, mut stream: &[u8]) {
        while let Some((&lead, rest)) = stream.split_first() {
            // How many bytes follow, and how many kept ones are added.
            let (length, added) = match lead >> 4 {
                0x1 => (1, 0),
                0x4 | 0x5 => (2, 0),
                0x7 | 0x8 => (3, 0),
                0xB => (4, 0),
                0x9 => (2, 1),
                0xC => (3, 1),
                0xD => (2, 2),
                other => panic!("the debugger does not know {other:X}x"),
            };
            let mut command = rest[..length].to_vec();
            let place = usize::from(lead & 0x0F);
            for n in 0..added {
                command.push(self.kept[place + 2 * n]);
            }
            stream = &rest[length..];
            let Some(target) = &mut self.target else { continue };
            let result = target.command(&command);
            match lead {
                0x40 => self.kept[0] = result,
                0x70..=0x7E => self.kept[place] = result,
                0x4E => self.handed.push(result),
                0x1F | 0x4F => {
                    self.handed.push(result);
                    self.out.push_back(std::mem::take(&mut self.handed));
                }
                _ => {}
            }
        }
    }
}

#[async_trait]
impl VendorUsb for Debugger {
    async fn control_in(&mut self, request: u8, _: u16, _: u16, _: u16, _: Duration) -> Result<Vec<u8>> {
        if request != GET_STATE {
            return Err(Error::Protocol("the device refused the request".into()));
        }
        let [low, high] = if self.target.is_some() { CHIP } else { 0 }.to_le_bytes();
        Ok(vec![low, high, 0xCC, 0x05, 0x44, 0x00, 0x01, 0x00])
    }

    async fn control_out(&mut self, request: u8, _: u16, index: u16, _: Duration) -> Result<()> {
        match (request, &mut self.target) {
            (PREPARE, _) | (RESET, None) => {}
            (RESET, Some(target)) => {
                target.halted = index == 1 && !target.locked;
                target.fresh = true;
                target.bank = 0;
            }
            _ => return Err(Error::Protocol("the device refused the request".into())),
        }
        Ok(())
    }

    async fn control_write(&mut self, request: u8, _: u16, _: u16, data: &[u8], _: Duration) -> Result<()> {
        if request == SET_CHIP_INFO && data.len() == 48 && data.starts_with(b"CC2531") {
            return Ok(());
        }
        Err(Error::Protocol("the device refused the request".into()))
    }

    async fn bulk_out(&mut self, data: &[u8], _: Duration) -> Result<()> {
        self.execute(data);
        Ok(())
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.out
            .pop_front()
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    fn release(&self) -> u16 {
        0x0100
    }
}

#[cfg(test)]
mod tests {
    use hwmcp_transport::Transport;

    use super::*;

    async fn error(f: &mut Facade) -> Option<String> {
        f.write_message(b"SYST:ERR?").await.unwrap();
        let text = String::from_utf8(f.read_message(Duration::ZERO).await.unwrap()).unwrap();
        (!text.starts_with("0,")).then_some(text)
    }

    async fn send(f: &mut Facade, message: &str) -> Option<String> {
        f.write_message(message.as_bytes()).await.unwrap();
        error(f).await
    }

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes()).await.unwrap();
        match f.read_message(Duration::ZERO).await {
            Ok(answer) => String::from_utf8(answer).unwrap(),
            Err(_) => panic!("{message}: {:?}", error(f).await),
        }
    }

    #[tokio::test]
    async fn connects_reads_and_leaves_the_registers_as_they_were() {
        let mut f = Facade::connect(connect()).await.unwrap();
        assert_eq!(ask(&mut f, "FW?").await, "05CC.0044");
        assert!(ask(&mut f, "STATUS?").await.contains("\"chip\":\"CC2531\""));
        let early = send(&mut f, "MEM:READ? 0 1").await.unwrap();
        assert!(early.contains("target.connect"), "{early}");
        assert_eq!(send(&mut f, "CONNECT").await, None);
        let target = ask(&mut f, "TARGET?").await;
        assert!(
            target.contains("\"flash_bytes\":262144") && target.contains("\"revision\":\"24\""),
            "{target}"
        );
        // Across a packet and across two runs of instructions.
        let data: String = (0..200).map(|i| format!("{i:02X}")).collect();
        assert_eq!(send(&mut f, &format!("MEM:WRITE 256 {data}")).await, None);
        assert!(ask(&mut f, "MEM:READ? 256 200").await.contains(&data));
        // Across two banks: 0x7FFE ^ 0x7F and so on.
        assert!(ask(&mut f, "FLASH:READ? 32766 4").await.contains("81808081"));
        assert_eq!(send(&mut f, "RESUME").await, None);
        assert!(send(&mut f, "MEM:READ? 0 1")
            .await
            .unwrap()
            .contains("target.halt"));
        assert_eq!(send(&mut f, "HALT").await, None);
        assert_eq!(send(&mut f, "STEP").await, None);
        f.shut_down().await.unwrap();
    }

    #[test]
    fn an_access_puts_back_what_it_used() {
        let mut d = Debugger {
            target: Some(Target::new(false)),
            kept: [0; 16],
            handed: Vec::new(),
            out: VecDeque::new(),
        };
        let target = d.target.as_mut().unwrap();
        target.halted = true;
        target.sfr[0x92] = 1;
        // What the adapter sends to read one byte at 0x0010.
        d.execute(&[
            0x40, 0x55, 0x00, 0x72, 0x56, 0xE5, 0x92, 0xBE, 0x57, 0x75, 0x92, 0x00, 0x74, 0x56, 0xE5, 0x83,
            0x76, 0x56, 0xE5, 0x82, 0xBE, 0x57, 0x90, 0x00, 0x10, 0x4F, 0x55, 0xE0, 0x5E, 0x55, 0xA3, 0xD4,
            0x57, 0x90, 0xC2, 0x57, 0x75, 0x92, 0x90, 0x56, 0x74,
        ]);
        let target = d.target.unwrap();
        assert_eq!((target.a, target.pointer, target.sfr[0x92]), (0x5A, 0x1234, 1));
        assert_eq!(d.out, [vec![0]]);
    }

    #[tokio::test]
    async fn flash_is_only_written_where_it_is_erased() {
        let mut f = Facade::connect(connect()).await.unwrap();
        send(&mut f, "CONNECT").await;
        let data = "DEADBEEF".repeat(256);
        let write = format!("FLASH:WRITE 34816 {data}");
        let refused = send(&mut f, &write).await.unwrap();
        assert!(refused.contains("nothing was written"), "{refused}");
        assert_eq!(send(&mut f, "FLASH:ERASE 17").await, None);
        assert_eq!(send(&mut f, &write).await, None);
        assert!(ask(&mut f, "FLASH:READ? 34816 1024").await.contains(&data));
        // The page before it and the rest of its own are as they were.
        assert!(!ask(&mut f, "FLASH:READ? 34812 4").await.contains("FFFFFFFF"));
        assert!(ask(&mut f, "FLASH:READ? 35840 4").await.contains("FFFFFFFF"));
        assert!(send(&mut f, "FLASH:ERASE 127").await.is_none());
    }

    #[tokio::test]
    async fn a_locked_chip_can_only_be_erased() {
        let mut f = Facade::connect(connect_locked()).await.unwrap();
        assert_eq!(send(&mut f, "CONNECT").await, None);
        assert!(ask(&mut f, "TARGET?").await.contains("\"locked\":true"));
        for command in ["MEM:READ? 0 1", "FLASH:READ? 0 1", "HALT"] {
            assert!(
                send(&mut f, command).await.unwrap().contains("locked"),
                "{command}"
            );
        }
        assert_eq!(send(&mut f, "CHIP:ERASE").await, None);
        assert!(ask(&mut f, "TARGET?").await.contains("\"locked\":false"));
        assert!(ask(&mut f, "FLASH:READ? 0 4").await.contains("FFFFFFFF"));
    }

    #[tokio::test]
    async fn a_debugger_without_a_chip_says_so() {
        let mut f = Facade::connect(connect_empty()).await.unwrap();
        assert!(ask(&mut f, "STATUS?").await.contains("\"chip\":null"));
        assert!(send(&mut f, "CONNECT").await.unwrap().contains("sees no chip"));
    }
}
