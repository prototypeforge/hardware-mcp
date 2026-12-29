//! A simulated CO601. Its Select key goes through every function, where the real
//! one has groups that only a key on the meter changes.

use std::time::Duration;

use hwmcp_core::Result;

use super::link::{Arrival, Key, Link, Press, FRAME};
use super::meter::{Function, SERIES};

const HOLD: u32 = 1;
const AUTO: u32 = 4;

/// What each function shows: decimals, prefix, digits, and how many ranges it has.
const SHOWN: [(Function, u32, u32, u32, u32); 11] = [
    (Function::DcVoltage, 4, 4, 12_345, 4),
    (Function::AcVoltage, 2, 4, 23_012, 4),
    (Function::DcCurrent, 2, 4, 150, 2),
    (Function::AcCurrent, 2, 4, 820, 2),
    (Function::Resistance, 4, 5, 10_021, 3),
    (Function::Capacitance, 2, 1, 4_712, 3),
    (Function::Frequency, 2, 4, 5_001, 1),
    (Function::DutyCycle, 1, 4, 500, 1),
    (Function::Diode, 4, 4, 5_730, 1),
    (Function::Continuity, 1, 4, 3, 1),
    (Function::Field, 1, 4, 2, 1),
];

pub struct Simulated {
    at: usize,
    range: u32,
    state: u32,
}

impl Default for Simulated {
    fn default() -> Self {
        Self {
            at: 0,
            range: 0,
            state: AUTO,
        }
    }
}

impl Link for Simulated {
    fn name(&mut self) -> String {
        "BDM".into()
    }

    fn address(&mut self) -> String {
        "A1:B2:C3:D4:E5:F6".into()
    }

    fn identity(&mut self) -> Result<Vec<u8>> {
        let mut identity = vec![0; 16];
        identity[..5].copy_from_slice(&[SERIES, 0, 1, 4, 0]);
        Ok(identity)
    }

    fn frame(&mut self, _patience: Duration) -> Result<Option<Arrival>> {
        let (function, decimals, prefix, digits, _) = SHOWN[self.at];
        // Each range shows one digit less than the one before.
        let decimals = decimals.saturating_sub(self.range);
        let digits = digits / 10u32.pow(self.range);
        let mut gear = 0xF0_0000 | (function as u32) << 6 | prefix << 3 | decimals;
        let mut second = [0, 0];
        if function == Function::Frequency {
            // The duty cycle next to it.
            gear |= 1 << 12;
            second = [0xF0_0000 | (Function::DutyCycle as u32) << 6 | 4 << 3 | 1, 500];
        }
        let mut frame = [0; FRAME];
        for (at, word) in [gear, digits, second[0], second[1], self.state]
            .iter()
            .enumerate()
        {
            frame[at * 3..at * 3 + 3].copy_from_slice(&word.to_le_bytes()[..3]);
        }
        Ok(Some(Arrival {
            frame,
            steady: Duration::MAX,
        }))
    }

    fn press(&mut self, key: Key, how: Press) -> Result<()> {
        match key {
            Key::Select => {
                self.at = (self.at + 1) % SHOWN.len();
                self.range = 0;
                self.state |= AUTO;
            }
            Key::Range if SHOWN[self.at].4 == 1 => {}
            Key::Range if how == Press::Long => {
                self.range = 0;
                self.state |= AUTO;
            }
            // The first press ends the automatic choice and takes the next range at once.
            Key::Range => {
                self.range = (self.range + 1) % SHOWN[self.at].4;
                self.state &= !AUTO;
            }
            Key::Hold => self.state ^= HOLD,
        }
        Ok(())
    }
}
