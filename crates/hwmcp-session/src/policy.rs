//! What frontends may do to instruments, decided by the operator.
//!
//! A policy has global defaults and per-device rules. Device rules are
//! selected by properties a model cannot choose (serial number, model, the
//! endpoint an address leads to), never by alias or by how an address is
//! spelled. Every decision is made before any I/O.
//!
//! A serial number is the firmest selector: it follows the instrument. An
//! address rule pins one endpoint (host and port, or one serial port), and the
//! same instrument reached through another port or interface is another endpoint.

use std::collections::BTreeMap;

use hwmcp_core::{Error, Identity, Result, SafetyClass};
use hwmcp_driver::value::{parse_quantity, Kind};
use hwmcp_driver::{Driver, Operation, Plan, Protocol};
use hwmcp_protocol::scpi;
use serde::{Deserialize, Serialize};

use crate::place::Place;

/// What the `raw` escape hatch may do. The server cannot classify an arbitrary
/// command string, so writes are the most dangerous thing it can pass on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RawPolicy {
    /// No raw access at all.
    #[default]
    Deny,
    /// Only single commands that read: on SCPI devices a header ending in
    /// `?`, except the standard queries that act (`*TST?`, `*CAL?`, calibration
    /// and diagnostics); on shell devices only the driver's own read queries,
    /// because there the `?` is the client's to add.
    Queries,
    /// Queries freely; every write needs the user's confirmation.
    Confirm,
    /// Queries and writes.
    All,
}

/// Commands classed `actuate`: those that energize or switch something
/// (output enable, source levels, relays).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActuatePolicy {
    #[default]
    Deny,
    /// Each one needs the user's confirmation.
    Confirm,
    Allow,
}

/// A number in the config, written plainly (`5.5`) or with a unit (`"5.5V"`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Bound {
    Number(f64),
    Text(String),
}

/// An operator limit on one numeric argument of one command, tighter than
/// what the instrument itself accepts.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    /// Which argument; may be left out when the command writes only one number.
    pub arg: Option<String>,
    pub min: Option<Bound>,
    pub max: Option<Bound>,
}

/// Overrides for the devices matching every selector given.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRule {
    /// Serial number as reported by the instrument (exact, case-insensitive).
    pub serial: Option<String>,
    /// Address the device is connected at, e.g. `tcp://192.168.1.60:5025`.
    pub address: Option<String>,
    /// Model name as reported by the instrument (exact, case-insensitive).
    pub model: Option<String>,
    pub raw: Option<RawPolicy>,
    pub actuate: Option<ActuatePolicy>,
    /// Limits by command id. They replace a global limit on the same command.
    #[serde(default)]
    pub limits: BTreeMap<String, Limit>,
}

impl DeviceRule {
    fn label(&self) -> String {
        let mut parts = Vec::new();
        for (name, value) in [
            ("serial", &self.serial),
            ("address", &self.address),
            ("model", &self.model),
        ] {
            if let Some(value) = value {
                parts.push(format!("{name} {value:?}"));
            }
        }
        parts.join(", ")
    }

    fn matches(&self, address: &str, identity: &Identity) -> bool {
        let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
        // Compare where the addresses lead, so "tcp://localhost" equals "tcp://127.0.0.1:5025".
        self.serial.as_deref().is_none_or(|s| same(s, &identity.serial))
            && self.model.as_deref().is_none_or(|m| same(m, &identity.model))
            && self
                .address
                .as_deref()
                .is_none_or(|a| Place::of_text(a).same(&Place::of_text(address)))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default)]
    pub raw: RawPolicy,
    #[serde(default)]
    pub actuate: ActuatePolicy,
    /// Limits by command id, for every device whose driver has that command.
    #[serde(default)]
    pub limits: BTreeMap<String, Limit>,
    /// Per-device overrides; the first matching rule applies.
    #[serde(default, rename = "device")]
    pub devices: Vec<DeviceRule>,
    /// Where `connect` may lead besides instruments that were discovered or saved:
    /// host names, IP addresses, networks (`192.168.1.0/24`), serial ports, or `any`.
    #[serde(default)]
    pub connect: Vec<String>,
}

/// The outcome of a policy check for something that is not refused outright.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    /// The user must approve; the text says what they are approving.
    Confirm(String),
}

/// One limit with its bounds converted to the argument's base unit.
#[derive(Debug, Clone, PartialEq)]
struct Resolved {
    command: String,
    arg: String,
    unit: String,
    min: Option<f64>,
    max: Option<f64>,
}

/// The policy as it applies to one connected device.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DevicePolicy {
    pub raw: RawPolicy,
    pub actuate: ActuatePolicy,
    limits: Vec<Resolved>,
    /// Which device rule applies, for explanations.
    pub rule: Option<String>,
    raw_reads: RawReads,
    /// Global limits naming a command this device's driver does not have.
    not_applied: Vec<String>,
}

