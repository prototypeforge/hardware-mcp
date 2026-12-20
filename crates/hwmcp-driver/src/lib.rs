//! Driver descriptors and the registry that matches them to devices.
//!
//! Descriptor format v0 covers identity matching and the `measure` capability.
//! The full command model (`invoke`, `search_commands`) arrives in M1.

use std::path::Path;
use std::sync::Arc;

use hwmcp_core::{DeviceClass, Error, Identity, Result};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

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
    ("sim/dmm.toml", include_str!("../../../drivers/sim/dmm.toml")),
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
    capability: RawCapabilities,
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
struct RawCapabilities {
    #[serde(default)]
    measure: Vec<Measure>,
}

/// One measurable quantity and the query that returns it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measure {
    pub quantity: String,
    pub unit: String,
    pub query: String,
    #[serde(default)]
    pub doc: String,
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
    pub fallback: bool,
    pub measures: Vec<Measure>,
    pub idn_examples: Vec<String>,
    rules: Vec<IdnRule>,
}

impl Driver {
    /// Parse and validate a descriptor. `origin` only labels error messages.
    pub fn from_toml(source: &str, origin: &str) -> Result<Self> {
        let err = |why: String| Error::Driver(format!("{origin}: {why}"));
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

        for (i, m) in raw.capability.measure.iter().enumerate() {
            if m.quantity.is_empty() || m.unit.is_empty() {
                return Err(err(format!("measure #{i}: quantity and unit are required")));
            }
            if !m
                .query
                .split_whitespace()
                .next()
                .is_some_and(|h| h.ends_with('?'))
            {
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

        let driver = Self {
            id: raw.driver.id,
            name: raw.driver.name,
            classes: raw.driver.class,
            protocol: raw.driver.protocol,
            status: raw.driver.status,
            fallback: raw.driver.fallback,
            measures: raw.capability.measure,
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
}

/// The driver library.
#[derive(Debug, Default)]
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
        assert_eq!(find("RIGOL TECHNOLOGIES,DS1054Z,DS1ZA1,00.04"), "generic.scpi");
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
