//! The TI CC Debugger, which programs and debugs TI's 8051 radio chips
//! (CC253x, CC254x, CC111x, CC251x), and a façade that lets it be driven with
//! text messages like every other instrument.
//!
//! The debugger takes a few vendor control requests, and a stream of debug
//! commands on bulk endpoint 0x04; what they return comes out of 0x84. Each
//! debug command, as TI's "Debug Interface Specification" (SWRA124) has it, is
//! preceded by a byte that tells the debugger how many bytes it has and what to
//! do with the byte the chip returns: drop it, keep it for later, or hand it to
//! the host. Memory is reached by making the halted chip run single 8051
//! instructions.
//!
//! TI does not document the USB side; its facts are those found out by the
//! cc-tool project. No code is taken from it.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?` | `CC Debugger`, and its firmware version and revision |
//! | `STATUS?` | the chip the debugger found and whether it is connected, as JSON |
//! | `CONNECT` | reset the chip into debug mode, halted |
//! | `RELEASE` | reset the chip and let it run |
//! | `TARGET?` | chip, sizes, revision and debug status, as JSON |
//! | `HALT`, `RESUME`, `STEP` | stop the chip, let it run, run one instruction |
//! | `MEM:READ? <address> <count>`, `MEM:WRITE <address> <hex>` | XDATA memory and registers |
//! | `FLASH:READ? <offset> <count>` | flash |
//! | `FLASH:ERASE <page>` | erase one page |
//! | `FLASH:WRITE <offset> <hex>` | write erased flash and verify it |
//! | `CHIP:ERASE` | erase all flash, which also removes the debug lock |
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{Transport, VendorUsb, VendorUsbId};
use serde_json::{json, Value};

pub const VENDOR: u16 = 0x0451;
pub const PRODUCT: u16 = 0x16A2;
/// Most bytes one command reads or writes.
pub const MAX_BYTES: usize = 1024;

const PATIENCE: Duration = Duration::from_millis(3000);
/// Size of the debugger's USB packets.
const PACKET: usize = 64;
/// Bytes read or written with one run of instructions.
const CHUNK: usize = 128;

// Control requests.
pub const GET_STATE: u8 = 0xC0;
pub const PREPARE: u8 = 0xC5;
pub const SET_CHIP_INFO: u8 = 0xC8;
pub const RESET: u8 = 0xC9;

// Debug commands of the chip.
pub const CHIP_ERASE: u8 = 0x14;
pub const WRITE_CONFIG: u8 = 0x1D;
pub const READ_STATUS: u8 = 0x34;
pub const HALT: u8 = 0x44;
pub const RESUME: u8 = 0x4C;
pub const STEP: u8 = 0x5C;

// Bits of the debug status.
pub const ERASE_BUSY: u8 = 0x80;
pub const CPU_HALTED: u8 = 0x20;
pub const LOCKED: u8 = 0x04;
const OSCILLATOR_STABLE: u8 = 0x02;

// Registers of the CC253x and CC254x in XDATA.
pub const REVISION: u16 = 0x6249;
pub const FLASH_CONTROL: u16 = 0x6270;
pub const FLASH_ADDRESS: u16 = 0x6271;
pub const FLASH_DATA: u16 = 0x6273;
pub const CHIP_INFO: u16 = 0x6276;
/// Which 32 KiB bank of the flash shows at `BANK`.
pub const BANK_SELECT: u16 = 0x70C7;
pub const DMA0_CONFIG: u16 = 0x70D4;
pub const DMA_ARM: u16 = 0x70D6;
pub const BANK: u16 = 0x8000;
const BANK_SIZE: usize = 0x8000;

const FLASH_BUSY: u8 = 0x80;
const FLASH_ABORT: u8 = 0x20;
pub const FLASH_WRITE: u8 = 0x06;
pub const FLASH_ERASE: u8 = 0x01;

/// The chips by the number the debugger reports.
const CHIPS: [(u16, &str); 12] = [
    (0x2530, "CC2530"),
    (0x2531, "CC2531"),
    (0x2533, "CC2533"),
    (0x2540, "CC2540"),
    (0x2541, "CC2541"),
    (0x2543, "CC2543"),
    (0x2544, "CC2544"),
    (0x2545, "CC2545"),
    (0x1110, "CC1110"),
    (0x1111, "CC1111"),
    (0x2510, "CC2510"),
    (0x2511, "CC2511"),
];

