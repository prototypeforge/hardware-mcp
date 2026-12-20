//! A simulated vector network analyzer with a NanoVNA-style serial shell:
//! commands end with a carriage return, are echoed, and are followed by their
//! output and a `ch> ` prompt. The device under test is a band-pass filter.

use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

pub const PROMPT: &str = "ch> ";
const MIN_HZ: u64 = 50_000;
const MAX_HZ: u64 = 2_700_000_000;
const MAX_POINTS: usize = 101;
/// The simulated filter: center frequency and quality factor.
const CENTER_HZ: f64 = 100e6;
const Q: f64 = 10.0;

/// S11 and S21 of a lossless single-resonator band-pass filter.
pub(crate) fn filter(frequency: f64) -> ([f64; 2], [f64; 2]) {
    let detuning = Q * (frequency / CENTER_HZ - CENTER_HZ / frequency);
    let denominator = 1.0 + detuning * detuning;
    // S21 = 1 / (1 + jx), S11 = jx / (1 + jx).
    let s21 = [1.0 / denominator, -detuning / denominator];
    let s11 = [detuning * detuning / denominator, detuning / denominator];
    (s11, s21)
}

struct Analyzer {
    start: u64,
    stop: u64,
    points: usize,
}

impl Analyzer {
    fn frequencies(&self) -> Vec<f64> {
        let (start, stop) = (self.start as f64, self.stop as f64);
        (0..self.points)
            .map(|i| match self.points {
                1 => start,
                n => start + (stop - start) * i as f64 / (n - 1) as f64,
            })
            .collect()
    }

    /// Run one command line and return its output lines.
    fn handle(&mut self, line: &str) -> Vec<String> {
        let mut words = line.split_whitespace();
        let Some(command) = words.next() else {
            return Vec::new();
        };
        let arguments: Vec<&str> = words.collect();
        let frequency = |text: &str| text.parse::<u64>().ok().filter(|f| (MIN_HZ..=MAX_HZ).contains(f));
        match (command, arguments.as_slice()) {
            ("version", []) => vec!["0.1".into()],
            ("info", []) => vec!["SIM-VNA".into()],
            ("pause" | "resume", []) => Vec::new(),
            ("sweep", []) => vec![format!("{} {} {}", self.start, self.stop, self.points)],
            ("sweep", [what, value]) => {
                let Ok(value) = value.parse::<u64>() else {
                    return vec!["usage: sweep {start|stop|center|span|cw} {freq(Hz)}".into()];
                };
                let (center, span) = ((self.start + self.stop) / 2, self.stop - self.start);
                let (start, stop) = match *what {
                    "start" => (value, self.stop.max(value)),
                    "stop" => (self.start.min(value), value),
                    "center" => (value.saturating_sub(span / 2), value + span / 2),
                    "span" => (center.saturating_sub(value / 2), center + value / 2),
                    "cw" => (value, value),
                    _ => return vec!["usage: sweep {start|stop|center|span|cw} {freq(Hz)}".into()],
                };
                (self.start, self.stop) = (start.clamp(MIN_HZ, MAX_HZ), stop.clamp(MIN_HZ, MAX_HZ));
                Vec::new()
            }
            ("frequencies", []) => self.frequencies().iter().map(|f| format!("{f:.0}")).collect(),
            ("data", [] | ["0"] | ["1"]) => {
                let transmission = arguments == ["1"];
                self.frequencies()
                    .iter()
                    .map(|f| {
                        let (s11, s21) = filter(*f);
                        let p = if transmission { s21 } else { s11 };
                        format!("{:.6} {:.6}", p[0], p[1])
                    })
                    .collect()
            }
            ("scan", [start, stop, rest @ ..]) if rest.len() <= 2 => {
                let points = rest.first().map_or(Some(MAX_POINTS), |p| p.parse().ok());
                let mask = rest.get(1).map_or(Some(0u8), |m| m.parse().ok());
                let (Some(start), Some(stop), Some(points), Some(mask)) =
                    (frequency(start), frequency(stop), points, mask)
                else {
                    return vec!["usage: scan {start(Hz)} {stop(Hz)} [points] [outmask]".into()];
                };
                if start > stop || !(1..=MAX_POINTS).contains(&points) {
                    return vec!["frequency range is invalid".into()];
                }
                (self.start, self.stop, self.points) = (start, stop, points);
                if mask == 0 {
                    return Vec::new();
                }
                self.frequencies()
                    .iter()
                    .map(|f| {
                        let (s11, s21) = filter(*f);
                        // Fields are separated by spaces, with one trailing, as on the device.
                        let mut line = String::new();
                        if mask & 1 != 0 {
                            line.push_str(&format!("{f:.0} "));
                        }
                        if mask & 2 != 0 {
                            line.push_str(&format!("{:.6} {:.6} ", s11[0], s11[1]));
                        }
                        if mask & 4 != 0 {
                            line.push_str(&format!("{:.6} {:.6} ", s21[0], s21[1]));
                        }
                        line
                    })
                    .collect()
            }
            ("scan", _) => vec!["usage: scan {start(Hz)} {stop(Hz)} [points] [outmask]".into()],
            _ => vec![format!("{command}?")],
        }
    }
}

