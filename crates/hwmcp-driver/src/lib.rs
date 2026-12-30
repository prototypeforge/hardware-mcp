//! Driver descriptors and the registry that matches them to devices.
//!
//! A descriptor is a TOML file that maps an instrument's functions to typed,
//! documented commands and declares which class capabilities (measure,
//! waveform capture, screenshot) it implements. See `drivers/` for examples.

use std::path::Path;
use std::sync::Arc;

use hwmcp_core::{
    DeviceClass, Error, Identity, PowerTrace, Result, SParameter, SafetyClass, Spectrum, Sweep, Waveform,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub mod command;
pub mod value;

pub use command::{Command, Operation, Plan, Template};
pub use value::{Channels, DashboardTag};

// `BUILTIN`: the descriptors compiled into the binary, every `*.toml` below
// `drivers/`, found by the build script. More can be loaded from a directory.
include!(concat!(env!("OUT_DIR"), "/library.rs"));

/// How much a driver can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Every command has run on the real product.
    Verified,
    /// Some of its commands have run on the real product.
    PartlyVerified,
    /// Has not run on the real product.
    Untested,
    /// Targets a simulated instrument.
    Simulated,
}

impl Status {
    /// As it is written in a descriptor.
    pub fn name(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::PartlyVerified => "partly_verified",
            Self::Untested => "untested",
            Self::Simulated => "simulated",
        }
    }
}

/// How much of the instrument's command set the driver maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    /// Every documented function.
    Full,
    /// The commonly used functions; the rest needs `raw`.
    #[default]
    Partial,
}

/// The language the instrument speaks. It decides how templates are read:
/// SCPI text, the Modbus register dialect (`REG? 10 x100`), or shell commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(into = "String")]
pub enum Protocol {
    Scpi,
    Modbus,
    Shell,
    /// The text façade of a device's adapter in `hwmcp-devices`, by its protocol name.
    Device(&'static str),
}

impl Protocol {
    /// The name descriptors use for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Scpi => "scpi",
            Self::Modbus => "modbus",
            Self::Shell => "shell",
            Self::Device(name) => name,
        }
    }
}

impl TryFrom<String> for Protocol {
    type Error = String;

    fn try_from(name: String) -> std::result::Result<Self, String> {
        let general = [Self::Scpi, Self::Modbus, Self::Shell];
        if let Some(protocol) = general.into_iter().find(|p| p.name() == name) {
            return Ok(protocol);
        }
        if let Some(adapter) = hwmcp_devices::speaking(&name) {
            return Ok(Self::Device(adapter.protocol()));
        }
        let known: Vec<_> = general
            .iter()
            .map(|p| p.name())
            .chain(hwmcp_devices::ADAPTERS.iter().map(|a| a.protocol()))
            .collect();
        Err(format!(
            "unknown protocol {name:?}, expected one of {}",
            known.join(", ")
        ))
    }
}

impl<'de> Deserialize<'de> for Protocol {
    fn deserialize<D: serde::Deserializer<'de>>(source: D) -> std::result::Result<Self, D::Error> {
        Self::try_from(String::deserialize(source)?).map_err(serde::de::Error::custom)
    }
}

impl From<Protocol> for String {
    fn from(protocol: Protocol) -> Self {
        protocol.name().into()
    }
}

/// How an instrument without `*IDN?` is identified. Each field is either a
/// query in the driver's protocol (its header ends in `?`) or a fixed text.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identify {
    pub manufacturer: String,
    pub model: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    pub firmware: String,
}

impl Identify {
    /// The fields in `*IDN?` order.
    pub fn fields(&self) -> [&str; 4] {
        [&self.manufacturer, &self.model, &self.serial, &self.firmware]
    }
}

/// How a serial shell talks; see `hwmcp_protocol::shell`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    /// What the device prints when it is ready for a command.
    pub prompt: String,
    /// What ends a command line.
    #[serde(default = "carriage_return")]
    pub terminator: String,
    /// Whether the device repeats the command line before its output.
    #[serde(default)]
    pub echo: bool,
    /// A one-line output with this ending means "unknown command".
    #[serde(default)]
    pub error_suffix: String,
}

