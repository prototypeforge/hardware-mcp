//! A simulated two-channel oscilloscope speaking a subset of the Rigol dialect.
//! Channel 1 carries a 1 kHz, 2 Vpp sine; channel 2 a 10 kHz, 0 to 3.3 V square wave.

use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;

use hwmcp_protocol::scpi::header_matches;
use hwmcp_transport::block;

use crate::png::Bitmap;
use crate::Instrument;

const CHANNELS: usize = 2;
/// Points returned by a screen-data waveform read.
const POINTS: usize = 1200;
/// Horizontal divisions on screen.
const DIVISIONS: f64 = 12.0;
const Y_REFERENCE: f64 = 127.0;
/// ADC counts per vertical division.
const COUNTS_PER_DIVISION: f64 = 25.0;
const OVERLOAD: &str = "9.9E37";

enum Kind {
    Number {
        min: f64,
        max: f64,
    },
    Bool,
    /// Keywords in SCPI notation; the short form is what the instrument reports.
    Keyword(&'static [&'static str]),
}

struct Setting {
    pattern: String,
    kind: Kind,
    default: &'static str,
}

pub struct SimScope {
    errors: VecDeque<(i32, &'static str)>,
    table: Vec<Setting>,
    values: HashMap<String, String>,
    running: bool,
}

fn short(token: &str) -> String {
    token.chars().filter(|c| !c.is_ascii_lowercase()).collect()
}

fn number(value: f64) -> String {
    format!("{value:.6e}")
}

impl Default for SimScope {
    fn default() -> Self {
        let mut table = Vec::new();
        let mut add = |pattern: String, kind, default| {
            table.push(Setting {
                pattern,
                kind,
                default,
            })
        };
        for n in 1..=CHANNELS {
            let ch = format!("CHANnel{n}");
            add(
                format!("{ch}:DISPlay"),
                Kind::Bool,
                if n == 1 { "1" } else { "0" },
            );
            add(
                format!("{ch}:SCALe"),
                Kind::Number {
                    min: 1e-3,
                    max: 100.0,
                },
                "1",
            );
            add(
                format!("{ch}:OFFSet"),
                Kind::Number {
                    min: -1000.0,
                    max: 1000.0,
                },
                "0",
            );
            add(
                format!("{ch}:COUPling"),
                Kind::Keyword(&["AC", "DC", "GND"]),
                "DC",
            );
            add(
                format!("{ch}:PROBe"),
                Kind::Number {
                    min: 0.01,
                    max: 1000.0,
                },
                "1",
            );
        }
        add(
            "TIMebase:MAIN:SCALe".into(),
            Kind::Number { min: 5e-9, max: 50.0 },
            "0.0005",
        );
        add(
            "TIMebase:MAIN:OFFSet".into(),
            Kind::Number {
                min: -500.0,
                max: 500.0,
            },
            "0",
        );
        add(
            "TRIGger:SWEep".into(),
            Kind::Keyword(&["AUTO", "NORMal", "SINGle"]),
            "AUTO",
        );
        add(
            "TRIGger:EDGe:SOURce".into(),
            Kind::Keyword(&["CHANnel1", "CHANnel2"]),
            "CHAN1",
        );
        add(
            "TRIGger:EDGe:SLOPe".into(),
            Kind::Keyword(&["POSitive", "NEGative", "RFALl"]),
            "POS",
        );
        add(
            "TRIGger:EDGe:LEVel".into(),
            Kind::Number {
                min: -1000.0,
                max: 1000.0,
            },
            "0",
        );
        add(
            "WAVeform:SOURce".into(),
            Kind::Keyword(&["CHANnel1", "CHANnel2"]),
            "CHAN1",
        );
        add(
            "WAVeform:MODE".into(),
            Kind::Keyword(&["NORMal", "MAXimum", "RAW"]),
            "NORM",
        );
        add(
            "WAVeform:FORMat".into(),
            Kind::Keyword(&["WORD", "BYTE", "ASCii"]),
            "BYTE",
        );

        let mut scope = Self {
            errors: VecDeque::new(),
            table,
            values: HashMap::new(),
            running: true,
        };
        scope.reset();
        scope
    }
}

/// The signal applied to a channel input, in volts, at time `t` after the trigger.
fn signal(channel: usize, t: f64) -> f64 {
    match channel {
        1 => (TAU * 1e3 * t).sin(),
        _ => {
            if (t * 1e4).rem_euclid(1.0) < 0.5 {
                3.3
            } else {
                0.0
            }
        }
    }
}

impl SimScope {
    fn reset(&mut self) {
        self.values = self
            .table
            .iter()
            .map(|s| (s.pattern.clone(), s.default.to_string()))
            .collect();
        self.running = true;
    }

    fn error(&mut self, code: i32, message: &'static str) -> Option<Vec<u8>> {
        self.errors.push_back((code, message));
        None
    }

