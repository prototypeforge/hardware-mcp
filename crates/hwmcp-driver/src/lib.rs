//! Driver descriptors and the registry that matches them to devices.
//!
//! A descriptor is a TOML file that maps an instrument's functions to typed,
//! documented commands and declares which class capabilities (measure,
//! waveform capture, screenshot) it implements. See `drivers/` for examples.

use std::path::Path;
use std::sync::Arc;

use hwmcp_core::{DeviceClass, Error, Identity, Result, Waveform};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub mod command;
pub mod value;

pub use command::{Command, Operation, Plan, Template};
pub use value::Channels;

/// Descriptors compiled into the binary. Extra ones can be loaded from a directory.
const BUILTIN: &[(&str, &str)] = &[
    (
        "generic/scpi.toml",
        include_str!("../../../drivers/generic/scpi.toml"),
    ),
    (
        "keysight/truevolt.toml",
        include_str!("../../../drivers/keysight/truevolt.toml"),
    ),
    (
        "rigol/ds1000z.toml",
        include_str!("../../../drivers/rigol/ds1000z.toml"),
    ),
    ("sim/dmm.toml", include_str!("../../../drivers/sim/dmm.toml")),
    ("sim/scope.toml", include_str!("../../../drivers/sim/scope.toml")),
];

/// How much a driver can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Exercised against real hardware.
    Verified,
    /// Written from documentation only.
    Untested,
    /// Targets a simulated instrument.
    Simulated,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Scpi,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDescriptor {
    driver: RawMeta,
    #[serde(default, rename = "match")]
    matches: Vec<RawMatch>,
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
    /// Rigol DS/MSO series, BYTE format. Preamble fields: format, type, points,
    /// count, xincrement, xorigin, xreference, yincrement, yorigin, yreference.
    /// value = (byte - yorigin - yreference) * yincrement.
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

impl WaveformCapture {
    pub fn decode(&self, preamble: &str, data: &[u8]) -> Result<Waveform> {
        match self.decoder {
            Decoder::Rigol => {
                let fields: Vec<f64> = preamble
                    .trim()
                    .split(',')
                    .map(|f| f.trim().parse().unwrap_or(f64::NAN))
                    .collect();
                let &[_, _, _, _, x_increment, x_origin, _, y_increment, y_origin, y_reference] =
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
                let samples = data
                    .iter()
                    .map(|&b| (f64::from(b) - y_origin - y_reference) * y_increment)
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

/// Screenshot capability: one query returning an image as a binary block.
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
    pub commands: Vec<Command>,
    pub idn_examples: Vec<String>,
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

        let mut commands: Vec<Command> = Vec::new();
        for raw_command in raw.command {
            let command = Command::from_raw(raw_command, channels.as_ref()).map_err(located)?;
            if commands.iter().any(|c| c.id == command.id) {
                return Err(err(format!("command {:?} is defined twice", command.id)));
            }
            commands.push(command);
        }

        let driver = Self {
            id: raw.driver.id,
            name: raw.driver.name,
            classes: raw.driver.class,
            protocol: raw.driver.protocol,
            status: raw.driver.status,
            coverage: raw.driver.coverage,
            notes: raw.driver.notes.trim().to_string(),
            fallback: raw.driver.fallback,
            channels,
            measures: raw.capability.measure,
            waveform,
            screenshot: raw.capability.screenshot,
            commands,
            idn_examples: raw.driver.idn_examples,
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
        }
        Ok(driver)
    }

    pub fn matches(&self, identity: &Identity) -> bool {
        self.rules
            .iter()
            .any(|r| r.manufacturer.is_match(&identity.manufacturer) && r.model.is_match(&identity.model))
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
        json!({
            "driver": self.id,
            "name": self.name,
            "status": self.status,
            "coverage": self.coverage,
            "notes": self.notes,
            "classes": self.classes,
            "channels": self.channels.as_ref().map(|c| c.count),
            "capabilities": {
                "measure": measures,
                "waveform_capture": self.waveform.is_some(),
                "screenshot": self.screenshot.is_some(),
            },
            "command_count": self.commands.len(),
            "command_groups": groups.into_iter().map(|(name, ids)| json!({ "group": name, "commands": ids })).collect::<Vec<_>>(),
        })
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

    /// Find the driver for a device: a dedicated driver wins over the fallback.
    /// Among dedicated drivers the most recently added wins, so user-supplied
    /// descriptors take precedence over built-in ones.
    pub fn find(&self, identity: &Identity) -> Option<Arc<Driver>> {
        self.drivers
            .iter()
            .rev()
            .find(|d| !d.fallback && d.matches(identity))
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
