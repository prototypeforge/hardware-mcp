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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
            value: (!overload).then_some(raw),
            unit: unit.to_string(),
            overload,
        }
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
}