    fn text(&self, key: &str) -> &str {
        self.values.get(key).map_or("", String::as_str)
    }

    fn value(&self, key: &str) -> f64 {
        self.text(key).parse().unwrap_or(0.0)
    }

    fn set(&mut self, index: usize, argument: &str) -> Option<Vec<u8>> {
        let setting = &self.table[index];
        let stored = match &setting.kind {
            Kind::Number { min, max } => match argument.parse::<f64>() {
                Ok(v) if v >= *min && v <= *max => v.to_string(),
                Ok(_) => return self.error(-222, "Data out of range"),
                Err(_) => return self.error(-104, "Data type error"),
            },
            Kind::Bool => match argument.to_ascii_uppercase().as_str() {
                "ON" | "1" => "1".to_string(),
                "OFF" | "0" => "0".to_string(),
                _ => return self.error(-104, "Data type error"),
            },
            Kind::Keyword(keywords) => {
                let found = keywords
                    .iter()
                    .find(|k| argument.eq_ignore_ascii_case(k) || argument.eq_ignore_ascii_case(&short(k)));
                match found {
                    Some(keyword) => short(keyword),
                    None => return self.error(-224, "Illegal parameter value"),
                }
            }
        };
        let key = setting.pattern.clone();
        self.values.insert(key, stored);
        None
    }

    fn get(&self, index: usize) -> Vec<u8> {
        let setting = &self.table[index];
        let stored = self.text(&setting.pattern);
        match setting.kind {
            Kind::Number { .. } => number(stored.parse().unwrap_or(0.0)).into_bytes(),
            _ => stored.as_bytes().to_vec(),
        }
    }

    /// Channel number from text such as `CHAN2` or `CHANnel2`.
    fn channel(text: &str) -> Option<usize> {
        (1..=CHANNELS).find(|n| {
            let long = format!("CHANnel{n}");
            text.eq_ignore_ascii_case(&long) || text.eq_ignore_ascii_case(&short(&long))
        })
    }

    fn displayed(&self, channel: usize) -> bool {
        self.text(&format!("CHANnel{channel}:DISPlay")) == "1"
    }

    fn measure(&mut self, argument: &str) -> Option<Vec<u8>> {
        let mut parts = argument.split(',').map(str::trim);
        let (Some(item), Some(source)) = (parts.next(), parts.next()) else {
            return self.error(-109, "Missing parameter");
        };
        let Some(channel) = Self::channel(source) else {
            return self.error(-224, "Illegal parameter value");
        };
        // (peak-to-peak, max, min, average, rms, frequency)
        let (pp, max, min, avg, rms, frequency) = match channel {
            1 => (2.0, 1.0, -1.0, 0.0, std::f64::consts::FRAC_1_SQRT_2, 1e3),
            _ => (3.3, 3.3, 0.0, 1.65, 3.3 * std::f64::consts::FRAC_1_SQRT_2, 1e4),
        };
        let table = [
            ("VPP", pp),
            ("VMAX", max),
            ("VMIN", min),
            ("VAVG", avg),
            ("VRMS", rms),
            ("FREQuency", frequency),
            ("PERiod", 1.0 / frequency),
        ];
        let Some((_, value)) = table
            .iter()
            .find(|(name, _)| item.eq_ignore_ascii_case(name) || item.eq_ignore_ascii_case(&short(name)))
        else {
            return self.error(-224, "Illegal parameter value");
        };
        // Like the real instrument: a channel that is off has nothing to measure.
        Some(if self.displayed(channel) {
            number(*value).into_bytes()
        } else {
            OVERLOAD.into()
        })
    }

    fn waveform_source(&self) -> usize {
        Self::channel(self.text("WAVeform:SOURce")).unwrap_or(1)
    }

    /// (x increment, x origin, y increment, y origin) for the waveform source.
    fn scaling(&self) -> (f64, f64, f64, f64) {
        let channel = self.waveform_source();
        let timebase = self.value("TIMebase:MAIN:SCALe");
        let x_increment = timebase * DIVISIONS / POINTS as f64;
        let x_origin = self.value("TIMebase:MAIN:OFFSet") - timebase * DIVISIONS / 2.0;
        let y_increment = self.value(&format!("CHANnel{channel}:SCALe")) / COUNTS_PER_DIVISION;
        let y_origin = (self.value(&format!("CHANnel{channel}:OFFSet")) / y_increment).round();
        (x_increment, x_origin, y_increment, y_origin)
    }

    fn preamble(&self) -> Vec<u8> {
        let (x_increment, x_origin, y_increment, y_origin) = self.scaling();
        format!(
            "0,0,{POINTS},1,{},{},0,{},{y_origin},{Y_REFERENCE}",
            number(x_increment),
            number(x_origin),
            number(y_increment)
        )
        .into_bytes()
    }