fn carriage_return() -> String {
    "\r".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDescriptor {
    driver: RawMeta,
    #[serde(default, rename = "match")]
    matches: Vec<RawMatch>,
    identify: Option<Identify>,
    shell: Option<Shell>,
    #[serde(default)]
    topology: RawTopology,
    #[serde(default)]
    capability: RawCapabilities,
    #[serde(default)]
    command: Vec<command::RawCommand>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMeta {
    id: String,
    name: String,
    class: Vec<DeviceClass>,
    protocol: Protocol,
    status: Status,
    #[serde(default)]
    coverage: Coverage,
    /// Free-form remarks: manual revision, firmware caveats, known gaps.
    #[serde(default)]
    notes: String,
    #[serde(default)]
    fallback: bool,
    /// Sample `*IDN?` responses this driver must claim. They make the descriptor
    /// self-testing: the loader checks them and the test suite replays them.
    #[serde(default)]
    idn_examples: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMatch {
    idn: RawIdn,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdn {
    manufacturer: String,
    model: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTopology {
    channel: Option<Channels>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCapabilities {
    #[serde(default)]
    measure: Vec<Measure>,
    waveform: Option<RawWaveform>,
    screenshot: Option<Screenshot>,
    sweep: Option<RawSweep>,
    spectrum: Option<RawSpectrum>,
    print: Option<RawPrint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrint {
    /// The command that prints: an action with one `bytes` argument, which gets
    /// the label as rows of dots across the head.
    command: String,
    /// Dots across the print head.
    head_dots: u32,
    dots_per_mm: u32,
    /// The edge of the label, as it is read, that leaves the printer first.
    #[serde(default)]
    leading: LeadingEdge,
    /// Label lengths along the feed, in millimetres.
    default_length_mm: u32,
    min_length_mm: u32,
    max_length_mm: u32,
    #[serde(default = "one")]
    max_copies: u32,
}

fn one() -> u32 {
    1
}

/// The edge of the label, as it is read, that leaves the printer first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadingEdge {
    #[default]
    Left,
    Right,
}

/// Label printing capability: the `print_label` tool.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintCapability {
    /// Id of the command that prints.
    pub command: String,
    /// Name of its one argument.
    pub argument: String,
    pub head_dots: u32,
    pub dots_per_mm: u32,
    pub leading: LeadingEdge,
    pub default_length_mm: u32,
    pub min_length_mm: u32,
    pub max_length_mm: u32,
    pub max_copies: u32,
}

impl PrintCapability {
    /// The label's size in dots, along the feed and across the head, for a
    /// length in millimetres; the default length if none is given.
    pub fn dots(&self, length_mm: Option<u32>) -> Result<(usize, usize)> {
        let length = length_mm.unwrap_or(self.default_length_mm);
        if !(self.min_length_mm..=self.max_length_mm).contains(&length) {
            return Err(Error::Unsupported(format!(
                "this printer takes labels {} to {} mm long, got {length} mm",
                self.min_length_mm, self.max_length_mm
            )));
        }
        Ok(((length * self.dots_per_mm) as usize, self.head_dots as usize))
    }

    /// Check a number of copies; one if none is given.
    pub fn copies(&self, copies: Option<u32>) -> Result<u32> {
        let copies = copies.unwrap_or(1);
        if !(1..=self.max_copies).contains(&copies) {
            return Err(Error::Unsupported(format!(
                "one call prints 1 to {} copies, got {copies}",
                self.max_copies
            )));
        }
        Ok(copies)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpectrum {
    /// Query that scans once; takes `{start}`, `{stop}` (hertz) and `{passes}`.
    query: String,
    decoder: SpectrumDecoder,
    /// The traces the query returns, in order: `["peak", "average"]`.
    traces: Vec<String>,
    min_frequency: f64,
    max_frequency: f64,
    /// Width of one frequency bin, in hertz.
    resolution: f64,
    default_passes: u32,
    max_passes: u32,
    #[serde(default = "sweep_timeout")]
    timeout_ms: u64,
    /// Set to false for receivers whose levels are indications, not calibrated power.
    #[serde(default = "yes")]
    calibrated: bool,
}

/// How the text of a spectrum scan becomes numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpectrumDecoder {
    /// One line per frequency: the frequency in hertz, then one level in dBm per trace.
    FrequencyLevels,
}

/// Spectrum scan capability: power against frequency.
#[derive(Debug)]
pub struct SpectrumCapability {
    query: Template,
    pub decoder: SpectrumDecoder,
    pub traces: Vec<String>,
    pub min_frequency: f64,
    pub max_frequency: f64,
    pub resolution: f64,
    pub default_passes: u32,
    pub max_passes: u32,
    pub timeout: std::time::Duration,
    pub calibrated: bool,
}

impl SpectrumCapability {
    /// The query for one scan, after checking it against the instrument's range.
    pub fn query(&self, start: f64, stop: f64, passes: Option<u32>) -> Result<String> {
        let passes = passes.unwrap_or(self.default_passes);
        let (low, high) = (self.min_frequency, self.max_frequency);
        if !(start.is_finite() && stop.is_finite()) || start < low || stop > high || start >= stop {
            return Err(Error::Unsupported(format!(
                "a spectrum scan needs {low} Hz <= start < stop <= {high} Hz, got {start} to {stop}"
            )));
        }
        if !(1..=self.max_passes).contains(&passes) {
            return Err(Error::Unsupported(format!(
                "a spectrum scan takes 1 to {} passes, got {passes}",
                self.max_passes
            )));
        }
        Ok(self.query.fill(&[
            ("start".to_string(), format!("{}", start.round())),
            ("stop".to_string(), format!("{}", stop.round())),
            ("passes".to_string(), passes.to_string()),
        ]))
    }

    pub fn decode(&self, text: &str) -> Result<Spectrum> {
        let SpectrumDecoder::FrequencyLevels = self.decoder;
        let mut spectrum = Spectrum {
            frequencies: Vec::new(),
            traces: self
                .traces
                .iter()
                .map(|name| PowerTrace {
                    name: name.clone(),
                    dbm: Vec::new(),
                })
                .collect(),
        };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let fields: Vec<f64> = line
                .split_whitespace()
                .map(|f| f.parse().unwrap_or(f64::NAN))
                .collect();
            if fields.len() != 1 + self.traces.len() || fields.iter().any(|f| !f.is_finite()) {
                return Err(Error::Protocol(format!(
                    "expected a frequency and {} level(s) per line, got {line:?}",
                    self.traces.len()
                )));
            }
            if spectrum.frequencies.last().is_some_and(|last| fields[0] <= *last) {
                return Err(Error::Protocol(format!(
                    "the frequencies of a spectrum must ascend, got {line:?} out of order"
                )));
            }
            spectrum.frequencies.push(fields[0]);
            for (trace, level) in spectrum.traces.iter_mut().zip(&fields[1..]) {
                trace.dbm.push(*level);
            }
        }
        if spectrum.frequencies.is_empty() {
            return Err(Error::Protocol("the scan returned no data".into()));
        }
        Ok(spectrum)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSweep {
    /// Query that runs one sweep; takes `{start}`, `{stop}` (hertz) and `{points}`.
    query: String,
    decoder: SweepDecoder,
    /// The parameters the query returns, in order: `["S11", "S21"]`.
    parameters: Vec<String>,
    min_frequency: f64,
    max_frequency: f64,
    #[serde(default = "two")]
    min_points: u32,
    max_points: u32,
    default_points: u32,
    /// A sweep takes longer than an ordinary reply.
    #[serde(default = "sweep_timeout")]
    timeout_ms: u64,
    /// Whether the data comes with the instrument's calibration applied.
    /// Set to false for devices that hand out raw, uncorrected measurements.
    #[serde(default = "yes")]
    calibrated: bool,
}

fn yes() -> bool {
    true
}

fn two() -> u32 {
    2
}

fn sweep_timeout() -> u64 {
    20_000
}

/// How the text of a sweep becomes numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepDecoder {
    /// One line per point: the frequency in hertz, then a real and an
    /// imaginary part for each parameter, separated by spaces.
    FrequencyPairs,
}

/// Frequency sweep capability of a network analyzer.
#[derive(Debug)]
pub struct SweepCapability {
    query: Template,
    pub decoder: SweepDecoder,
    pub parameters: Vec<String>,
    pub min_frequency: f64,
    pub max_frequency: f64,
    pub min_points: u32,
    pub max_points: u32,
    pub default_points: u32,
    pub timeout: std::time::Duration,
    /// False when the instrument hands out raw data without its calibration.
    pub calibrated: bool,
}

impl SweepCapability {
    /// The query for one sweep, after checking it against the instrument's range.
    pub fn query(&self, start: f64, stop: f64, points: Option<u32>) -> Result<String> {
        let points = points.unwrap_or(self.default_points);
        let (low, high) = (self.min_frequency, self.max_frequency);
        if !(start.is_finite() && stop.is_finite()) || start < low || stop > high || start >= stop {
            return Err(Error::Unsupported(format!(
                "a sweep needs {low} Hz <= start < stop <= {high} Hz, got {start} to {stop}"
            )));
        }
        if !(self.min_points..=self.max_points).contains(&points) {
            return Err(Error::Unsupported(format!(
                "a sweep takes {} to {} points, got {points}",
                self.min_points, self.max_points
            )));
        }
        Ok(self.query.fill(&[
            ("start".to_string(), format!("{}", start.round())),
            ("stop".to_string(), format!("{}", stop.round())),
            ("points".to_string(), points.to_string()),
        ]))
    }

    pub fn decode(&self, text: &str) -> Result<Sweep> {
        let SweepDecoder::FrequencyPairs = self.decoder;
        let mut sweep = Sweep {
            frequencies: Vec::new(),
            parameters: self
                .parameters
                .iter()
                .map(|name| SParameter {
                    name: name.clone(),
                    points: Vec::new(),
                })
                .collect(),
        };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let fields: Vec<f64> = line
                .split_whitespace()
                .map(|f| f.parse().unwrap_or(f64::NAN))
                .collect();
            if fields.len() != 1 + 2 * self.parameters.len() || fields.iter().any(|f| !f.is_finite()) {
                return Err(Error::Protocol(format!(
                    "expected a frequency and {} complex values per line, got {line:?}",
                    self.parameters.len()
                )));
            }
            sweep.frequencies.push(fields[0]);
            for (parameter, pair) in sweep.parameters.iter_mut().zip(fields[1..].as_chunks::<2>().0) {
                parameter.points.push(*pair);
            }
        }
        if sweep.frequencies.is_empty() {
            return Err(Error::Protocol("the sweep returned no points".into()));
        }
        Ok(sweep)
    }
}

/// One measurable quantity and the query that returns it. The query may
/// contain `{channel}` for instruments that measure per channel.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measure {
    pub quantity: String,
    pub unit: String,
    pub query: String,
    #[serde(default)]
    pub doc: String,
    /// The value may be shown on the virtual bench, where it is read repeatedly.
    #[serde(default)]
    pub dashboard: Option<value::DashboardTag>,
}

/// One value a device offers to the virtual bench.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DashboardValue {
    /// `measure:<quantity>` or `command:<id>`.
    pub id: String,
    /// What the tile is called.
    pub label: String,
    /// Base unit, empty for values without one.
    pub unit: String,
    /// `number`, `boolean` or `text`.
    pub kind: &'static str,
    /// How many channels the value exists for; 0 when it is not per channel.
    pub channels: u32,
    pub doc: String,
}

/// What reading a dashboard value means on the wire.
#[derive(Debug, Clone, PartialEq)]
pub enum DashboardRead {
    Measure {
        quantity: String,
        unit: String,
        query: String,
    },
    Command {
        command: String,
        args: Map<String, Value>,
    },
}

impl Measure {
    pub fn needs_channel(&self) -> bool {
        self.query.contains("{channel}")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWaveform {
    /// Commands sent before reading; may contain `{channel}`.
    #[serde(default)]
    setup: Vec<String>,
    /// Query returning the scaling information as text.
    preamble: String,
    /// Query returning the samples as a binary block.
    data: String,
    decoder: Decoder,
    unit: String,
}

/// How raw sample bytes and the preamble become physical values. Scaling
/// conventions differ between vendors, so each one is a named decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decoder {
    /// Rigol DS/MSO/DHO series. Preamble fields: format, type, points, count,
    /// xincrement, xorigin, xreference, yincrement, yorigin, yreference. Format 0
    /// (BYTE) has one byte per sample, format 1 (WORD) two, the low one first.
    /// value = (sample - yorigin - yreference) * yincrement.
    Rigol,
}

/// Waveform capture capability.
#[derive(Debug)]
pub struct WaveformCapture {
    setup: Vec<Template>,
    pub preamble: String,
    pub data: String,
    pub decoder: Decoder,
    pub unit: String,
}

/// The longest waveform record that is decoded.
pub const MAX_WAVEFORM_SAMPLES: usize = 4_000_000;

impl WaveformCapture {
    pub fn decode(&self, preamble: &str, data: &[u8]) -> Result<Waveform> {
        match self.decoder {
            Decoder::Rigol => {
                let fields: Vec<f64> = preamble
                    .trim()
                    .split(',')
                    .map(|f| f.trim().parse().unwrap_or(f64::NAN))
                    .collect();
                let &[format, _, _, _, x_increment, x_origin, _, y_increment, y_origin, y_reference] =
                    fields.as_slice()
                else {
                    return Err(Error::Protocol(format!(
                        "expected 10 preamble fields, got {preamble:?}"
                    )));
                };
                if ![x_increment, x_origin, y_increment, y_origin, y_reference]
                    .iter()
                    .all(|v| v.is_finite())
                {
                    return Err(Error::Protocol(format!(
                        "non-numeric waveform preamble {preamble:?}"
                    )));
                }
                let width = if format == 1.0 { 2 } else { 1 };
                if !data.len().is_multiple_of(width) {
                    return Err(Error::Protocol(format!(
                        "{} bytes are not a whole number of two-byte samples",
                        data.len()
                    )));
                }
                let count = data.len() / width;
                // Each sample becomes eight bytes here and more as text in the saved file.
                if count > MAX_WAVEFORM_SAMPLES {
                    return Err(Error::Unsupported(format!(
                        "the record has {count} samples and this server handles up to {MAX_WAVEFORM_SAMPLES}; \
                         lower the instrument's memory depth, or read the screen data instead of the \
                         whole memory"
                    )));
                }
                let samples = data
                    .chunks_exact(width)
                    .map(|sample| match *sample {
                        [low, high] => f64::from(u16::from_le_bytes([low, high])),
                        _ => f64::from(sample[0]),
                    })
                    .map(|raw| (raw - y_origin - y_reference) * y_increment)
                    .collect();
                Ok(Waveform {
                    unit: self.unit.clone(),
                    x_increment,
                    x_origin,
                    samples,
                })
            }
        }
    }
}

/// Screenshot capability: one query returning an image as a binary block, of an
/// instrument's display or of what a camera sees.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screenshot {
    pub query: String,
}

#[derive(Debug)]
struct IdnRule {
    manufacturer: Regex,
    model: Regex,
}

/// A validated driver descriptor.
#[derive(Debug)]
pub struct Driver {
    pub id: String,
    pub name: String,
    pub classes: Vec<DeviceClass>,
    pub protocol: Protocol,
    pub status: Status,
    pub coverage: Coverage,
    pub notes: String,
    pub fallback: bool,
    pub channels: Option<Channels>,
    pub measures: Vec<Measure>,
    pub waveform: Option<WaveformCapture>,
    pub screenshot: Option<Screenshot>,
    pub sweep: Option<SweepCapability>,
    pub spectrum: Option<SpectrumCapability>,
    pub print: Option<PrintCapability>,
    pub commands: Vec<Command>,
    pub idn_examples: Vec<String>,
    /// How to identify the instrument when it has no `*IDN?`.
    pub identify: Option<Identify>,
    pub shell: Option<Shell>,
    rules: Vec<IdnRule>,
}

fn is_query(text: &str) -> bool {
    text.split_whitespace()
        .next()
        .is_some_and(|header| header.ends_with('?'))
}

/// A setting that can be read and written back.
#[derive(Debug)]
pub struct SettingSpec<'a> {
    pub command: &'a Command,
    /// The argument sets that select each instance: one per channel, or a single empty set.
    pub selections: Vec<Map<String, Value>>,
    /// The argument that carries the value when writing.
    pub value_arg: &'a str,
}

/// Up to this many commands an overview lists them all, ready to use.
const MAX_LISTED_COMMANDS: usize = 20;

fn drop_nulls(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, v| !v.is_null());
    }
}

