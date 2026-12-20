//! Shared types used by every layer of hardware-mcp.

use serde::{Deserialize, Serialize};

/// Result alias used across the workspace.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors surfaced to frontends. Messages are written to be readable by a model.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("invalid address: {0}")]
    InvalidAddress(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("timed out after {0} ms waiting for the instrument")]
    Timeout(u64),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("instrument reported an error: {}", format_instrument_errors(.0))]
    Instrument(Vec<InstrumentError>),
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("denied by policy: {0}")]
    PolicyDenied(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("driver error: {0}")]
    Driver(String),
}

fn format_instrument_errors(errors: &[InstrumentError]) -> String {
    errors
        .iter()
        .map(|e| format!("{} \"{}\"", e.code, e.message))
        .collect::<Vec<_>>()
        .join("; ")
}

/// One entry of an instrument's error queue (`SYST:ERR?`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstrumentError {
    pub code: i32,
    pub message: String,
}

/// Who a device says it is, as reported by `*IDN?`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub manufacturer: String,
    pub model: String,
    pub serial: String,
    pub firmware: String,
}

impl Identity {
    /// Parse an IEEE 488.2 `*IDN?` response: four comma-separated fields.
    /// Missing trailing fields are tolerated because real devices omit them.
    pub fn parse_idn(response: &str) -> Result<Self> {
        let mut fields = response.trim().splitn(4, ',').map(|f| f.trim().to_string());
        let manufacturer = fields.next().unwrap_or_default();
        let model = fields.next().unwrap_or_default();
        if manufacturer.is_empty() || model.is_empty() {
            return Err(Error::Protocol(format!(
                "unexpected *IDN? response: {response:?}"
            )));
        }
        Ok(Self {
            manufacturer,
            model,
            serial: fields.next().unwrap_or_default(),
            firmware: fields.next().unwrap_or_default(),
        })
    }
}

/// Instrument classes, in the spirit of the IVI class specifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    Multimeter,
    Oscilloscope,
    PowerSupply,
    Vna,
    SignalGenerator,
    SpectrumAnalyzer,
    ElectronicLoad,
    /// No class capabilities; raw access only.
    Generic,
}

/// How much harm a command can do. Drives the safety policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyClass {
    Read,
    Configure,
    Actuate,
    Dangerous,
}

/// SCPI instruments return 9.9E37 (or larger) to signal overload / no reading.
pub const SCPI_OVERLOAD: f64 = 9.9e37;

/// A single measured value. Never a bare number: the unit always travels with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reading {
    pub quantity: String,
    /// The channel measured, for instruments that measure per channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    /// `None` when the instrument reported overload (input beyond range).
    pub value: Option<f64>,
    pub unit: String,
    pub overload: bool,
}

impl Reading {
    pub fn new(quantity: &str, raw: f64, unit: &str) -> Self {
        let overload = !raw.is_finite() || raw.abs() >= SCPI_OVERLOAD;
        Self {
            quantity: quantity.to_string(),
            channel: None,
            value: (!overload).then_some(raw),
            unit: unit.to_string(),
            overload,
        }
    }
}

/// A captured trace: evenly spaced samples in physical units.
#[derive(Debug, Clone, PartialEq)]
pub struct Waveform {
    /// Unit of the samples, e.g. `V`.
    pub unit: String,
    /// Time between samples, in seconds.
    pub x_increment: f64,
    /// Time of the first sample relative to the trigger, in seconds.
    pub x_origin: f64,
    pub samples: Vec<f64>,
}

/// Summary of a waveform, small enough to hand to a model.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WaveformStats {
    pub points: usize,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub rms: f64,
    pub peak_to_peak: f64,
    /// Estimated from mean crossings; `None` when the trace shows fewer than two cycles.
    pub frequency_estimate_hz: Option<f64>,
}

impl Waveform {
    pub fn duration(&self) -> f64 {
        self.x_increment * self.samples.len().saturating_sub(1) as f64
    }

    pub fn stats(&self) -> Option<WaveformStats> {
        let n = self.samples.len();
        if n == 0 {
            return None;
        }
        let (mut min, mut max, mut sum, mut squares) = (f64::INFINITY, f64::NEG_INFINITY, 0.0, 0.0);
        for &v in &self.samples {
            min = min.min(v);
            max = max.max(v);
            sum += v;
            squares += v * v;
        }
        let mean = sum / n as f64;
        Some(WaveformStats {
            points: n,
            min,
            max,
            mean,
            rms: (squares / n as f64).sqrt(),
            peak_to_peak: max - min,
            frequency_estimate_hz: self.frequency_estimate(mean, max - min),
        })
    }