    fn waveform(&self) -> Vec<u8> {
        let channel = self.waveform_source();
        let (x_increment, x_origin, y_increment, y_origin) = self.scaling();
        let samples: Vec<u8> = (0..POINTS)
            .map(|i| {
                let volts = signal(channel, x_origin + i as f64 * x_increment);
                // Signals beyond the screen clip, as an 8-bit converter does.
                ((volts / y_increment).round() + y_origin + Y_REFERENCE).clamp(0.0, 255.0) as u8
            })
            .collect();
        block::encode(&samples)
    }

    /// The screen as a PNG: graticule dots plus one trace per displayed channel.
    fn screenshot(&self) -> Vec<u8> {
        const WIDTH: usize = 480;
        const HEIGHT: usize = 320;
        let mut image = Bitmap::new(WIDTH, HEIGHT);
        let (per_x, per_y) = (WIDTH as f64 / DIVISIONS, HEIGHT as f64 / 8.0);
        for column in 0..=DIVISIONS as usize {
            for row in 0..=8 {
                for dot in 0..5 {
                    // Dotted lines along both axes of every grid intersection.
                    let x = (column as f64 * per_x) as usize;
                    let y = (row as f64 * per_y) as usize;
                    image.set((x + dot * 8).min(WIDTH - 1), y.min(HEIGHT - 1));
                    image.set(x.min(WIDTH - 1), (y + dot * 8).min(HEIGHT - 1));
                }
            }
        }
        let timebase = self.value("TIMebase:MAIN:SCALe");
        let start = self.value("TIMebase:MAIN:OFFSet") - timebase * DIVISIONS / 2.0;
        for channel in (1..=CHANNELS).filter(|&c| self.displayed(c)) {
            let scale = self.value(&format!("CHANnel{channel}:SCALe"));
            let offset = self.value(&format!("CHANnel{channel}:OFFSet"));
            let row = |x: usize| {
                let t = start + x as f64 / WIDTH as f64 * timebase * DIVISIONS;
                let divisions = (signal(channel, t) + offset) / scale;
                (HEIGHT as f64 / 2.0 - divisions * per_y).clamp(0.0, HEIGHT as f64 - 1.0) as usize
            };
            let mut previous = row(0);
            for x in 0..WIDTH {
                let y = row(x);
                image.vertical(x, previous, y);
                previous = y;
            }
        }
        block::encode(&image.to_png())
    }

    fn handle_one(&mut self, command: &str) -> Option<Vec<u8>> {
        let mut parts = command.splitn(2, char::is_whitespace);
        let header = parts.next()?;
        let argument = parts.next().unwrap_or("").trim();
        let is = |pattern: &str| header_matches(pattern, header);

        if let Some(query) = header.strip_suffix('?') {
            if let Some(index) = self.table.iter().position(|s| header_matches(&s.pattern, query)) {
                return Some(self.get(index));
            }
        } else if let Some(index) = self.table.iter().position(|s| header_matches(&s.pattern, header)) {
            return self.set(index, argument);
        }

        if is("*IDN?") {
            Some("hardware-mcp,SIM-SCOPE,SIM0002,0.1".into())
        } else if is("*OPC?") {
            Some("1".into())
        } else if is("*RST") {
            self.reset();
            None
        } else if is("*CLS") {
            self.errors.clear();
            None
        } else if is("SYSTem:ERRor?") || is("SYSTem:ERRor:NEXT?") {
            Some(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{message}\"").into_bytes(),
                None => "0,\"No error\"".into(),
            })
        } else if is("RUN") {
            self.running = true;
            None
        } else if is("STOP") {
            self.running = false;
            None
        } else if is("SINGle") {
            // The simulated signal always triggers, so a single shot completes at once.
            self.running = false;
            self.values.insert("TRIGger:SWEep".into(), "SING".into());
            None
        } else if is("AUToscale") {
            for (key, value) in [
                ("CHANnel1:DISPlay", "1"),
                ("CHANnel1:SCALe", "0.5"),
                ("CHANnel1:OFFSet", "0"),
                ("CHANnel2:DISPlay", "1"),
                ("CHANnel2:SCALe", "1"),
                ("CHANnel2:OFFSet", "-1.65"),
                ("TIMebase:MAIN:SCALe", "0.0002"),
                ("TIMebase:MAIN:OFFSet", "0"),
            ] {
                self.values.insert(key.into(), value.into());
            }
            self.running = true;
            None
        } else if is("TRIGger:STATus?") {
            Some(if self.running { "TD" } else { "STOP" }.into())
        } else if is("MEASure:ITEM?") {
            self.measure(argument)
        } else if is("WAVeform:PREamble?") {
            Some(self.preamble())
        } else if is("WAVeform:DATA?") {
            Some(self.waveform())
        } else if is("DISPlay:DATA?") {
            Some(self.screenshot())
        } else {
            self.error(-113, "Undefined header")
        }
    }
}

