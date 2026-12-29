//! What the meter sends: 15 bytes about five times a second, five little-endian
//! words of three bytes each: what is measured, its value, the same two for a
//! second reading, and the state.
//!
//! What is measured: bits 0-2 decimals, 3-5 the prefix from pico to giga, 6-10 the
//! function, 12 whether the second reading means anything. A value: bits 0-18 the
//! digits, 20-22 whether they are a number, 23 the sign.
//!
//! Written from facts in the protocol notes of AmpBeam (Christian Mayer) and
//! dmm-tools (Antoine Cellerier), both GPL-3.0; no code was taken.

use serde_json::{json, Value};

use super::link::FRAME;

/// The series number of the CO601, which OWON sells as the CMS061.
pub const SERIES: u8 = 61;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    DcVoltage = 0,
    AcVoltage = 1,
    DcCurrent = 2,
    AcCurrent = 3,
    Resistance = 4,
    Capacitance = 5,
    Frequency = 6,
    DutyCycle = 7,
    Diode = 10,
    Continuity = 11,
    /// Contactless voltage detection: a level, not a measurement.
    Field = 13,
}

use Function::*;

impl Function {
    /// Every function with its name and unit.
    pub const ALL: [(Function, &'static str, &'static str); 11] = [
        (DcVoltage, "VOLTAGE_DC", "V"),
        (AcVoltage, "VOLTAGE_AC", "V"),
        (DcCurrent, "CURRENT_DC", "A"),
        (AcCurrent, "CURRENT_AC", "A"),
        (Resistance, "RESISTANCE", "Ohm"),
        (Capacitance, "CAPACITANCE", "F"),
        (Frequency, "FREQUENCY", "Hz"),
        (DutyCycle, "DUTY_CYCLE", "%"),
        (Diode, "DIODE", "V"),
        (Continuity, "CONTINUITY", "Ohm"),
        (Field, "NCV", ""),
    ];

    fn row(self) -> (Function, &'static str, &'static str) {
        *Self::ALL.iter().find(|(f, _, _)| *f == self).expect("all listed")
    }

    pub fn name(self) -> &'static str {
        self.row().1
    }

    pub fn unit(self) -> &'static str {
        self.row().2
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n, _)| *n == name).map(|(f, _, _)| *f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    /// In the unit of the function, without a prefix.
    Number(f64),
    Overload,
    /// The meter marks the value in a way nobody has explained.
    Unclear(u8),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub function: Function,
    pub outcome: Outcome,
    /// As the meter shows it, e.g. `49.98 Hz`.
    pub display: String,
}

/// One frame, understood.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    /// `None` in oscilloscope mode, or for a function nobody has explained.
    pub main: Option<Reading>,
    pub second: Option<Reading>,
    /// The function and range as sent, to notice a change.
    pub gear: u32,
    pub hold: bool,
    pub relative: bool,
    pub automatic_range: bool,
    pub max_min: bool,
    pub inrush: bool,
    pub oscilloscope: bool,
}

fn word(frame: &[u8; FRAME], at: usize) -> u32 {
    let at = at * 3;
    u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], 0])
}

fn reading(gear: u32, value: u32) -> Option<Reading> {
    const PREFIXES: [&str; 8] = ["p", "n", "µ", "m", "", "k", "M", "G"];
    let code = (gear >> 6) & 0x1F;
    let (function, _, unit) = *Function::ALL.iter().find(|(f, _, _)| *f as u32 == code)?;
    let mut decimals = (gear & 7) as usize;
    let mut prefix = ((gear >> 3) & 7) as usize;
    if matches!(function, DutyCycle | Field) {
        prefix = 4;
    }
    if function == Field {
        // A level from 0; the decimals sent with it mean nothing.
        decimals = 0;
    }
    if decimals > 5 {
        return None;
    }
    let digits = value & 0x7_FFFF;
    let sign = if value & 0x80_0000 != 0 { "-" } else { "" };
    let (outcome, shown) = match (value >> 20) & 7 {
        0 => {
            // Shifted as text, so that 49.98 stays 49.98.
            let power = prefix as i32 * 3 - 12 - decimals as i32;
            let number: f64 = format!("{sign}{digits}e{power}").parse().ok()?;
            // Around zero it sends a sign as well; -0 would only puzzle.
            let number = if digits == 0 { 0.0 } else { number };
            let shown = format!(
                "{sign}{:.decimals$}",
                f64::from(digits) / 10f64.powi(decimals as i32)
            );
            (Outcome::Number(number), shown)
        }
        1 => (Outcome::Overload, "OL".into()),
        other => (Outcome::Unclear(other as u8), format!("status {other}")),
    };
    Some(Reading {
        function,
        outcome,
        display: format!("{shown} {}{unit}", PREFIXES[prefix]).trim_end().into(),
    })
}