fn chip_name(id: u16) -> String {
    CHIPS
        .iter()
        .find(|c| c.0 == id)
        .map_or_else(|| format!("CC{id:04X}"), |c| c.1.into())
}

/// Whether the flash of this chip works the way this adapter knows.
fn is_known(id: u16) -> bool {
    matches!(id >> 4, 0x253 | 0x254)
}

pub fn usb_id(serial: Option<String>) -> VendorUsbId {
    VendorUsbId {
        ids: vec![(VENDOR, PRODUCT)],
        serial,
        interface: 0,
        alternate: 0,
        bulk_in: 0x84,
        bulk_out: Some(0x04),
        packet: PACKET,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Model,
    Firmware,
    Status,
    Connect,
    Release,
    Target,
    Halt,
    Resume,
    Step,
    Read { address: u16, count: usize },
    Write { address: u16, data: Vec<u8> },
    FlashRead { offset: usize, count: usize },
    PageErase { page: usize },
    FlashWrite { offset: usize, data: Vec<u8> },
    ChipErase,
}

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let number = |s: &str, range: RangeInclusive<usize>, what: &str| {
            s.parse::<usize>()
                .ok()
                .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
                .filter(|n| range.contains(n))
                .ok_or_else(|| {
                    format!(
                        "{what} {s:?} is not a number from {} to {}",
                        range.start(),
                        range.end()
                    )
                })
        };
        let hex = |s: &str| {
            if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("{s:?} is not a string of hex bytes"));
            }
            if s.len() / 2 > MAX_BYTES {
                return Err(format!("{} bytes, at most {MAX_BYTES}", s.len() / 2));
            }
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
                .collect::<std::result::Result<Vec<u8>, String>>()
        };
        // XDATA ends at 64 KiB, flash at 256.
        let fits = |start: usize, count: usize, end: usize| {
            if start + count <= end {
                Ok(())
            } else {
                Err(format!("{count} bytes from {start} reach beyond {end}"))
            }
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["FW?"] => Self::Firmware,
            ["STATUS?"] => Self::Status,
            ["CONNECT"] => Self::Connect,
            ["RELEASE"] => Self::Release,
            ["TARGET?"] => Self::Target,
            ["HALT"] => Self::Halt,
            ["RESUME"] => Self::Resume,
            ["STEP"] => Self::Step,
            ["MEM:READ?", address, count] => {
                let address = number(address, 0..=0xFFFF, "address")?;
                let count = number(count, 1..=MAX_BYTES, "count")?;
                fits(address, count, 0x1_0000)?;
                Self::Read {
                    address: address as u16,
                    count,
                }
            }
            ["MEM:WRITE", address, data] => {
                let address = number(address, 0..=0xFFFF, "address")?;
                let data = hex(data)?;
                fits(address, data.len(), 0x1_0000)?;
                Self::Write {
                    address: address as u16,
                    data,
                }
            }
            ["FLASH:READ?", offset, count] => Self::FlashRead {
                offset: number(offset, 0..=0x3_FFFF, "offset")?,
                count: number(count, 1..=MAX_BYTES, "count")?,
            },
            ["FLASH:ERASE", page] => Self::PageErase {
                page: number(page, 0..=127, "page")?,
            },
            ["FLASH:WRITE", offset, data] => {
                let offset = number(offset, 0..=0x3_FFFF, "offset")?;
                let data = hex(data)?;
                if !offset.is_multiple_of(4) || !data.len().is_multiple_of(4) {
                    return Err(
                        "flash is written in words of 4 bytes: offset and length must divide by 4".into(),
                    );
                }
                Self::FlashWrite { offset, data }
            }
            ["CHIP:ERASE"] => Self::ChipErase,
            _ => return Err(format!("{text:?} is not a CC Debugger facade command")),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

// What the chip runs around an access to XDATA, with the byte that tells the
// debugger what to do: 7x keeps the result in a place, Cx, Dx and 9x put kept
// bytes back in, BE, 8E, 5E and 4E drop the result, and 4F hands it over.

/// Keep the accumulator, the pointer selector, set to 0 meanwhile, and the pointer.
const SAVE: [u8; 20] = [
    0x40, 0x55, 0x00, 0x72, 0x56, 0xE5, 0x92, 0xBE, 0x57, 0x75, 0x92, 0x00, 0x74, 0x56, 0xE5, 0x83, 0x76,
    0x56, 0xE5, 0x82,
];
/// Put them back.
const RESTORE: [u8; 10] = [0xD4, 0x57, 0x90, 0xC2, 0x57, 0x75, 0x92, 0x90, 0x56, 0x74];
/// The pointer to the next byte.
const NEXT: [u8; 3] = [0x5E, 0x55, 0xA3];

fn point_to(address: u16) -> [u8; 5] {
    let [high, low] = address.to_be_bytes();
    [0xBE, 0x57, 0x90, high, low]
}

fn read_commands(address: u16, count: usize) -> Vec<u8> {
    let mut c = SAVE.to_vec();
    c.extend(point_to(address));
    for i in 1..=count {
        // The debugger sends what it has after the last byte and each full packet.
        let hand_over = i == count || i.is_multiple_of(PACKET);
        c.extend([if hand_over { 0x4F } else { 0x4E }, 0x55, 0xE0]);
        c.extend(NEXT);
    }
    c.extend(RESTORE);
    c
}

fn write_commands(address: u16, data: &[u8]) -> Vec<u8> {
    let mut c = SAVE.to_vec();
    c.extend(point_to(address));
    for &byte in data {
        c.extend([0x8E, 0x56, 0x74, byte, 0x5E, 0x55, 0xF0]);
        c.extend(NEXT);
    }
    c.extend(RESTORE);
    c
}

#[derive(Clone, Copy)]
struct Flash {
    size: usize,
    page: usize,
    /// Where the DMA's description goes in RAM, behind the data.
    description: u16,
    /// Most bytes written at once.
    block: usize,
}

/// The flash of a CC253x or CC254x from its chip information register.
fn flash_of(id: u16, info: u8) -> Option<Flash> {
    let small = matches!(id, 0x2543..=0x2545);
    let kib = match (info >> 4 & 0x07, small) {
        (1, true) => 18,
        (7, true) | (1, false) => 32,
        (2, _) => 64,
        (3, _) if id == 0x2533 => 96,
        (3, _) => 128,
        (4, _) => 256,
        _ => return None,
    };
    Some(Flash {
        size: kib * 1024,
        page: if small || id == 0x2533 { 1024 } else { 2048 },
        description: if small { 0x0200 } else { 0x0800 },
        block: if small { 512 } else { 1024 },
    })
}

pub struct Facade {
    usb: Box<dyn VendorUsb>,
    firmware: String,
    /// The chip in debug mode, once connected.
    chip: Option<u16>,
    flash: Option<Flash>,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Protocol(why.into()))
}

