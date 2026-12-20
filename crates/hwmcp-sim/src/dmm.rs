//! A simulated bench multimeter looking at a 3.3 V rail.

use std::collections::VecDeque;

use hwmcp_protocol::scpi::header_matches;

use crate::Instrument;

pub struct SimDmm {
    errors: VecDeque<(i32, &'static str)>,
    noise: u32,
    /// Fixed DC voltage range in volts; `None` while autoranging.
    range: Option<f64>,
    nplc: f64,
}

impl Default for SimDmm {
    fn default() -> Self {
        Self {
            errors: VecDeque::new(),
            noise: 0x2545_F491,
            range: None,
            nplc: 10.0,
        }
    }
}

const RANGES: [f64; 5] = [0.1, 1.0, 10.0, 100.0, 1000.0];
const NPLCS: [f64; 7] = [0.001, 0.002, 0.006, 0.02, 0.06, 0.2, 1.0];

impl SimDmm {
    /// Deterministic noise in [-1, 1): readings wobble like a real meter but tests stay reproducible.
    fn noise(&mut self) -> f64 {
        self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.noise >> 8) / f64::from(1u32 << 23) - 1.0
    }

    fn reading(&mut self, nominal: f64, relative_noise: f64) -> String {
        let value = nominal * (1.0 + relative_noise * self.noise());
        format!("{value:+.8E}")
    }

    /// A DC voltage reading that respects the configured range, like `READ?`.
    fn voltage(&mut self) -> String {
        match self.range {
            // The 3.3 V input does not fit the range: overload.
            Some(range) if range * 1.2 < 3.3 => "+9.90000000E+37".into(),
            _ => self.reading(3.3, 2e-4),
        }
    }

    fn error(&mut self, code: i32, message: &'static str) -> Option<String> {
        self.errors.push_back((code, message));
        None
    }

    fn handle_one(&mut self, command: &str) -> Option<String> {
        let mut parts = command.splitn(2, char::is_whitespace);
        let header = parts.next()?;
        let argument = parts.next().unwrap_or("").trim();
        let is = |pattern: &str| header_matches(pattern, header);

        if is("*IDN?") {
            Some("hardware-mcp,SIM-DMM,SIM0001,0.1".into())
        } else if is("*OPC?") {
            Some("1".into())
        } else if is("*RST") {
            self.range = None;
            self.nplc = 10.0;
            None
        } else if is("*WAI") {
            None
        } else if is("*CLS") {
            self.errors.clear();
            None
        } else if is("SYSTem:ERRor?") || is("SYSTem:ERRor:NEXT?") {
            Some(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{message}\""),
                None => "+0,\"No error\"".into(),
            })
        } else if is("MEASure:VOLTage:DC?") || is("MEASure:VOLTage?") {
            // MEASure resets range and integration time to their defaults.
            self.range = None;
            self.nplc = 10.0;
            Some(self.reading(3.3, 2e-4))
        } else if is("MEASure:VOLTage:AC?") {
            Some(self.reading(0.0021, 5e-2))
        } else if is("MEASure:CURRent:DC?") || is("MEASure:CURRent?") {
            Some(self.reading(0.1234, 5e-4))
        } else if is("MEASure:RESistance?") {
            Some(self.reading(9_985.0, 1e-4))
        } else if is("MEASure:FREQuency?") {
            Some(self.reading(1_000.0, 1e-6))
        } else if is("CONFigure:VOLTage:DC")
            || is("CONFigure:VOLTage:AC")
            || is("CONFigure:CURRent:DC")
            || is("CONFigure:RESistance")
        {
            self.range = None;
            None
        } else if is("READ?") {
            Some(self.voltage())
        } else if is("SENSe:VOLTage:DC:RANGe?") {
            Some(format!("{:+.8E}", self.range.unwrap_or(10.0)))
        } else if is("SENSe:VOLTage:DC:RANGe") {
            match argument.parse::<f64>() {
                // Like a real meter: pick the smallest range that holds the requested value.
                Ok(v) if v > 0.0 && v <= 1000.0 => {
                    self.range = RANGES.iter().copied().find(|&r| r >= v);
                    None
                }
                Ok(_) => self.error(-222, "Data out of range"),
                Err(_) => self.error(-104, "Data type error"),
            }
        } else if is("SENSe:VOLTage:DC:RANGe:AUTO?") {
            Some(u8::from(self.range.is_none()).to_string())
        } else if is("SENSe:VOLTage:DC:RANGe:AUTO") {
            match argument.to_ascii_uppercase().as_str() {
                "ON" | "1" => self.range = None,
                "OFF" | "0" => self.range = Some(self.range.unwrap_or(10.0)),
                _ => return self.error(-104, "Data type error"),
            }
            None
        } else if is("SENSe:VOLTage:DC:NPLC?") {
            Some(format!("{:+.8E}", self.nplc))
        } else if is("SENSe:VOLTage:DC:NPLC") {
            match argument.parse::<f64>() {
                Ok(v) if NPLCS.contains(&v) || [10.0, 100.0].contains(&v) => {
                    self.nplc = v;
                    None
                }
                Ok(_) => self.error(-222, "Data out of range"),
                Err(_) => self.error(-104, "Data type error"),
            }
        } else {
            // Same behavior as real instruments: queue the error, stay silent.
            self.error(-113, "Undefined header")
        }
    }
}