async fn serve(mut stream: DuplexStream) -> std::io::Result<()> {
    let mut analyzer = Analyzer {
        start: MIN_HZ,
        stop: 900_000_000,
        points: MAX_POINTS,
    };
    let mut line = Vec::new();
    loop {
        let byte = stream.read_u8().await?;
        if byte != b'\r' {
            // Like the device, ignore other control characters (a stray line feed).
            if byte >= 0x20 {
                line.push(byte);
            }
            continue;
        }
        let text = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
        let mut reply = format!("{text}\r\n");
        for output in analyzer.handle(&text) {
            reply.push_str(&output);
            reply.push_str("\r\n");
        }
        reply.push_str(PROMPT);
        stream.write_all(reply.as_bytes()).await?;
    }
}

/// Start a simulated analyzer and return the serial line to it.
/// Must be called from within a tokio runtime; the analyzer stops when the line is dropped.
pub fn connect() -> BoxStream {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let _ = serve(theirs).await;
    });
    Box::new(ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyzer() -> Analyzer {
        Analyzer {
            start: MIN_HZ,
            stop: 900_000_000,
            points: MAX_POINTS,
        }
    }

    #[test]
    fn the_filter_passes_its_center_and_reflects_the_rest() {
        let (s11, s21) = filter(CENTER_HZ);
        assert!(s11[0].hypot(s11[1]) < 1e-9 && (s21[0] - 1.0).abs() < 1e-9);
        let (s11, s21) = filter(CENTER_HZ * 3.0);
        assert!(s11[0].hypot(s11[1]) > 0.99 && s21[0].hypot(s21[1]) < 0.1);
        // Lossless: reflected and transmitted power add up to one.
        for f in [60e6, 95e6, 100e6, 110e6, 500e6] {
            let (s11, s21) = filter(f);
            let power = s11[0].powi(2) + s11[1].powi(2) + s21[0].powi(2) + s21[1].powi(2);
            assert!((power - 1.0).abs() < 1e-9, "{f}: {power}");
        }
    }

    #[test]
    fn scan_prints_what_the_mask_asks_for() {
        let mut vna = analyzer();
        assert!(
            vna.handle("scan 90000000 110000000 3").is_empty(),
            "no mask, no output"
        );
        assert_eq!(vna.handle("sweep"), ["90000000 110000000 3"]);
        let lines = vna.handle("scan 90000000 110000000 3 7");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "100000000 0.000000 0.000000 1.000000 -0.000000 ");
        assert_eq!(
            vna.handle("scan 90000000 110000000 3 1"),
            ["90000000 ", "100000000 ", "110000000 "]
        );
        assert_eq!(vna.handle("frequencies"), ["90000000", "100000000", "110000000"]);
        assert_eq!(vna.handle("data 1")[1], "1.000000 -0.000000");
    }

    #[test]
    fn mistakes_are_answered_like_the_device_does() {
        let mut vna = analyzer();
        assert_eq!(vna.handle("bogus 1"), ["bogus?"]);
        assert!(vna.handle("scan 1 2")[0].starts_with("usage:"));
        assert_eq!(
            vna.handle("scan 200000000 100000000"),
            ["frequency range is invalid"]
        );
        assert_eq!(
            vna.handle("scan 100000 200000 102"),
            ["frequency range is invalid"]
        );
        assert!(vna.handle("sweep start fast")[0].starts_with("usage:"));
        assert!(vna.handle("").is_empty());
    }

    #[test]
    fn the_continuous_sweep_can_be_moved() {
        let mut vna = analyzer();
        vna.handle("sweep start 1000000");
        vna.handle("sweep stop 3000000");
        assert_eq!(vna.handle("sweep"), ["1000000 3000000 101"]);
        vna.handle("sweep center 10000000");
        assert_eq!(vna.handle("sweep"), ["9000000 11000000 101"]);
        vna.handle("sweep span 4000000");
        assert_eq!(vna.handle("sweep"), ["8000000 12000000 101"]);
        vna.handle("sweep cw 5000000");
        assert_eq!(vna.handle("sweep"), ["5000000 5000000 101"]);
    }
}