/// Which raw commands are known to only read, and so need no confirmation.
#[derive(Debug, Clone, PartialEq, Default)]
enum RawReads {
    /// A header ending in `?` reads, except the standard queries that act.
    #[default]
    Queries,
    /// Only these lines, the driver's own read queries; `{}` stands for one value.
    /// The protocol has no query syntax of its own to go by.
    Listed(Vec<Vec<String>>),
}

/// SCPI queries that do something: self-test and calibration run, and can
/// move relays, drive outputs or take minutes.
fn query_acts(command: &str) -> bool {
    let header = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches(':')
        .to_ascii_uppercase();
    header == "*TST?" || header == "*CAL?" || header.starts_with("CAL") || header.starts_with("DIAG")
}

impl RawReads {
    fn of(driver: &Driver) -> Self {
        if driver.protocol != Protocol::Shell {
            return Self::Queries;
        }
        let word = |w: &str| {
            if w.starts_with('{') {
                "{}".to_string()
            } else {
                w.to_string()
            }
        };
        Self::Listed(
            driver
                .commands
                .iter()
                .filter(|c| c.safety == SafetyClass::Read)
                .filter_map(|c| c.get.as_ref())
                .map(|get| get.text().split_whitespace().map(word).collect())
                .collect(),
        )
    }

    fn is_read(&self, command: &str) -> bool {
        match self {
            Self::Queries => scpi::is_query(command) && !query_acts(command),
            Self::Listed(lines) => {
                let words: Vec<&str> = command.split_whitespace().collect();
                let value = |w: &str| {
                    !w.is_empty()
                        && w.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
                };
                lines.iter().any(|line| {
                    line.len() == words.len()
                        && line.iter().zip(&words).all(|(expected, given)| {
                            if expected == "{}" {
                                value(given)
                            } else {
                                expected == given
                            }
                        })
                })
            }
        }
    }
}

impl Policy {
    pub fn new(raw: RawPolicy, actuate: ActuatePolicy) -> Self {
        Self {
            raw,
            actuate,
            ..Self::default()
        }
    }

    /// Reject rules that could never be meant: no selector, or an unusable limit.
    pub fn validate(&self) -> Result<()> {
        let bad = |why: String| Error::Unsupported(format!("policy: {why}"));
        for (index, rule) in self.devices.iter().enumerate() {
            if rule.serial.is_none() && rule.address.is_none() && rule.model.is_none() {
                return Err(bad(format!(
                    "device rule {} needs at least one of serial, address, model",
                    index + 1
                )));
            }
        }
        let limits = self
            .limits
            .iter()
            .chain(self.devices.iter().flat_map(|d| &d.limits));
        for (command, limit) in limits {
            if limit.min.is_none() && limit.max.is_none() {
                return Err(bad(format!("limit on {command:?} needs min or max")));
            }
        }
        crate::reach::Reach::new(&self.connect).map_err(|e| bad(e.to_string()))?;
        Ok(())
    }

    /// Work out what applies to one device. A device rule's limit must fit the
    /// driver; a limit that cannot be enforced refuses the connection rather
    /// than being silently ignored.
    pub fn for_device(&self, address: &str, identity: &Identity, driver: &Driver) -> Result<DevicePolicy> {
        let rule = self.devices.iter().find(|r| r.matches(address, identity));
        let mut limits = Vec::new();
        let mut not_applied = Vec::new();
        for (command, limit) in &self.limits {
            let overridden = rule.is_some_and(|r| r.limits.contains_key(command));
            // A global limit applies wherever the command exists.
            if overridden {
                continue;
            }
            if driver.command(command).is_ok() {
                limits.push(resolve(driver, command, limit)?);
            } else {
                not_applied.push(command.clone());
            }
        }
        for (command, limit) in rule.iter().flat_map(|r| &r.limits) {
            limits.push(resolve(driver, command, limit)?);
        }
        Ok(DevicePolicy {
            raw: rule.and_then(|r| r.raw).unwrap_or(self.raw),
            actuate: rule.and_then(|r| r.actuate).unwrap_or(self.actuate),
            limits,
            rule: rule.map(DeviceRule::label),
            raw_reads: RawReads::of(driver),
            not_applied,
        })
    }
}

fn resolve(driver: &Driver, command_id: &str, limit: &Limit) -> Result<Resolved> {
    let bad = |why: String| {
        Error::Unsupported(format!(
            "policy limit on {command_id:?} cannot be enforced with driver {:?}: {why}",
            driver.id
        ))
    };
    let command = driver
        .command(command_id)
        .map_err(|_| bad("the driver has no such command".into()))?;
    let written = command
        .set
        .as_ref()
        .or(command.action.as_ref())
        .ok_or_else(|| bad("the command cannot write anything".into()))?;
    let numeric: Vec<_> = command
        .args
        .iter()
        .filter(|a| written.placeholders().contains(&a.name))
        .filter(|a| matches!(a.spec.kind, Kind::Quantity | Kind::Int))
        .collect();
    let arg = match &limit.arg {
        Some(name) => numeric
            .iter()
            .find(|a| &a.name == name)
            .ok_or_else(|| bad(format!("it has no numeric argument {name:?}")))?,
        None => match numeric.as_slice() {
            [only] => only,
            [] => return Err(bad("it has no numeric argument".into())),
            _ => return Err(bad("it has several numeric arguments; name one with arg".into())),
        },
    };
    let number = |bound: &Option<Bound>| -> Result<Option<f64>> {
        match bound {
            None => Ok(None),
            Some(Bound::Number(n)) if n.is_finite() => Ok(Some(*n)),
            Some(Bound::Number(_)) => Err(bad("bounds must be finite".into())),
            Some(Bound::Text(text)) => parse_quantity(text, &arg.spec.unit)
                .map(Some)
                .map_err(|e| bad(e.to_string())),
        }
    };
    let (min, max) = (number(&limit.min)?, number(&limit.max)?);
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            return Err(bad("min is above max".into()));
        }
    }
    Ok(Resolved {
        command: command_id.to_string(),
        arg: arg.name.clone(),
        unit: arg.spec.unit.clone(),
        min,
        max,
    })
}