    /// Frequency from the spacing of rising crossings of the mean, with
    /// hysteresis so noise around the mean is not counted as extra cycles.
    fn frequency_estimate(&self, mean: f64, peak_to_peak: f64) -> Option<f64> {
        let band = peak_to_peak * 0.1;
        if band <= 0.0 || self.x_increment <= 0.0 {
            return None;
        }
        let mut armed = false;
        let mut crossings = Vec::new();
        for (i, &v) in self.samples.iter().enumerate() {
            if v < mean - band {
                armed = true;
            } else if armed && v > mean + band {
                armed = false;
                crossings.push(i);
            }
        }
        let (first, last) = (*crossings.first()?, *crossings.last()?);
        let cycles = crossings.len() - 1;
        (cycles >= 1).then(|| cycles as f64 / ((last - first) as f64 * self.x_increment))
    }

    /// At most `max_points` samples spread evenly over the trace, as (time, value).
    pub fn preview(&self, max_points: usize) -> Vec<(f64, f64)> {
        let n = self.samples.len();
        if n == 0 || max_points == 0 {
            return Vec::new();
        }
        let step = n.div_ceil(max_points).max(1);
        (0..n)
            .step_by(step)
            .map(|i| (self.x_origin + i as f64 * self.x_increment, self.samples[i]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_idn() {
        let id = Identity::parse_idn("Keysight Technologies,34465A,MY12345678,A.03.01\n").unwrap();
        assert_eq!(id.manufacturer, "Keysight Technologies");
        assert_eq!(id.model, "34465A");
        assert_eq!(id.serial, "MY12345678");
        assert_eq!(id.firmware, "A.03.01");
    }

    #[test]
    fn tolerates_short_idn_and_rejects_garbage() {
        assert_eq!(Identity::parse_idn("ACME,X1").unwrap().serial, "");
        assert!(Identity::parse_idn("hello").is_err());
    }

    #[test]
    fn overload_has_no_value() {
        let r = Reading::new("voltage_dc", 9.9e37, "V");
        assert!(r.overload && r.value.is_none());
        assert_eq!(Reading::new("voltage_dc", 3.3, "V").value, Some(3.3));
    }

    fn sine(cycles: f64, points: usize) -> Waveform {
        let samples = (0..points)
            .map(|i| 1.0 + 2.0 * (std::f64::consts::TAU * cycles * i as f64 / points as f64).sin())
            .collect();
        Waveform {
            unit: "V".into(),
            x_increment: 1e-6,
            x_origin: -6e-4,
            samples,
        }
    }

    #[test]
    fn waveform_stats() {
        let stats = sine(6.0, 1200).stats().unwrap();
        assert_eq!(stats.points, 1200);
        assert!((stats.min + 1.0).abs() < 1e-3 && (stats.max - 3.0).abs() < 1e-3);
        assert!((stats.mean - 1.0).abs() < 1e-9);
        assert!((stats.peak_to_peak - 4.0).abs() < 1e-3);
        assert!(
            (stats.rms - 3f64.sqrt()).abs() < 1e-6,
            "rms of 1 + 2 sin is sqrt(3)"
        );
        // 6 cycles in 1200 us is 5 kHz.
        let f = stats.frequency_estimate_hz.unwrap();
        assert!((f - 5000.0).abs() < 50.0, "{f}");
    }

    #[test]
    fn frequency_needs_two_cycles_and_a_signal() {
        assert!(sine(0.7, 1200).stats().unwrap().frequency_estimate_hz.is_none());
        let flat = Waveform {
            unit: "V".into(),
            x_increment: 1e-6,
            x_origin: 0.0,
            samples: vec![3.3; 100],
        };
        let stats = flat.stats().unwrap();
        assert!(stats.frequency_estimate_hz.is_none());
        assert_eq!(stats.peak_to_peak, 0.0);
        let empty = Waveform {
            samples: vec![],
            ..flat
        };
        assert!(empty.stats().is_none());
        assert!(empty.preview(10).is_empty());
    }

    #[test]
    fn preview_is_bounded_and_spans_the_trace() {
        let wave = sine(6.0, 1200);
        let preview = wave.preview(50);
        assert!(preview.len() <= 50 && preview.len() >= 40, "{}", preview.len());
        assert_eq!(preview[0], (-6e-4, wave.samples[0]));
        assert!(preview.last().unwrap().0 > 5e-4);
        assert_eq!(wave.preview(5000).len(), 1200, "never more points than samples");
    }
}