impl Instrument for SimDmm {
    fn handle(&mut self, message: &str) -> Option<Vec<u8>> {
        // A program message may hold several commands; their responses are joined with ';'.
        let responses: Vec<String> = message
            .split(';')
            .filter_map(|command| self.handle_one(command.trim()))
            .collect();
        (!responses.is_empty()).then(|| responses.join(";").into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(dmm: &mut SimDmm, message: &str) -> Option<String> {
        dmm.handle(message).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn answers_like_an_instrument() {
        let mut dmm = SimDmm::default();
        assert_eq!(
            ask(&mut dmm, "*IDN?").unwrap(),
            "hardware-mcp,SIM-DMM,SIM0001,0.1"
        );
        let v: f64 = ask(&mut dmm, "meas:volt:dc? 10,0.001").unwrap().parse().unwrap();
        assert!((v - 3.3).abs() < 0.01, "{v}");
        assert_eq!(ask(&mut dmm, "*RST"), None);
    }

    #[test]
    fn unknown_command_lands_in_error_queue() {
        let mut dmm = SimDmm::default();
        assert_eq!(ask(&mut dmm, "FOO:BAR 1"), None);
        assert_eq!(ask(&mut dmm, "SYST:ERR?").unwrap(), "-113,\"Undefined header\"");
        assert_eq!(ask(&mut dmm, "SYST:ERR?").unwrap(), "+0,\"No error\"");
    }

    #[test]
    fn compound_message() {
        let mut dmm = SimDmm::default();
        assert_eq!(ask(&mut dmm, "*RST;*OPC?").unwrap(), "1");
    }

    #[test]
    fn range_configuration_affects_readings() {
        let mut dmm = SimDmm::default();
        assert_eq!(ask(&mut dmm, "SENS:VOLT:DC:RANG:AUTO?").unwrap(), "1");
        ask(&mut dmm, "SENS:VOLT:DC:RANG 0.5");
        assert_eq!(
            ask(&mut dmm, "SENS:VOLT:DC:RANG?")
                .unwrap()
                .parse::<f64>()
                .unwrap(),
            1.0
        );
        assert_eq!(ask(&mut dmm, "SENS:VOLT:DC:RANG:AUTO?").unwrap(), "0");
        // 3.3 V on the 1 V range is an overload.
        assert_eq!(ask(&mut dmm, "READ?").unwrap(), "+9.90000000E+37");
        ask(&mut dmm, "SENS:VOLT:DC:RANG 10");
        assert!(ask(&mut dmm, "READ?").unwrap().starts_with("+3.3"));
        ask(&mut dmm, "SENS:VOLT:DC:RANG 5000");
        assert!(ask(&mut dmm, "SYST:ERR?").unwrap().starts_with("-222"));
    }
}
