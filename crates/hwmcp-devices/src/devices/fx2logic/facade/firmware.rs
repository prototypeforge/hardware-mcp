//! What the analyzer's chip runs. A Cypress FX2LP (CY7C68013A) has no program of
//! its own: the host puts one in its RAM, where it stays until power is removed.
//!
//! This one was written for hardware-mcp from Cypress' "EZ-USB Technical
//! Reference Manual" (001-13670). It is a small loop that copies a table of
//! values into the chip's registers, starts the GPIF, the chip's waveform engine,
//! and ends. The GPIF then samples port B into the buffers of endpoint 6 without
//! the processor. All that differs between uses is the table.
//!
//! The chip keeps answering USB by itself (RENUM = 0), so it keeps its USB ids
//! and never leaves the bus.

/// The clock of the waveform engine. Sample rates are whole fractions of it.
pub const CLOCK: u32 = 48_000_000;
/// Where the table starts. The program in front of it is shorter than this.
pub const TABLE: usize = 0x40;

/// Copies (address high, address low, value) entries until one with address
/// high 0, whose next byte starts the GPIF unless it is 0 too.
const COPY: [u8; 34] = [
    0x90,
    0x00,
    TABLE as u8, // mov dptr, #TABLE
    0xE0,        // next: movx a, @dptr
    0xA3,        // inc dptr
    0x60,
    0x14, // jz done
    0xF5,
    0x85, // mov dph1, a
    0xE0, // movx a, @dptr
    0xA3, // inc dptr
    0xF5,
    0x84, // mov dpl1, a
    0xE0, // movx a, @dptr
    0xA3, // inc dptr
    0x75,
    0x86,
    0x01, // mov dps, #1: the other data pointer
    0xF0, // movx @dptr, a
    0x75,
    0x86,
    0x00, // mov dps, #0
    0x00,
    0x00,
    0x00, // some registers need time before the next access
    0x80,
    0xE8, // sjmp next
    0xE0, // done: movx a, @dptr
    0x60,
    0x02, // jz halt
    0xF5,
    0xBB, // mov gpiftrig, a
    0x80,
    0xFE, // halt: sjmp halt
];

/// GPIFTRIG: read into the FIFO of endpoint 6.
const READ_INTO_EP6: u8 = 0x06;

/// Puts the chip in order: processor at 48 MHz, no pin driven, the waveform
/// engine stopped, and empty buffers for endpoint 6 alone.
const PREPARE: [(u16, u8); 28] = [
    (0xE600, 0x10), // CPUCS: 48 MHz, no clock on CLKOUT
    (0xE601, 0xC2), // IFCONFIG: internal 48 MHz clock, not on a pin; GPIF
    (0xE60B, 0x03), // REVCTL, as the manual recommends
    (0xE6F5, 0xFF), // GPIFABORT
    (0xE6C3, 0x80), // GPIFCTLCFG: the control pins can be let go
    (0xE6C2, 0x00), // GPIFIDLECTL: and are
    (0xE6C1, 0x00), // GPIFIDLECS: the data pins are never driven
    (0xE612, 0x20), // EP2CFG, EP4CFG, EP8CFG: off
    (0xE613, 0x20),
    (0xE615, 0x20),
    (0xE614, 0xE0), // EP6CFG: bulk IN, four buffers of 512 bytes
    (0xE618, 0x00), // EPxFIFOCFG: 8 bits wide, by hand
    (0xE619, 0x00),
    (0xE61A, 0x00),
    (0xE61B, 0x00),
    (0xE604, 0x80), // FIFORESET: refuse the host, empty all, go on
    (0xE604, 0x82),
    (0xE604, 0x84),
    (0xE604, 0x86),
    (0xE604, 0x88),
    (0xE604, 0x00),
    (0xE6C0, 0x00), // GPIFWFSELECT: waveform 0 for everything
    (0xE6C6, 0x00), // FLOWSTATE: off
    (0xE6F3, 0x00), // GPIFREADYCFG: INTRDY = 0
    (0xE6E2, 0x02), // EP6GPIFFLGSEL: "full"
    (0xE6E3, 0x00), // EP6GPIFPFSTOP: off
    (0xE624, 0x02), // EP6AUTOINLEN: 512 bytes a packet
    (0xE625, 0x00),
];

fn image(table: &[(u16, u8)], trigger: u8) -> Vec<u8> {
    let mut image = COPY.to_vec();
    image.resize(TABLE, 0);
    for (address, value) in table {
        image.extend(address.to_be_bytes());
        image.push(*value);
    }
    image.extend([0, trigger]);
    // Loads are of whole words.
    if image.len() % 2 == 1 {
        image.push(0);
    }
    image
}

/// The program that stops sampling and empties the buffers.
pub fn idle() -> Vec<u8> {
    image(&PREPARE, 0)
}

/// The program that takes a sample every `cycles` cycles of [`CLOCK`], until the
/// host falls behind and all buffers are full. Then it stops for good, so what
/// was sent has no gap.
///
/// The waveform: state 0 samples, 1 to 4 wait, 5 goes back to 0, or to 6 when
/// the buffers are full, and 6 leads to itself.
pub fn sampler(cycles: u32) -> Vec<u8> {
    const SAMPLE: u8 = 0x02;
    const DECIDE: u8 = 0x01;
    const FULL: u8 = 6 << 3 | 6;
    const NEVER: u8 = 7 << 3 | 7;
    assert!((2..=4 * 256 + 2).contains(&cycles), "no waveform for {cycles}");
    let mut length = [1u8; 7];
    let (mut opcode, mut logic) = ([0u8; 7], [0u8; 7]);
    opcode[0] = SAMPLE;
    let mut rest = cycles - 2;
    let mut state = 1;
    while rest > 0 {
        let wait = rest.min(256);
        // A length of 0 stands for 256.
        length[state] = wait as u8;
        rest -= wait;
        state += 1;
    }
    opcode[state] = DECIDE;
    logic[state] = FULL;
    length[state] = 6 << 3;
    opcode[6] = DECIDE;
    logic[6] = NEVER;
    length[6] = 6 << 3 | 6;

    let mut table = PREPARE.to_vec();
    for (offset, values) in [(0x00, length), (0x08, opcode), (0x10, [0; 7]), (0x18, logic)] {
        for (state, value) in (0u16..).zip(values) {
            table.push((0xE400 + offset + state, value));
        }
    }
    // GPIFTCB3 to 0: one transfer, which the waveform never lets end.
    table.extend([(0xE6CE, 0), (0xE6CF, 0), (0xE6D0, 0), (0xE6D1, 1)]);
    // EP6FIFOCFG: pass full buffers to USB without the processor.
    table.push((0xE61A, 0x08));
    image(&table, READ_INTO_EP6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jumps_land_where_they_should() {
        let target = |at: usize| (at as i32 + 2 + i32::from(COPY[at + 1] as i8)) as usize;
        // jz done, sjmp next, jz halt, sjmp halt
        assert_eq!(COPY[target(5)..][..3], [0xE0, 0x60, 0x02]);
        assert_eq!(target(25), 3);
        assert_eq!(target(28), 32);
        assert_eq!(target(32), 32);
        assert_eq!((COPY[25], COPY[28], COPY[32]), (0x80, 0x60, 0x80));
        assert!(COPY.len() <= TABLE);
    }

    #[test]
    fn images_fit_one_request_and_end_on_a_word() {
        for image in [idle(), sampler(2), sampler(960), sampler(1026)] {
            assert!(image.len() < 1024 && image.len() % 2 == 0, "{}", image.len());
        }
    }
}