impl Instrument for SimScope {
    fn handle(&mut self, message: &str) -> Option<Vec<u8>> {
        // One command per message keeps binary responses unambiguous.
        self.handle_one(message.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(scope: &mut SimScope, message: &str) -> Option<String> {
        scope
            .handle(message)
            .map(|bytes| String::from_utf8(bytes).unwrap())
    }

    fn value(scope: &mut SimScope, message: &str) -> f64 {
        ask(scope, message).unwrap().parse().unwrap()
    }

    #[test]
    fn settings_round_trip_in_short_and_long_form() {
        let mut scope = SimScope::default();
        assert_eq!(value(&mut scope, ":CHAN1:SCAL?"), 1.0);
        assert_eq!(ask(&mut scope, ":CHANnel1:SCALe 0.2"), None);
        assert_eq!(value(&mut scope, ":channel1:scale?"), 0.2);
        ask(&mut scope, ":TRIG:EDGE:SLOP NEGative");
        assert_eq!(ask(&mut scope, ":TRIGger:EDGe:SLOPe?").unwrap(), "NEG");
        ask(&mut scope, ":CHAN2:DISP ON");
        assert_eq!(ask(&mut scope, ":CHAN2:DISP?").unwrap(), "1");
        ask(&mut scope, "*RST");
        assert_eq!(value(&mut scope, ":CHAN1:SCAL?"), 1.0);
        assert_eq!(ask(&mut scope, ":CHAN2:DISP?").unwrap(), "0");
    }

    #[test]
    fn bad_arguments_queue_errors() {
        let mut scope = SimScope::default();
        ask(&mut scope, ":CHAN1:SCAL 0");
        assert!(ask(&mut scope, ":SYST:ERR?").unwrap().starts_with("-222"));
        ask(&mut scope, ":CHAN1:COUP SIDEWAYS");
        assert!(ask(&mut scope, ":SYST:ERR?").unwrap().starts_with("-224"));
        ask(&mut scope, ":CHAN3:SCAL 1");
        assert!(ask(&mut scope, ":SYST:ERR?").unwrap().starts_with("-113"));
        assert!(ask(&mut scope, ":SYST:ERR?").unwrap().starts_with('0'));
    }

    #[test]
    fn measurements_follow_the_signals() {
        let mut scope = SimScope::default();
        assert_eq!(value(&mut scope, ":MEAS:ITEM? VPP,CHAN1"), 2.0);
        assert_eq!(value(&mut scope, ":MEASure:ITEM? FREQuency,CHANnel1"), 1000.0);
        // Channel 2 is off until enabled.
        assert_eq!(ask(&mut scope, ":MEAS:ITEM? VMAX,CHAN2").unwrap(), OVERLOAD);
        ask(&mut scope, ":CHAN2:DISP ON");
        assert_eq!(value(&mut scope, ":MEAS:ITEM? VMAX,CHAN2"), 3.3);
    }

    #[test]
    fn waveform_bytes_decode_back_to_the_signal() {
        let mut scope = SimScope::default();
        let preamble: Vec<f64> = ask(&mut scope, ":WAV:PRE?")
            .unwrap()
            .split(',')
            .map(|f| f.parse().unwrap())
            .collect();
        let (x_increment, x_origin) = (preamble[4], preamble[5]);
        let (y_increment, y_origin, y_reference) = (preamble[7], preamble[8], preamble[9]);
        let samples = block::parse(&scope.handle(":WAV:DATA?").unwrap()).unwrap();
        assert_eq!(samples.len(), POINTS);
        for (i, &byte) in samples.iter().enumerate().step_by(37) {
            let volts = (f64::from(byte) - y_origin - y_reference) * y_increment;
            let expected = signal(1, x_origin + i as f64 * x_increment);
            assert!(
                (volts - expected).abs() <= y_increment,
                "sample {i}: {volts} vs {expected}"
            );
        }
    }

    #[test]
    fn screenshot_is_a_png_with_a_trace() {
        let mut scope = SimScope::default();
        let png = block::parse(&scope.handle(":DISP:DATA? ON,OFF,PNG").unwrap()).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 10_000 && png.len() < 40_000, "{}", png.len());
    }

    #[test]
    fn run_control() {
        let mut scope = SimScope::default();
        assert_eq!(ask(&mut scope, ":TRIG:STAT?").unwrap(), "TD");
        ask(&mut scope, ":STOP");
        assert_eq!(ask(&mut scope, ":TRIG:STAT?").unwrap(), "STOP");
        ask(&mut scope, ":RUN");
        assert_eq!(ask(&mut scope, ":TRIG:STAT?").unwrap(), "TD");
    }
}