impl DevicePolicy {
    pub fn limit_count(&self) -> usize {
        self.limits.len()
    }

    /// Commands the operator limited for every device that this device's driver
    /// does not have. The same quantity may go by another name here (`source.voltage`
    /// where the limit says `output.voltage`), and then nothing limits it.
    pub fn limits_not_applied(&self) -> &[String] {
        &self.not_applied
    }

    fn scope(&self) -> String {
        match &self.rule {
            Some(rule) => format!("the operator's policy for this device ({rule})"),
            None => "the operator's policy".into(),
        }
    }

    /// Decide whether a planned device command may run.
    pub fn check(&self, plan: &Plan) -> Result<Decision> {
        if plan.operation != Operation::Get {
            for limit in self.limits.iter().filter(|l| l.command == plan.command) {
                let Some(&value) = plan.numbers.get(&limit.arg) else {
                    continue;
                };
                if limit.min.is_some_and(|min| value < min) || limit.max.is_some_and(|max| value > max) {
                    let unit = &limit.unit;
                    let bound = |b: Option<f64>| b.map_or("unbounded".to_string(), |b| format!("{b}{unit}"));
                    return Err(Error::PolicyDenied(format!(
                        "{} {} = {value}{unit} is outside the operator's limit of {} to {}; \
                         only the operator can change this limit",
                        plan.command,
                        limit.arg,
                        bound(limit.min),
                        bound(limit.max)
                    )));
                }
            }
        }
        // A preset sets levels the limits cannot see until they are in effect.
        if plan.recalls_settings && !self.limits.is_empty() {
            return Err(Error::PolicyDenied(format!(
                "{} loads settings stored in the instrument, which cannot be checked against \
                 the operator's limits on {}; set the values one by one instead",
                plan.command,
                self.limits
                    .iter()
                    .map(|l| l.command.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        match (plan.safety, self.actuate) {
            (SafetyClass::Read | SafetyClass::Configure, _) => Ok(Decision::Allow),
            (SafetyClass::Actuate, ActuatePolicy::Allow) => Ok(Decision::Allow),
            (SafetyClass::Actuate, ActuatePolicy::Confirm) => Ok(Decision::Confirm(format!(
                "{} can energize or switch hardware. It will send: {}",
                plan.command, plan.message
            ))),
            (SafetyClass::Actuate, ActuatePolicy::Deny) => Err(Error::PolicyDenied(format!(
                "{:?} can energize or switch hardware and is disabled by {}; \
                 the operator can enable such commands with --allow-actuate or a policy file",
                plan.command,
                self.scope()
            ))),
            (SafetyClass::Dangerous, _) => Err(Error::PolicyDenied(format!(
                "{:?} is classed dangerous (calibration, firmware, protection settings) \
                 and cannot be run through this server",
                plan.command
            ))),
        }
    }

    /// Decide whether a raw protocol command may be sent.
    pub fn check_raw(&self, command: &str) -> Result<Decision> {
        let single_query = !command.contains(';') && self.raw_reads.is_read(command);
        match self.raw {
            RawPolicy::All => Ok(Decision::Allow),
            RawPolicy::Queries | RawPolicy::Confirm if single_query => Ok(Decision::Allow),
            RawPolicy::Confirm => Ok(Decision::Confirm(format!(
                "A raw command will be sent to the instrument unchecked: {command}"
            ))),
            RawPolicy::Queries => Err(Error::PolicyDenied(format!(
                "raw access is limited to single commands that only read by {}, and {}; \
                 the operator can allow other raw commands with --allow-raw all",
                self.scope(),
                match &self.raw_reads {
                    RawReads::Queries if query_acts(command) => {
                        "this query runs a self-test, calibration or diagnostic"
                    }
                    RawReads::Queries => "this is not a single query (a command ending in '?')",
                    RawReads::Listed(_) => {
                        "on this device a '?' does not make a command a read, so only the \
                         driver's own read queries count"
                    }
                }
            ))),
            RawPolicy::Deny => Err(Error::PolicyDenied(format!(
                "raw access is disabled by {}; the operator can enable it with \
                 --allow-raw queries or --allow-raw all",
                self.scope()
            ))),
        }
    }
}