impl Driver {
    /// Parse and validate a descriptor. `origin` only labels error messages.
    pub fn from_toml(source: &str, origin: &str) -> Result<Self> {
        let err = |why: String| Error::Driver(format!("{origin}: {why}"));
        let located = |e: Error| err(e.to_string().trim_start_matches("driver error: ").to_string());
        let raw: RawDescriptor = toml::from_str(source).map_err(|e| err(e.to_string()))?;

        if raw.driver.id.is_empty() || raw.driver.class.is_empty() {
            return Err(err("driver.id and driver.class must not be empty".into()));
        }
        if raw.matches.is_empty() && !raw.driver.fallback {
            return Err(err(
                "a non-fallback driver needs at least one [[match]] rule".into()
            ));
        }
        // Rules must match the whole field, case-insensitively.
        let anchored = |pattern: &str| {
            RegexBuilder::new(&format!("^(?:{pattern})$"))
                .case_insensitive(true)
                .build()
                .map_err(|e| err(format!("invalid match pattern {pattern:?}: {e}")))
        };
        let rules = raw
            .matches
            .iter()
            .map(|m| {
                Ok(IdnRule {
                    manufacturer: anchored(&m.idn.manufacturer)?,
                    model: anchored(&m.idn.model)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let channels = raw.topology.channel;
        if let Some(c) = &channels {
            if c.count == 0 || !c.scpi.contains("{n}") {
                return Err(err(
                    "topology.channel needs count >= 1 and a scpi pattern containing {n}".into(),
                ));
            }
        }
        // Templates outside the command model may only refer to the channel.
        let channel_template = |what: &str, text: &str| -> Result<Template> {
            let template = Template::parse(text).map_err(located)?;
            if let Some(other) = template.placeholders().iter().find(|p| p.as_str() != "channel") {
                return Err(err(format!(
                    "{what}: only {{channel}} is available here, not {{{other}}}"
                )));
            }
            if !template.placeholders().is_empty() && channels.is_none() {
                return Err(err(format!(
                    "{what}: uses {{channel}} but the driver has no [topology] channel"
                )));
            }
            Ok(template)
        };

        for (i, m) in raw.capability.measure.iter().enumerate() {
            if m.quantity.is_empty() || m.unit.is_empty() {
                return Err(err(format!("measure #{i}: quantity and unit are required")));
            }
            channel_template(&format!("measure {:?}", m.quantity), &m.query)?;
            value::DashboardTag::check(&m.dashboard)
                .map_err(|e| err(format!("measure {:?}: {e}", m.quantity)))?;
            if !is_query(&m.query) {
                return Err(err(format!(
                    "measure {:?}: {:?} is not a query",
                    m.quantity, m.query
                )));
            }
            if raw.capability.measure[..i]
                .iter()
                .any(|o| o.quantity == m.quantity)
            {
                return Err(err(format!("measure {:?} is defined twice", m.quantity)));
            }
        }

        let waveform = match raw.capability.waveform {
            None => None,
            Some(w) => {
                if channels.is_none() {
                    return Err(err("capability.waveform needs a [topology] channel".into()));
                }
                for query in [&w.preamble, &w.data] {
                    if !is_query(query) || query.contains('{') {
                        return Err(err(format!(
                            "capability.waveform: {query:?} must be a plain query"
                        )));
                    }
                }
                let setup = w
                    .setup
                    .iter()
                    .map(|text| channel_template("capability.waveform.setup", text))
                    .collect::<Result<Vec<_>>>()?;
                if let Some(query) = setup.iter().find(|t| t.is_query()) {
                    return Err(err(format!(
                        "capability.waveform.setup: {:?} must not be a query",
                        query.text()
                    )));
                }
                Some(WaveformCapture {
                    setup,
                    preamble: w.preamble,
                    data: w.data,
                    decoder: w.decoder,
                    unit: w.unit,
                })
            }
        };
        if let Some(s) = &raw.capability.screenshot {
            if !is_query(&s.query) || s.query.contains('{') {
                return Err(err(format!(
                    "capability.screenshot: {:?} must be a plain query",
                    s.query
                )));
            }
        }

        let protocol = raw.driver.protocol;
        if protocol != Protocol::Scpi && waveform.is_some() {
            return Err(err(
                "the waveform capability needs binary blocks, which only SCPI has".into(),
            ));
        }
        if matches!(protocol, Protocol::Modbus | Protocol::Shell) && raw.capability.screenshot.is_some() {
            return Err(err(
                "the screenshot capability needs a binary block, which only SCPI and adapters have".into(),
            ));
        }
        match (&raw.identify, protocol) {
            (Some(_), Protocol::Scpi) => {
                return Err(err("[identify] is for non-SCPI drivers; SCPI uses *IDN?".into()))
            }
            (None, Protocol::Modbus | Protocol::Shell | Protocol::Device(_)) => {
                return Err(err(
                    "a non-SCPI driver needs an [identify] section, as there is no *IDN?".into(),
                ))
            }
            (Some(identify), _) => {
                if raw.driver.fallback {
                    return Err(err("only a SCPI driver can be the fallback".into()));
                }
                if is_query(&identify.manufacturer) || identify.manufacturer.is_empty() {
                    return Err(err("identify.manufacturer must be fixed text".into()));
                }
                if identify.model.is_empty() {
                    return Err(err("identify.model is required".into()));
                }
                for field in identify.fields() {
                    if field.contains(['{', '}', '\n', '\r']) {
                        return Err(err(format!(
                            "identify: {field:?} must be one line without placeholders"
                        )));
                    }
                }
            }
            (None, Protocol::Scpi) => {}
        }
        let mut shell = raw.shell;
        match (&mut shell, protocol) {
            (Some(shell), Protocol::Shell) => {
                // Accept the escape spelled out, as a TOML literal string ('\r') gives it.
                shell.terminator = shell.terminator.replace("\\r", "\r").replace("\\n", "\n");
                if shell.prompt.is_empty() || shell.terminator.is_empty() {
                    return Err(err("[shell] needs a prompt and a terminator".into()));
                }
            }
            (None, Protocol::Shell) => return Err(err("a shell driver needs a [shell] section".into())),
            (Some(_), _) => return Err(err("[shell] is only for protocol = \"shell\"".into())),
            (None, _) => {}
        }
        let sweep = match raw.capability.sweep {
            None => None,
            Some(s) => {
                let query = Template::parse(&s.query).map_err(located)?;
                let wanted: std::collections::BTreeSet<String> =
                    ["start", "stop", "points"].map(String::from).into();
                if !query.is_query() || *query.placeholders() != wanted {
                    return Err(err(
                        "capability.sweep.query must be a query using {start}, {stop} and {points}".into(),
                    ));
                }
                let valid_name = |n: &String| {
                    n.len() == 3 && n.starts_with('S') && n[1..].chars().all(|c| c.is_ascii_digit())
                };
                if s.parameters.is_empty() || !s.parameters.iter().all(valid_name) {
                    return Err(err(
                        "capability.sweep.parameters must list names like \"S11\", \"S21\"".into(),
                    ));
                }
                let frequencies_ok = s.min_frequency > 0.0 && s.min_frequency < s.max_frequency;
                let points_ok = s.min_points >= 2
                    && s.min_points <= s.max_points
                    && (s.min_points..=s.max_points).contains(&s.default_points);
                if !frequencies_ok || !points_ok || s.timeout_ms == 0 {
                    return Err(err(
                        "capability.sweep: the frequency or point limits are inconsistent".into(),
                    ));
                }
                Some(SweepCapability {
                    query,
                    decoder: s.decoder,
                    parameters: s.parameters,
                    min_frequency: s.min_frequency,
                    max_frequency: s.max_frequency,
                    min_points: s.min_points,
                    max_points: s.max_points,
                    default_points: s.default_points,
                    timeout: std::time::Duration::from_millis(s.timeout_ms),
                    calibrated: s.calibrated,
                })
            }
        };

        let spectrum = match raw.capability.spectrum {
            None => None,
            Some(s) => {
                let query = Template::parse(&s.query).map_err(located)?;
                let wanted: std::collections::BTreeSet<String> =
                    ["start", "stop", "passes"].map(String::from).into();
                if !query.is_query() || *query.placeholders() != wanted {
                    return Err(err(
                        "capability.spectrum.query must be a query using {start}, {stop} and {passes}".into(),
                    ));
                }
                let valid_name = |n: &String| {
                    !n.is_empty()
                        && n.chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                };
                if s.traces.is_empty() || !s.traces.iter().all(valid_name) {
                    return Err(err(
                        "capability.spectrum.traces must list names like \"peak\", \"average\"".into(),
                    ));
                }
                let frequencies_ok = s.min_frequency > 0.0
                    && s.min_frequency < s.max_frequency
                    && s.resolution > 0.0
                    && s.resolution <= s.max_frequency - s.min_frequency;
                let passes_ok = s.max_passes >= 1 && (1..=s.max_passes).contains(&s.default_passes);
                if !frequencies_ok || !passes_ok || s.timeout_ms == 0 {
                    return Err(err(
                        "capability.spectrum: the frequency, resolution or pass limits are inconsistent"
                            .into(),
                    ));
                }
                Some(SpectrumCapability {
                    query,
                    decoder: s.decoder,
                    traces: s.traces,
                    min_frequency: s.min_frequency,
                    max_frequency: s.max_frequency,
                    resolution: s.resolution,
                    default_passes: s.default_passes,
                    max_passes: s.max_passes,
                    timeout: std::time::Duration::from_millis(s.timeout_ms),
                    calibrated: s.calibrated,
                })
            }
        };

        let mut commands: Vec<Command> = Vec::new();
        for raw_command in raw.command {
            let command = Command::from_raw(raw_command, channels.as_ref()).map_err(located)?;
            // Such an instrument drives whatever is wired to it. A forgotten `safety` would
            // make a command `configure`, which no policy holds back, so it must be stated.
            let sources = raw.driver.class.iter().any(|c| {
                matches!(
                    c,
                    DeviceClass::PowerSupply | DeviceClass::SignalGenerator | DeviceClass::ElectronicLoad
                )
            });
            if sources && !command.safety_stated && (command.set.is_some() || command.action.is_some()) {
                return Err(located(Error::Driver(format!(
                    "command {:?} writes to an instrument that sources or sinks power and must \
                     state its safety: \"actuate\" if it changes or can change what the outputs \
                     deliver (levels, protection, presets, reset), \"configure\" if it cannot",
                    command.id
                ))));
            }
            if commands.iter().any(|c| c.id == command.id) {
                return Err(err(format!("command {:?} is defined twice", command.id)));
            }
            commands.push(command);
        }

        let print = match raw.capability.print {
            None => None,
            Some(p) => {
                let wrong = |why: &str| err(format!("capability.print: {why}"));
                let command = commands
                    .iter()
                    .find(|c| c.id == p.command)
                    .ok_or_else(|| wrong(&format!("there is no command {:?}", p.command)))?;
                let takes_rows = command.action.is_some()
                    && command.set.is_none()
                    && command.get.is_none()
                    && matches!(command.args.as_slice(), [only] if only.spec.kind == value::Kind::Bytes);
                if !takes_rows {
                    return Err(wrong(
                        "`command` must be an action with one argument of type \"bytes\", which gets the rows of dots",
                    ));
                }
                // Printing uses up a label, which nothing takes back.
                if command.safety < SafetyClass::Actuate {
                    return Err(wrong("the command that prints must be classed \"actuate\""));
                }
                let sizes_ok = p.head_dots >= 16
                    && p.head_dots <= 4096
                    && (4..=48).contains(&p.dots_per_mm)
                    && p.min_length_mm >= 1
                    && p.max_length_mm <= 1000
                    && (p.min_length_mm..=p.max_length_mm).contains(&p.default_length_mm)
                    && (1..=100).contains(&p.max_copies);
                if !sizes_ok {
                    return Err(wrong(
                        "the head, resolution, length or copy limits are inconsistent",
                    ));
                }
                // The longest label must fit the command's argument.
                let longest = f64::from(p.max_length_mm * p.dots_per_mm * p.head_dots.div_ceil(8));
                if command.args[0].spec.max.is_some_and(|max| max < longest) {
                    return Err(wrong(&format!(
                        "a label of {} mm is {longest} bytes, more than the command's argument takes",
                        p.max_length_mm
                    )));
                }
                Some(PrintCapability {
                    command: p.command,
                    argument: command.args[0].name.clone(),
                    head_dots: p.head_dots,
                    dots_per_mm: p.dots_per_mm,
                    leading: p.leading,
                    default_length_mm: p.default_length_mm,
                    min_length_mm: p.min_length_mm,
                    max_length_mm: p.max_length_mm,
                    max_copies: p.max_copies,
                })
            }
        };

        let driver = Self {
            id: raw.driver.id,
            name: raw.driver.name,
            classes: raw.driver.class,
            protocol,
            status: raw.driver.status,
            coverage: raw.driver.coverage,
            notes: raw.driver.notes.trim().to_string(),
            fallback: raw.driver.fallback,
            channels,
            measures: raw.capability.measure,
            waveform,
            screenshot: raw.capability.screenshot,
            sweep,
            spectrum,
            print,
            commands,
            idn_examples: raw.driver.idn_examples,
            identify: raw.identify,
            shell,
            rules,
        };
        if driver.idn_examples.is_empty() && !driver.fallback {
            return Err(err(
                "a non-fallback driver needs at least one driver.idn_examples entry".into(),
            ));
        }
        for example in &driver.idn_examples {
            let identity = Identity::parse_idn(example).map_err(|e| err(e.to_string()))?;
            if !driver.matches(&identity) {
                return Err(err(format!(
                    "idn_examples entry {example:?} is not matched by the [[match]] rules"
                )));
            }
            if let Some(identify) = &driver.identify {
                if identify.manufacturer != identity.manufacturer {
                    return Err(err(format!(
                        "idn_examples entry {example:?} does not start with identify.manufacturer"
                    )));
                }
            }
        }
        Ok(driver)
    }

    /// For a driver with an [identify] section: the queries an instrument
    /// reporting `identity` would be asked, with its answers.
    pub fn identify_script(&self, identity: &Identity) -> Vec<(String, String)> {
        let Some(identify) = &self.identify else {
            return Vec::new();
        };
        let answers = [
            &identity.manufacturer,
            &identity.model,
            &identity.serial,
            &identity.firmware,
        ];
        identify
            .fields()
            .into_iter()
            .zip(answers)
            .filter(|(field, _)| is_query(field))
            .map(|(field, answer)| (field.to_string(), answer.clone()))
            .collect()
    }

    /// Every protocol message the driver can produce, with sample values
    /// filled in: what a lint needs to check templates against the protocol.
    pub fn sample_messages(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(identify) = &self.identify {
            for field in identify.fields().into_iter().filter(|f| is_query(f)) {
                out.push(("identify".to_string(), field.to_string()));
            }
        }
        let channel = self.channels.as_ref().map(|c| c.render(1)).unwrap_or_default();
        for measure in &self.measures {
            out.push((
                format!("measure {}", measure.quantity),
                measure.query.replace("{channel}", &channel),
            ));
        }
        if let Some(sweep) = &self.sweep {
            if let Ok(query) = sweep.query(sweep.min_frequency, sweep.max_frequency, None) {
                out.push(("sweep".to_string(), query));
            }
        }
        if let Some(spectrum) = &self.spectrum {
            if let Ok(query) = spectrum.query(spectrum.min_frequency, spectrum.max_frequency, None) {
                out.push(("spectrum".to_string(), query));
            }
        }
        for command in &self.commands {
            for template in [&command.set, &command.get, &command.action]
                .into_iter()
                .flatten()
            {
                let args: Map<String, Value> = command
                    .args
                    .iter()
                    .filter(|a| template.placeholders().contains(&a.name))
                    .map(|a| (a.name.clone(), a.spec.sample()))
                    .collect();
                if let Ok(plan) = command.plan(&args, self.channels.as_ref()) {
                    out.push((format!("command {}", command.id), plan.message));
                }
            }
        }
        out
    }

    pub fn matches(&self, identity: &Identity) -> bool {
        self.rules
            .iter()
            .any(|r| r.manufacturer.is_match(&identity.manufacturer) && r.model.is_match(&identity.model))
    }

    /// The values this device offers to the virtual bench, in descriptor order:
    /// measurements first, then readable commands.
    pub fn dashboard(&self) -> Vec<DashboardValue> {
        let count = self.channels.as_ref().map_or(0, |c| c.count);
        let measures = self
            .measures
            .iter()
            .filter(|m| value::DashboardTag::shown(&m.dashboard))
            .map(|m| DashboardValue {
                id: format!("measure:{}", m.quantity),
                label: value::DashboardTag::label(&m.dashboard, &m.quantity),
                unit: m.unit.clone(),
                kind: "number",
                channels: if m.needs_channel() { count } else { 0 },
                doc: m.doc.clone(),
            });
        let commands = self.commands.iter().filter(|c| c.dashboard.is_some()).map(|c| {
            let per_channel = c.get.as_ref().is_some_and(|get| !get.placeholders().is_empty());
            DashboardValue {
                id: format!("command:{}", c.id),
                label: value::DashboardTag::label(&c.dashboard, &c.id),
                unit: c.returns.unit.clone(),
                kind: match c.returns.kind {
                    value::Kind::Quantity | value::Kind::Int => "number",
                    value::Kind::Bool => "boolean",
                    _ => "text",
                },
                channels: if per_channel { count } else { 0 },
                doc: c.doc.clone(),
            }
        });
        measures.chain(commands).collect()
    }

    /// How to read one dashboard value. Only values the descriptor marks
    /// `dashboard` can be read this way.
    pub fn dashboard_read(&self, id: &str, channel: Option<u32>) -> Result<DashboardRead> {
        let unknown =
            || Error::Unsupported(format!("{id:?} is not a dashboard value of driver {:?}", self.id));
        match id.split_once(':') {
            Some(("measure", quantity)) => {
                self.measure(quantity)
                    .filter(|m| value::DashboardTag::shown(&m.dashboard))
                    .ok_or_else(unknown)?;
                let (measure, query) = self.measure_query(quantity, channel)?;
                Ok(DashboardRead::Measure {
                    quantity: measure.quantity.clone(),
                    unit: measure.unit.clone(),
                    query,
                })
            }
            Some(("command", command)) => {
                let found = self
                    .commands
                    .iter()
                    .find(|c| c.id == command && c.dashboard.is_some())
                    .ok_or_else(unknown)?;
                let selector = found
                    .get
                    .as_ref()
                    .and_then(|get| get.placeholders().iter().next().cloned());
                let what = format!("reading {command}");
                self.channel_text(channel, selector.is_some(), &what)?;
                let args = match (selector, channel) {
                    (Some(name), Some(n)) => Map::from_iter([(name, Value::from(n))]),
                    _ => Map::new(),
                };
                Ok(DashboardRead::Command {
                    command: found.id.clone(),
                    args,
                })
            }
            _ => Err(unknown()),
        }
    }

    pub fn measure(&self, quantity: &str) -> Option<&Measure> {
        self.measures.iter().find(|m| m.quantity == quantity)
    }

    pub fn quantities(&self) -> Vec<String> {
        self.measures.iter().map(|m| m.quantity.clone()).collect()
    }

    fn channel_text(&self, channel: Option<u32>, needed: bool, what: &str) -> Result<Option<String>> {
        match (needed, channel, &self.channels) {
            (false, None, _) => Ok(None),
            (false, Some(_), _) => Err(Error::Unsupported(format!(
                "{what} does not take a channel on this device"
            ))),
            (true, Some(n), Some(c)) if (1..=c.count).contains(&n) => Ok(Some(c.render(n))),
            (true, _, Some(c)) => Err(Error::Unsupported(format!(
                "{what} needs a channel from 1 to {}",
                c.count
            ))),
            (true, _, None) => Err(Error::Driver("channel template without channels".into())),
        }
    }

    /// The query for one measurement, with the channel filled in where needed.
    pub fn measure_query(&self, quantity: &str, channel: Option<u32>) -> Result<(&Measure, String)> {
        let measure = self.measure(quantity).ok_or_else(|| {
            let available = self.quantities();
            Error::Unsupported(if available.is_empty() {
                format!("driver {:?} has no measure capability", self.id)
            } else {
                format!(
                    "quantity {quantity:?}; this device supports: {}",
                    available.join(", ")
                )
            })
        })?;
        let what = format!("measuring {quantity}");
        let query = match self.channel_text(channel, measure.needs_channel(), &what)? {
            Some(text) => measure.query.replace("{channel}", &text),
            None => measure.query.clone(),
        };
        Ok((measure, query))
    }

    /// The setup messages for capturing a waveform from `channel`.
    pub fn waveform_setup(&self, channel: u32) -> Result<(&WaveformCapture, Vec<String>)> {
        let capture = self
            .waveform
            .as_ref()
            .ok_or_else(|| Error::Unsupported(format!("driver {:?} cannot capture waveforms", self.id)))?;
        let text = self
            .channel_text(Some(channel), true, "waveform capture")?
            .unwrap_or_default();
        let setup = capture
            .setup
            .iter()
            .map(|t| t.fill(&[("channel".to_string(), text.clone())]))
            .collect();
        Ok((capture, setup))
    }

    pub fn command(&self, id: &str) -> Result<&Command> {
        self.commands.iter().find(|c| c.id == id).ok_or_else(|| {
            Error::NotFound(format!(
                "command {id:?} on driver {:?}; use search_commands to find commands",
                self.id
            ))
        })
    }

    /// Validate a command invocation and render it for the wire.
    pub fn plan(&self, id: &str, args: &Map<String, Value>) -> Result<Plan> {
        self.command(id)?.plan(args, self.channels.as_ref())
    }

    /// Interpret the response to a `get`.
    /// The settings that can be read and written back, in descriptor order:
    /// the command, the argument sets that select each instance (one per
    /// channel, or a single empty set), and the argument that carries the value.
    pub fn settings(&self) -> Vec<SettingSpec<'_>> {
        let mut settings = Vec::new();
        for command in &self.commands {
            let (Some(set), Some(get)) = (&command.set, &command.get) else {
                continue;
            };
            let selectors: Vec<_> = command
                .args
                .iter()
                .filter(|a| get.placeholders().contains(&a.name))
                .collect();
            let mut written = command
                .args
                .iter()
                .filter(|a| set.placeholders().contains(&a.name) && !get.placeholders().contains(&a.name));
            let (Some(value), None) = (written.next(), written.next()) else {
                continue;
            };
            let selections = match (selectors.as_slice(), &self.channels) {
                ([], _) => vec![Map::new()],
                ([only], Some(channels)) if only.spec.kind == value::Kind::Channel => (1..=channels.count)
                    .map(|n| Map::from_iter([(only.name.clone(), Value::from(n))]))
                    .collect(),
                // Settings selected by anything else cannot be enumerated.
                _ => continue,
            };
            settings.push(SettingSpec {
                command,
                selections,
                value_arg: &value.name,
            });
        }
        settings
    }

    pub fn parse_response(&self, id: &str, response: &str) -> Result<Value> {
        Ok(self.command(id)?.returns.parse(response, self.channels.as_ref()))
    }

    /// Commands matching a free-text query, best first. An empty query lists everything.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Value> {
        let words: Vec<String> = query
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
        let mut hits: Vec<(u32, &Command)> = self
            .commands
            .iter()
            .map(|c| (if words.is_empty() { 1 } else { c.score(&words) }, c))
            .filter(|(score, _)| *score > 0)
            .collect();
        // Better the commands that fit some of the words than a second search.
        if hits.is_empty() {
            hits = self
                .commands
                .iter()
                .map(|c| (words.iter().map(|w| c.score(std::slice::from_ref(w))).sum(), c))
                .filter(|(score, _)| *score > 0)
                .collect();
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        hits.into_iter()
            .take(limit)
            .map(|(_, c)| c.describe(self.channels.as_ref()))
            .collect()
    }

    /// Overview of what the device can do: the starting point for exploring it.
    pub fn describe(&self) -> Value {
        // Group commands by the first part of their id: "channel.scale" -> "channel".
        let mut groups: Vec<(String, Vec<&str>)> = Vec::new();
        for command in &self.commands {
            let group = command.id.split('.').next().unwrap_or_default();
            match groups.iter_mut().find(|(name, _)| name == group) {
                Some((_, ids)) => ids.push(&command.id),
                None => groups.push((group.to_string(), vec![&command.id])),
            }
        }
        let measures: Vec<Value> = self
            .measures
            .iter()
            .map(|m| json!({ "quantity": m.quantity, "unit": m.unit, "needs_channel": m.needs_channel(), "doc": m.doc }))
            .collect();
        let mut overview = json!({
            "driver": self.id,
            "name": self.name,
            "protocol": self.protocol,
            "status": self.status,
            "coverage": self.coverage,
            "notes": self.notes,
            "classes": self.classes,
            "channels": self.channels.as_ref().map(|c| c.count),
            "capabilities": {
                "measure": measures,
                "waveform_capture": self.waveform.is_some(),
                "screenshot": self.screenshot.is_some(),
                "sweep": self.sweep.as_ref().map(|s| json!({
                    "parameters": s.parameters,
                    "min_frequency_hz": s.min_frequency,
                    "max_frequency_hz": s.max_frequency,
                    "max_points": s.max_points,
                    "default_points": s.default_points,
                    "calibrated": s.calibrated,
                })),
                "spectrum": self.spectrum.as_ref().map(|s| json!({
                    "traces": s.traces,
                    "min_frequency_hz": s.min_frequency,
                    "max_frequency_hz": s.max_frequency,
                    "resolution_hz": s.resolution,
                    "default_passes": s.default_passes,
                    "max_passes": s.max_passes,
                    "calibrated": s.calibrated,
                })),
                "print_label": self.print.as_ref().map(|p| json!({
                    "tape_width_mm": f64::from(p.head_dots) / f64::from(p.dots_per_mm),
                    "default_length_mm": p.default_length_mm,
                    "min_length_mm": p.min_length_mm,
                    "max_length_mm": p.max_length_mm,
                    "max_copies": p.max_copies,
                })),
            },
            "command_count": self.commands.len(),
        });
        // A small device fits into its overview, which saves the search.
        if self.commands.len() <= MAX_LISTED_COMMANDS {
            let lines = self.commands.iter().map(|c| c.line(self.channels.as_ref()));
            overview["commands"] = lines.collect();
        } else {
            overview["command_groups"] = groups
                .into_iter()
                .map(|(name, ids)| json!({ "group": name, "commands": ids }))
                .collect();
        }
        // What a device does not have is left out.
        drop_nulls(&mut overview["capabilities"]);
        drop_nulls(&mut overview);
        overview
    }
}

/// The driver library.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    drivers: Vec<Arc<Driver>>,
}

impl Registry {
    /// The descriptors shipped with the binary.
    pub fn builtin() -> Result<Self> {
        let mut registry = Self::default();
        for (origin, source) in BUILTIN {
            registry.add(Driver::from_toml(source, origin)?)?;
        }
        Ok(registry)
    }

    /// Add a driver. A driver with an existing id replaces the built-in one,
    /// so users can override shipped descriptors.
    pub fn add(&mut self, driver: Driver) -> Result<()> {
        self.drivers.retain(|d| d.id != driver.id);
        self.drivers.push(Arc::new(driver));
        Ok(())
    }

    /// Load every `*.toml` below `dir` (recursively). Returns how many were loaded.
    pub fn load_dir(&mut self, dir: &Path) -> Result<usize> {
        let io = |e: std::io::Error| Error::Driver(format!("{}: {e}", dir.display()));
        let mut count = 0;
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(io)?
            .collect::<std::io::Result<_>>()
            .map_err(io)?;
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                count += self.load_dir(&path)?;
            } else if path.extension().is_some_and(|e| e == "toml") {
                let source = std::fs::read_to_string(&path)
                    .map_err(|e| Error::Driver(format!("{}: {e}", path.display())))?;
                self.add(Driver::from_toml(&source, &path.display().to_string())?)?;
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn drivers(&self) -> &[Arc<Driver>] {
        &self.drivers
    }

    pub fn get(&self, id: &str) -> Option<Arc<Driver>> {
        self.drivers.iter().find(|d| d.id == id).cloned()
    }

    /// The drivers for instruments speaking `protocol`, most recently added first.
    pub fn speaking(&self, protocol: Protocol) -> Vec<Arc<Driver>> {
        self.drivers
            .iter()
            .rev()
            .filter(|d| d.protocol == protocol)
            .cloned()
            .collect()
    }

    /// Find the driver for a device: a dedicated driver wins over the fallback.
    /// Among dedicated drivers the most recently added wins, so user-supplied
    /// descriptors take precedence over built-in ones.
    pub fn find(&self, identity: &Identity) -> Option<Arc<Driver>> {
        self.drivers
            .iter()
            .rev()
            .find(|d| !d.fallback && d.protocol == Protocol::Scpi && d.matches(identity))
            .or_else(|| self.drivers.iter().rev().find(|d| d.fallback))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idn(s: &str) -> Identity {
        Identity::parse_idn(s).unwrap()
    }

    #[test]
    fn builtin_descriptors_are_valid() {
        let registry = Registry::builtin().unwrap();
        assert_eq!(registry.drivers().len(), BUILTIN.len());
    }

    #[test]
    fn matches_dedicated_driver_then_fallback() {
        let registry = Registry::builtin().unwrap();
        let find = |s| registry.find(&idn(s)).unwrap().id.clone();
        assert_eq!(find("Keysight Technologies,34465A,MY1,A.03"), "keysight.truevolt");
        assert_eq!(find("Agilent Technologies,34461A,MY1,A.01"), "keysight.truevolt");
        assert_eq!(find("hardware-mcp,SIM-DMM,SIM0001,0.1"), "sim.dmm");
        // Anchored: a longer model name must not match by prefix.
        assert_eq!(find("Keysight Technologies,34465AX,MY1,A.03"), "generic.scpi");
        assert_eq!(find("RIGOL TECHNOLOGIES,DS1054Z,DS1ZA1,00.04"), "rigol.ds1000z");
        assert_eq!(find("Tektronix,TDS 2024C,C010101,CF:91.1CT"), "generic.scpi");
    }

    #[test]
    fn user_driver_overrides_builtin() {
        let mut registry = Registry::builtin().unwrap();
        let custom = r#"
            [driver]
            id = "sim.dmm"
            name = "Override"
            class = ["multimeter"]
            protocol = "scpi"
            status = "simulated"
            idn_examples = ["hardware-mcp,SIM-DMM,1,1"]
            [[match]]
            idn = { manufacturer = "hardware-mcp", model = "SIM-DMM" }
        "#;
        registry.add(Driver::from_toml(custom, "test").unwrap()).unwrap();
        assert_eq!(registry.drivers().len(), BUILTIN.len());
        assert_eq!(
            registry.find(&idn("hardware-mcp,SIM-DMM,1,1")).unwrap().name,
            "Override"
        );
    }

    #[test]
    fn rejects_invalid_descriptors() {
        let base = |extra: &str| {
            format!(
                "[driver]\nid = \"x.y\"\nname = \"X\"\nclass = [\"multimeter\"]\nprotocol = \"scpi\"\nstatus = \"untested\"\nidn_examples = [\"A,B,1,1\"]\n{extra}"
            )
        };
        let m = "[[match]]\nidn = { manufacturer = \"A\", model = \"B\" }\n";
        assert!(Driver::from_toml(&base(m), "t").is_ok());
        // No match rule and not a fallback.
        assert!(Driver::from_toml(&base(""), "t").is_err());
        // Broken regex.
        assert!(Driver::from_toml(
            &base("[[match]]\nidn = { manufacturer = \"(\", model = \"B\" }\n"),
            "t"
        )
        .is_err());
        // Measure that is not a query.
        let not_query =
            format!("{m}[[capability.measure]]\nquantity = \"v\"\nunit = \"V\"\nquery = \"CONF:VOLT\"\n");
        assert!(Driver::from_toml(&base(&not_query), "t").is_err());
        // An example the rules do not match.
        let stray = "[[match]]\nidn = { manufacturer = \"A\", model = \"C\" }\n";
        assert!(Driver::from_toml(&base(stray), "t").is_err());
        // Unknown keys are typos, not extensions.
        assert!(Driver::from_toml(&base(&format!("{m}[oops]\na = 1\n")), "t").is_err());
    }
}