pub fn decode(frame: &[u8; FRAME]) -> State {
    let (gear, state) = (word(frame, 0), word(frame, 4));
    let set = |bit: u32| state & (1 << bit) != 0;
    let oscilloscope = set(18);
    let both = !oscilloscope && gear & (1 << 12) != 0;
    State {
        main: (!oscilloscope).then(|| reading(gear, word(frame, 1))).flatten(),
        second: both.then(|| reading(word(frame, 2), word(frame, 3))).flatten(),
        gear,
        hold: set(0),
        relative: set(1),
        automatic_range: set(2),
        max_min: set(5),
        inrush: set(17),
        oscilloscope,
    }
}

impl State {
    /// The reading of `function`, on either display. Next to a relative or maximum
    /// view the second display is not a measurement of its own.
    pub fn reading(&self, function: Function) -> Option<&Reading> {
        let second = self.second.as_ref().filter(|_| !self.relative && !self.max_min);
        self.main
            .iter()
            .chain(second)
            .find(|reading| reading.function == function)
    }

    pub fn describe(&self) -> Value {
        let describe = |r: &Reading| {
            json!({
                "function": r.function.name().to_ascii_lowercase(),
                "value": match r.outcome { Outcome::Number(v) => Some(v), _ => None },
                "unit": r.function.unit(),
                "display": r.display,
                "overload": r.outcome == Outcome::Overload,
            })
        };
        let meaning = match (self.relative, self.max_min) {
            (true, _) => "reference",
            (_, true) => "maximum",
            _ => "reading",
        };
        json!({
            "mode": if self.oscilloscope { "oscilloscope" } else { "meter" },
            "reading": self.main.as_ref().map(describe),
            "second": self.second.as_ref().map(|r| {
                let mut all = describe(r);
                all["meaning"] = json!(meaning);
                all
            }),
            "hold": self.hold,
            "relative": self.relative,
            "automatic_range": self.automatic_range,
            "max_min": self.max_min,
            "inrush": self.inrush,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(reading: Option<&Reading>) -> f64 {
        match reading.unwrap().outcome {
            Outcome::Number(v) => v,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn frequency_and_voltage_come_together() {
        let state = decode(&[
            0xA2, 0x11, 0xF0, 0x86, 0x13, 0, 0x5A, 0x10, 0xF0, 0xD0, 0x0C, 0, 4, 0, 0,
        ]);
        assert_eq!(state.main.as_ref().unwrap().display, "49.98 Hz");
        assert_eq!(number(state.reading(Frequency)), 49.98);
        assert_eq!(state.second.as_ref().unwrap().display, "32.80 mV");
        assert_eq!(number(state.reading(AcVoltage)), 0.0328);
        assert!(state.automatic_range && !state.hold);
        assert_eq!(state.reading(DcVoltage), None);
    }

    #[test]
    fn signs_overload_and_what_is_not_known() {
        let mut frame = [0x24, 0, 0xF0, 0x39, 0x30, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let state = decode(&frame);
        assert_eq!(state.main.as_ref().unwrap().display, "-1.2345 V");
        assert_eq!(number(state.main.as_ref()), -1.2345);
        frame[5] = 0x10;
        assert_eq!(decode(&frame).main.unwrap().outcome, Outcome::Overload);
        frame[5] = 0x20;
        assert_eq!(decode(&frame).main.unwrap().outcome, Outcome::Unclear(2));
        // Function 30.
        frame[..2].copy_from_slice(&[0xA4, 0x07]);
        assert_eq!(decode(&frame).main, None);
    }

    #[test]
    fn an_oscilloscope_has_no_reading() {
        let state = decode(&[
            0x9B, 0x03, 0xF0, 0xD7, 0x04, 0x80, 0xA0, 0x01, 0xF0, 0, 0, 0, 0, 0, 0x04,
        ]);
        assert!(state.oscilloscope && state.main.is_none() && state.second.is_none());
    }
}