impl Facade {
    /// Ask the debugger who it is. The chip is left alone.
    pub async fn connect(usb: Box<dyn VendorUsb>) -> Result<Self> {
        let mut f = Self {
            usb,
            firmware: String::new(),
            chip: None,
            flash: None,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        let state = f.state().await?;
        let word = |at: usize| u16::from_le_bytes([state[at], state[at + 1]]);
        f.firmware = format!("{:04X}.{:04X}", word(2), word(4));
        Ok(f)
    }

    async fn state(&mut self) -> Result<Vec<u8>> {
        let state = self.usb.control_in(GET_STATE, 0, 0, 8, PATIENCE).await?;
        if state.len() < 8 {
            return refused("the debugger sent a short state");
        }
        Ok(state)
    }

    /// The chip the debugger sees; 0 if none.
    async fn seen(&mut self) -> Result<u16> {
        let state = self.state().await?;
        Ok(u16::from_le_bytes([state[0], state[1]]))
    }

    /// Send debug commands and collect `count` bytes they return.
    async fn debug(&mut self, commands: &[u8], count: usize) -> Result<Vec<u8>> {
        let done = self.exchange(commands, count).await;
        if done.is_err() {
            // What still comes would be taken for the next answer.
            self.chip = None;
        }
        done
    }

    async fn exchange(&mut self, commands: &[u8], count: usize) -> Result<Vec<u8>> {
        self.usb.bulk_out(commands, PATIENCE).await?;
        let mut got = Vec::new();
        while got.len() < count {
            let more = self.usb.bulk_in(PATIENCE).await?;
            if more.is_empty() {
                continue;
            }
            got.extend(more);
        }
        if got.len() > count {
            return refused(format!(
                "the debugger sent {} bytes instead of {count}",
                got.len()
            ));
        }
        Ok(got)
    }

    async fn debug_status(&mut self) -> Result<u8> {
        Ok(self.debug(&[0x1F, READ_STATUS], 1).await?[0])
    }

    /// The chip, or why it cannot be worked with.
    fn connected(&self) -> Result<u16> {
        match self.chip {
            Some(id) => Ok(id),
            None => refused("the chip is not in debug mode; run target.connect first"),
        }
    }

    /// The same for memory access, which needs it unlocked and halted.
    async fn halted(&mut self) -> Result<u16> {
        let id = self.connected()?;
        let status = self.debug_status().await?;
        if status & LOCKED != 0 {
            return refused("the chip is locked; only flash.erase_chip opens it, and erases everything");
        }
        if status & CPU_HALTED == 0 {
            return refused("the chip is running; run target.halt first");
        }
        Ok(id)
    }

    async fn read(&mut self, address: u16, count: usize) -> Result<Vec<u8>> {
        let mut data = Vec::with_capacity(count);
        while data.len() < count {
            let n = (count - data.len()).min(CHUNK);
            let commands = read_commands(address + data.len() as u16, n);
            data.extend(self.debug(&commands, n).await?);
        }
        Ok(data)
    }

    async fn write(&mut self, address: u16, data: &[u8]) -> Result<()> {
        for (i, chunk) in data.chunks(CHUNK).enumerate() {
            let commands = write_commands(address + (i * CHUNK) as u16, chunk);
            self.debug(&commands, 0).await?;
        }
        Ok(())
    }

    async fn enter(&mut self) -> Result<()> {
        self.chip = None;
        self.flash = None;
        let id = self.seen().await?;
        if id == 0 {
            return refused("the debugger sees no chip; check its cable, that the target has power, and press its reset button");
        }
        self.usb.control_out(PREPARE, 0, 0, PATIENCE).await?;
        // What the debugger shows about the chip and itself: fixed places in 48 characters.
        let mut about = [b' '; 48];
        let name = chip_name(id);
        about[..name.len()].copy_from_slice(name.as_bytes());
        about[16..20].copy_from_slice(b"DID:");
        about[21..25].copy_from_slice(format!("{:04X}", self.usb.release()).as_bytes());
        self.usb
            .control_write(SET_CHIP_INFO, 1, 0, &about, PATIENCE)
            .await?;
        self.usb.control_out(RESET, 0, 1, PATIENCE).await?;
        self.chip = Some(id);
        let status = self.debug_status().await?;
        if status & LOCKED != 0 {
            // Still connected: it can be erased.
            return Ok(());
        }
        if status & CPU_HALTED == 0 {
            self.chip = None;
            return refused(format!("the chip did not halt (debug status {status:02X})"));
        }
        // Timers stop with the CPU, and power-down modes keep the debugger connected.
        self.debug(&[0x4C, WRITE_CONFIG, 0x22], 0).await?;
        if is_known(id) {
            let info = self.read(CHIP_INFO, 1).await?[0];
            self.flash = flash_of(id, info);
        }
        Ok(())
    }

    async fn target(&mut self) -> Result<Value> {
        let id = self.connected()?;
        let status = self.debug_status().await?;
        let mut out = json!({
            "chip": chip_name(id),
            "locked": status & LOCKED != 0,
            "halted": status & CPU_HALTED != 0,
            "oscillator_stable": status & OSCILLATOR_STABLE != 0,
            "debug_status": format!("{status:02X}"),
        });
        if let Some(flash) = self.flash {
            out["flash_bytes"] = json!(flash.size);
            out["page_bytes"] = json!(flash.page);
            if status & CPU_HALTED != 0 && status & LOCKED == 0 {
                out["revision"] = json!(format!("{:02X}", self.read(REVISION, 1).await?[0]));
            }
        }
        Ok(out)
    }

    /// The flash, for a chip that is ready and a range that is inside it.
    async fn flash(&mut self, offset: usize, count: usize) -> Result<Flash> {
        let id = self.halted().await?;
        let Some(flash) = self.flash else {
            return refused(format!(
                "the flash of a {} is not supported, only that of the CC253x and CC254x",
                chip_name(id)
            ));
        };
        if offset + count > flash.size {
            return refused(format!(
                "{count} bytes from {offset} reach beyond the flash of {} bytes",
                flash.size
            ));
        }
        Ok(flash)
    }

    async fn flash_read(&mut self, offset: usize, count: usize) -> Result<Vec<u8>> {
        let mut data = Vec::with_capacity(count);
        while data.len() < count {
            let at = offset + data.len();
            let within = at % BANK_SIZE;
            let n = (count - data.len()).min(BANK_SIZE - within);
            self.write(BANK_SELECT, &[(at / BANK_SIZE) as u8]).await?;
            data.extend(self.read(BANK + within as u16, n).await?);
        }
        Ok(data)
    }

    /// Start the flash controller and wait for it.
    async fn flash_run(&mut self, what: u8) -> Result<()> {
        self.write(FLASH_CONTROL, &[what]).await?;
        for _ in 0..200 {
            let control = self.read(FLASH_CONTROL, 1).await?[0];
            if control & FLASH_ABORT != 0 {
                return refused("the chip refused it: the page is locked");
            }
            if control & FLASH_BUSY == 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        refused("the flash controller did not finish")
    }

    async fn set_flash_address(&mut self, offset: usize) -> Result<()> {
        // It counts words of 4 bytes.
        self.write(FLASH_ADDRESS, &((offset / 4) as u16).to_le_bytes())
            .await
    }

    async fn page_erase(&mut self, page: usize) -> Result<()> {
        let flash = self.flash(0, 0).await?;
        let offset = page * flash.page;
        self.flash(offset, flash.page).await?;
        self.set_flash_address(offset).await?;
        self.flash_run(FLASH_ERASE).await?;
        for at in (offset..offset + flash.page).step_by(MAX_BYTES) {
            if self.flash_read(at, MAX_BYTES).await?.iter().any(|b| *b != 0xFF) {
                return refused(format!("page {page} is not blank after erasing it"));
            }
        }
        Ok(())
    }

    async fn flash_write(&mut self, offset: usize, data: &[u8]) -> Result<()> {
        let flash = self.flash(offset, data.len()).await?;
        if self
            .flash_read(offset, data.len())
            .await?
            .iter()
            .any(|b| *b != 0xFF)
        {
            return refused(
                "that part of the flash is not erased; nothing was written. Erase its page first",
            );
        }
        for (i, block) in data.chunks(flash.block).enumerate() {
            // DMA channel 0 feeds the flash controller from the start of the RAM.
            let [data_high, data_low] = FLASH_DATA.to_be_bytes();
            let [length_high, length_low] = (block.len() as u16).to_be_bytes();
            let description = [0, 0, data_high, data_low, length_high, length_low, 18, 0x42];
            self.write(flash.description, &description).await?;
            self.write(DMA0_CONFIG, &flash.description.to_le_bytes()).await?;
            self.write(0, block).await?;
            self.set_flash_address(offset + i * flash.block).await?;
            self.write(DMA_ARM, &[0x01]).await?;
            self.flash_run(FLASH_WRITE).await?;
        }
        let read = self.flash_read(offset, data.len()).await?;
        match read.iter().zip(data).position(|(a, b)| a != b) {
            None => Ok(()),
            Some(at) => refused(format!(
                "the flash was written but reads back wrong from {}: {:02X} instead of {:02X}",
                offset + at,
                read[at],
                data[at]
            )),
        }
    }

    async fn chip_erase(&mut self) -> Result<()> {
        self.connected()?;
        // The chip takes this only as the first command after a reset.
        self.usb.control_out(RESET, 0, 1, PATIENCE).await?;
        self.debug(&[0x1C, CHIP_ERASE], 0).await?;
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let status = self.debug_status().await?;
            // The CC111x and CC251x have the bit the other way round: done.
            let busy = status & ERASE_BUSY != 0;
            if busy != is_known(self.connected()?) {
                // Connect again, now that a lock is gone.
                return self.enter().await;
            }
        }
        refused("the chip did not finish erasing within 8 seconds")
    }

    async fn release_target(&mut self) -> Result<()> {
        self.chip = None;
        self.flash = None;
        self.usb.control_out(RESET, 0, 0, PATIENCE).await
    }

    /// One of the commands that return the debug status.
    async fn control(&mut self, command: u8) -> Result<()> {
        self.connected()?;
        let status = self.debug(&[0x1F, command], 1).await?[0];
        if status & LOCKED != 0 {
            return refused("the chip is locked; only flash.erase_chip opens it, and erases everything");
        }
        Ok(())
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        let hex = |data: &[u8]| data.iter().map(|b| format!("{b:02X}")).collect::<String>();
        match command {
            Command::Model => return Ok(Some("CC Debugger".into())),
            Command::Firmware => return Ok(Some(self.firmware.clone())),
            Command::Status => {
                let id = self.seen().await?;
                let chip = if id == 0 {
                    Value::Null
                } else {
                    json!(chip_name(id))
                };
                return Ok(Some(
                    json!({"chip": chip, "connected": self.chip.is_some()}).to_string(),
                ));
            }
            Command::Target => return Ok(Some(self.target().await?.to_string())),
            Command::Read { address, count } => {
                self.halted().await?;
                let data = self.read(address, count).await?;
                return Ok(Some(
                    json!({"address": address, "data": data, "hex": hex(&data)}).to_string(),
                ));
            }
            Command::FlashRead { offset, count } => {
                self.flash(offset, count).await?;
                let data = self.flash_read(offset, count).await?;
                return Ok(Some(json!({"offset": offset, "hex": hex(&data)}).to_string()));
            }
            Command::Connect => self.enter().await?,
            Command::Release => self.release_target().await?,
            Command::Halt => self.control(HALT).await?,
            Command::Resume => self.control(RESUME).await?,
            Command::Step => {
                self.halted().await?;
                self.control(STEP).await?;
            }
            Command::Write { address, data } => {
                self.halted().await?;
                self.write(address, &data).await?;
            }
            Command::PageErase { page } => self.page_erase(page).await?,
            Command::FlashWrite { offset, data } => self.flash_write(offset, &data).await?,
            Command::ChipErase => self.chip_erase().await?,
        }
        Ok(None)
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
        Err(Error::Unsupported("no CC Debugger block access".into()))
    }

    /// Let a chip that was put in debug mode run again.
    async fn shut_down(&mut self) -> Result<()> {
        if self.chip.is_some() {
            self.release_target().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("FLASH:WRITE 2048 01020304"),
            Ok(Command::FlashWrite {
                offset: 2048,
                data: vec![1, 2, 3, 4]
            })
        );
        for bad in [
            "MEM:READ? 65535 2",
            "MEM:READ? 0x10 1",
            "MEM:READ? 0 1025",
            "MEM:WRITE 0 1",
            "FLASH:READ? 262144 1",
            "FLASH:WRITE 2 01020304",
            "FLASH:WRITE 0 0102",
            "FLASH:ERASE",
            "FLASH:ERASE 128",
            "*RST",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn a_read_hands_over_after_each_packet_and_the_last_byte() {
        let commands = read_commands(0x6249, 65);
        assert_eq!(commands[..20], SAVE);
        assert_eq!(commands[20..25], [0xBE, 0x57, 0x90, 0x62, 0x49]);
        let handed: Vec<usize> = (0..65).filter(|i| commands[25 + 6 * i] == 0x4F).collect();
        assert_eq!(handed, [63, 64]);
    }

    #[test]
    fn flash_sizes_follow_the_chip_information() {
        let size = |id, info| flash_of(id, info).map(|f| (f.size / 1024, f.page));
        assert_eq!(size(0x2531, 0x40), Some((256, 2048)));
        assert_eq!(size(0x2533, 0x30), Some((96, 1024)));
        assert_eq!(size(0x2543, 0x10), Some((18, 1024)));
        assert_eq!(size(0x2530, 0x00), None);
    }
}
