//! The command model: every device function as a typed, documented command
//! that can be searched, validated and rendered to protocol text.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hwmcp_core::{Error, Result, SafetyClass};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::value::{parse_quantity, Channels, DashboardTag, Keyword, Kind, TypeSpec};

/// A number in a descriptor, written either plainly (`0.001`) or with a unit (`"1mV"`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Bound {
    Number(f64),
    Text(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawArg {
    name: String,
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default)]
    unit: String,
    min: Option<Bound>,
    max: Option<Bound>,
    #[serde(default)]
    values: Vec<String>,
    #[serde(default)]
    doc: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawReturns {
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    values: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawCommand {
    id: String,
    doc: String,
    safety: Option<SafetyClass>,
    #[serde(default)]
    args: Vec<RawArg>,
    set: Option<String>,
    get: Option<String>,
    action: Option<String>,
    returns: Option<RawReturns>,
    /// Pause after a set or action before the instrument is asked for errors.
    #[serde(default)]
    settle_ms: u64,
    /// The command loads settings stored in the instrument (a preset or a saved
    /// state), so what it sets is not in its arguments.
    #[serde(default)]
    recalls_settings: bool,
    /// The value `get` returns may be shown on the virtual bench.
    dashboard: Option<DashboardTag>,
}

fn type_spec(
    kind: Kind,
    unit: &str,
    min: Option<&Bound>,
    max: Option<&Bound>,
    values: &[String],
) -> Result<TypeSpec> {
    let bound = |b: Option<&Bound>| -> Result<Option<f64>> {
        match b {
            None => Ok(None),
            Some(Bound::Number(n)) => Ok(Some(*n)),
            Some(Bound::Text(text)) => parse_quantity(text, unit).map(Some),
        }
    };
    let (min, max) = (bound(min)?, bound(max)?);
    let fail = |why: &str| Err(Error::Driver(why.to_string()));
    match kind {
        Kind::Enum if values.is_empty() => return fail("an enum needs `values`"),
        Kind::Enum => {}
        _ if !values.is_empty() => return fail("`values` is only valid for type = \"enum\""),
        _ => {}
    }
    if !matches!(kind, Kind::Quantity | Kind::Int | Kind::Bytes) && (min.is_some() || max.is_some()) {
        return fail("`min` / `max` are only valid for quantities, integers and bytes");
    }
    if kind != Kind::Quantity && !unit.is_empty() {
        return fail("`unit` is only valid for type = \"quantity\"");
    }
    if matches!((min, max), (Some(min), Some(max)) if min > max) {
        return fail("`min` is greater than `max`");
    }
    Ok(TypeSpec {
        kind,
        unit: unit.to_string(),
        min,
        max,
        keywords: values.iter().map(|v| Keyword::new(v)).collect(),
    })
}

/// Protocol text with `{name}` placeholders.
#[derive(Debug, Clone)]
pub struct Template {
    text: String,
    placeholders: BTreeSet<String>,
}

impl Template {
    pub fn parse(text: &str) -> Result<Self> {
        let mut placeholders = BTreeSet::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            let close = rest[open..]
                .find('}')
                .ok_or_else(|| Error::Driver(format!("unclosed '{{' in template {text:?}")))?;
            let name = &rest[open + 1..open + close];
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(Error::Driver(format!(
                    "bad placeholder {{{name}}} in template {text:?}"
                )));
            }
            placeholders.insert(name.to_string());
            rest = &rest[open + close + 1..];
        }
        if rest.contains('}') || text.trim().is_empty() || text.contains(['\n', '\r']) {
            return Err(Error::Driver(format!("malformed template {text:?}")));
        }
        Ok(Self {
            text: text.trim().to_string(),
            placeholders,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn placeholders(&self) -> &BTreeSet<String> {
        &self.placeholders
    }

    pub fn is_query(&self) -> bool {
        self.text
            .split_whitespace()
            .next()
            .is_some_and(|header| header.ends_with('?'))
    }

    /// Substitute already rendered values. Every placeholder must be supplied.
    pub fn fill(&self, values: &[(String, String)]) -> String {
        // One pass over the template: a value is never searched for placeholders, so a
        // value containing `{other}` stays as it is instead of pulling in another argument.
        let mut out = String::with_capacity(self.text.len());
        let mut rest = self.text.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let named = after.find('}').and_then(|close| {
                let value = values.iter().find(|(name, _)| name == &after[..close])?;
                Some((close, &value.1))
            });
            match named {
                Some((close, value)) => {
                    out.push_str(value);
                    rest = &after[close + 1..];
                }
                None => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }
}

#[derive(Debug, Clone)]
pub struct Arg {
    pub name: String,
    pub doc: String,
    pub spec: TypeSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Set,
    Get,
    Action,
}

/// One device function.
#[derive(Debug, Clone)]
pub struct Command {
    pub id: String,
    pub doc: String,
    /// Applies to `set` and `action`. Reading a value back is [`SafetyClass::Read`],
    /// except for a query-only command classed `actuate` or `dangerous`, such as a
    /// bus read that drives the lines: its `get` keeps the declared class.
    pub safety: SafetyClass,
    /// Whether the descriptor states the class. Left out, it is `configure`,
    /// which is not accepted for instruments that source power or signals.
    pub safety_stated: bool,
    pub args: Vec<Arg>,
    pub set: Option<Template>,
    pub get: Option<Template>,
    pub action: Option<Template>,
    /// Type of the value `get` returns.
    pub returns: TypeSpec,
    pub settle: Duration,
    /// Loads settings stored in the instrument: their values cannot be checked
    /// against operator limits before they take effect.
    pub recalls_settings: bool,
    /// The value `get` returns may be shown on the virtual bench, where it is
    /// read repeatedly.
    pub dashboard: Option<DashboardTag>,
}

/// A validated request, ready for the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub command: String,
    pub operation: Operation,
    pub message: String,
    pub safety: SafetyClass,
    pub settle: Duration,
    /// The numeric arguments (quantities in their base unit, integers) by
    /// name, so operator limits can be checked against what will be sent.
    pub numbers: BTreeMap<String, f64>,
    /// The command loads stored settings whose values are not in `numbers`.
    pub recalls_settings: bool,
    /// The reply is a definite-length block, not a line.
    pub block: bool,
    /// The reply is several lines, up to an empty one.
    pub lines: bool,
}

impl Command {
    /// A query with no `set` that is classed `actuate` or `dangerous` changes
    /// something outside the instrument just by being asked, e.g. a bus read.
    pub fn query_actuates(&self) -> bool {
        self.set.is_none() && matches!(self.safety, SafetyClass::Actuate | SafetyClass::Dangerous)
    }

    pub(crate) fn from_raw(raw: RawCommand, channels: Option<&Channels>) -> Result<Self> {
        let id = raw.id.clone();
        let err = |why: String| Error::Driver(format!("command {id:?}: {why}"));
        let wrap = |e: Error| err(e.to_string().trim_start_matches("driver error: ").to_string());

        let valid_id = !id.is_empty()
            && id.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            });
        if !valid_id {
            return Err(err(
                "id must be dotted lowercase words, like \"channel.scale\"".into()
            ));
        }
        if raw.doc.trim().is_empty() {
            return Err(err("doc is required".into()));
        }

        let mut args = Vec::new();
        for a in &raw.args {
            let spec =
                type_spec(a.kind, &a.unit, a.min.as_ref(), a.max.as_ref(), &a.values).map_err(|e| {
                    err(format!(
                        "argument {:?}: {}",
                        a.name,
                        e.to_string().trim_start_matches("driver error: ")
                    ))
                })?;
            if matches!(a.kind, Kind::Block | Kind::Lines) {
                return Err(err(format!(
                    "argument {:?}: block and lines are only types of reply",
                    a.name
                )));
            }
            if a.kind == Kind::Channel && channels.is_none() {
                return Err(err(
                    "uses a channel argument but the driver has no [topology] channel".into(),
                ));
            }
            if args.iter().any(|other: &Arg| other.name == a.name) {
                return Err(err(format!("argument {:?} is defined twice", a.name)));
            }
            args.push(Arg {
                name: a.name.clone(),
                doc: a.doc.clone(),
                spec,
            });
        }

        let template = |t: &Option<String>| t.as_deref().map(Template::parse).transpose().map_err(wrap);
        let (set, get, action) = (template(&raw.set)?, template(&raw.get)?, template(&raw.action)?);

        match (&set, &get, &action) {
            (None, None, None) => return Err(err("needs at least one of set, get, action".into())),
            (_, _, Some(_)) if set.is_some() || get.is_some() => {
                return Err(err("action cannot be combined with set or get".into()))
            }
            _ => {}
        }
        for (form, template, query) in [
            ("set", &set, false),
            ("get", &get, true),
            ("action", &action, false),
        ] {
            let Some(template) = template else { continue };
            if template.is_query() != query {
                let expected = if query {
                    "must be a query (header ending in '?')"
                } else {
                    "must not be a query"
                };
                return Err(err(format!("{form} {expected}")));
            }
            for name in template.placeholders() {
                if !args.iter().any(|a| &a.name == name) {
                    return Err(err(format!(
                        "{form} uses {{{name}}} but no such argument is declared"
                    )));
                }
            }
        }
        let used: BTreeSet<&String> = [&set, &get, &action]
            .into_iter()
            .flatten()
            .flat_map(Template::placeholders)
            .collect();
        if let Some(unused) = args.iter().find(|a| !used.contains(&a.name)) {
            return Err(err(format!(
                "argument {:?} is not used by any template",
                unused.name
            )));
        }
        // The operation is chosen from the argument names supplied, so set and get must differ.
        if let (Some(set), Some(get)) = (&set, &get) {
            if !get.placeholders().is_subset(set.placeholders()) || get.placeholders() == set.placeholders() {
                return Err(err(
                    "set must take the arguments of get plus at least one more".into()
                ));
            }
        }

        // By default a value reads back with the type it is written with.
        let written: Vec<&Arg> = match (&set, &get) {
            (Some(set), Some(get)) => args
                .iter()
                .filter(|a| set.placeholders().contains(&a.name) && !get.placeholders().contains(&a.name))
                .collect(),
            _ => Vec::new(),
        };
        let returns = match (&raw.returns, written.as_slice()) {
            (Some(r), _) => type_spec(r.kind, &r.unit, None, None, &r.values).map_err(wrap)?,
            (None, [only]) => only.spec.clone(),
            (None, _) => TypeSpec::text(),
        };
        if raw.returns.is_some() && get.is_none() {
            return Err(err("returns is only meaningful with get".into()));
        }
        if DashboardTag::shown(&raw.dashboard) {
            DashboardTag::check(&raw.dashboard).map_err(err)?;
            let Some(get) = &get else {
                return Err(err(
                    "dashboard needs a get: the virtual bench shows values it can read".into(),
                ));
            };
            // The bench reads without being asked each time, so only plain reads qualify.
            let safety = raw.safety.unwrap_or(SafetyClass::Configure);
            if set.is_none() && matches!(safety, SafetyClass::Actuate | SafetyClass::Dangerous) {
                return Err(err(
                    "dashboard: this get acts on the hardware (its class is kept), so it cannot be read repeatedly".into(),
                ));
            }
            let selected: Vec<&Arg> = args
                .iter()
                .filter(|a| get.placeholders().contains(&a.name))
                .collect();
            if !matches!(
                selected.as_slice(),
                [] | [Arg {
                    spec: TypeSpec {
                        kind: Kind::Channel,
                        ..
                    },
                    ..
                }]
            ) {
                return Err(err(
                    "dashboard: get may take no argument, or one channel; other arguments cannot be chosen on the bench".into(),
                ));
            }
        }

        Ok(Self {
            id,
            doc: raw.doc.trim().to_string(),
            safety: raw.safety.unwrap_or(SafetyClass::Configure),
            safety_stated: raw.safety.is_some(),
            args,
            set,
            get,
            action,
            returns,
            dashboard: raw
                .dashboard
                .clone()
                .filter(|_| DashboardTag::shown(&raw.dashboard)),
            settle: Duration::from_millis(raw.settle_ms),
            recalls_settings: raw.recalls_settings,
        })
    }

    fn forms(&self) -> impl Iterator<Item = (Operation, &Template)> {
        [
            (Operation::Set, &self.set),
            (Operation::Get, &self.get),
            (Operation::Action, &self.action),
        ]
        .into_iter()
        .filter_map(|(operation, template)| template.as_ref().map(|t| (operation, t)))
    }

    /// Human and model readable summary of how the command can be called.
    pub fn usage(&self) -> String {
        self.forms()
            .map(|(operation, template)| {
                let names: Vec<&str> = template.placeholders().iter().map(String::as_str).collect();
                let verb = match operation {
                    Operation::Set => "set",
                    Operation::Get => "get",
                    Operation::Action => "run",
                };
                format!("{verb} with args {{{}}}", names.join(", "))
            })
            .collect::<Vec<_>>()
            .join(" or ")
    }

    /// The command on one line, for an overview:
    /// `channel.scale set(channel, value) | get(channel); channel: 1..4, value: V 0.001..10. Doc.`
    pub fn line(&self, channels: Option<&Channels>) -> String {
        let forms: Vec<String> = self
            .forms()
            .map(|(operation, template)| {
                let names: Vec<&str> = template.placeholders().iter().map(String::as_str).collect();
                let verb = match operation {
                    Operation::Set => "set",
                    Operation::Get => "get",
                    Operation::Action => "run",
                };
                format!("{verb}({})", names.join(", "))
            })
            .collect();
        let args: Vec<String> = self
            .args
            .iter()
            .map(|a| {
                let spec = &a.spec;
                let mut text = format!("{}: ", a.name);
                text += &if !spec.keywords.is_empty() {
                    let names: Vec<&str> = spec.keywords.iter().map(|k| k.name.as_str()).collect();
                    names.join("/")
                } else if spec.unit.is_empty() {
                    json!(spec.kind).as_str().unwrap_or_default().to_string()
                } else {
                    spec.unit.clone()
                };
                let (min, max) = match (spec.kind, channels) {
                    (Kind::Channel, Some(channels)) => (Some(1.0), Some(f64::from(channels.count))),
                    _ => (spec.min, spec.max),
                };
                match (min, max) {
                    (Some(min), Some(max)) => text += &format!(" {min}..{max}"),
                    (Some(min), None) => text += &format!(" from {min}"),
                    (None, Some(max)) => text += &format!(" up to {max}"),
                    (None, None) => {}
                }
                if !a.doc.is_empty() {
                    text += &format!(" ({})", a.doc.trim_end_matches('.'));
                }
                text
            })
            .collect();
        let mut line = format!("{} {}", self.id, forms.join(" | "));
        if !args.is_empty() {
            line += &format!("; {}", args.join(", "));
        }
        if matches!(self.safety, SafetyClass::Actuate | SafetyClass::Dangerous) {
            line += &format!(" [{}]", json!(self.safety).as_str().unwrap_or_default());
        }
        format!("{line}. {}", self.doc)
    }

    /// Validate arguments, choose the operation they imply and render the message.
    pub fn plan(&self, args: &Map<String, Value>, channels: Option<&Channels>) -> Result<Plan> {
        let supplied: BTreeSet<String> = args.keys().cloned().collect();
        let (operation, template) = self
            .forms()
            .find(|(_, t)| *t.placeholders() == supplied)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "command {:?} cannot be called with args {{{}}}; use: {}",
                    self.id,
                    supplied.into_iter().collect::<Vec<_>>().join(", "),
                    self.usage()
                ))
            })?;
        let mut rendered = Vec::new();
        let mut numbers = BTreeMap::new();
        for arg in self
            .args
            .iter()
            .filter(|a| template.placeholders().contains(&a.name))
        {
            let text = arg.spec.render(&arg.name, &args[&arg.name], channels)?;
            if matches!(arg.spec.kind, Kind::Quantity | Kind::Int) {
                if let Ok(number) = text.parse() {
                    numbers.insert(arg.name.clone(), number);
                }
            }
            rendered.push((arg.name.clone(), text));
        }
        Ok(Plan {
            command: self.id.clone(),
            operation,
            message: template.fill(&rendered),
            safety: if operation == Operation::Get && !self.query_actuates() {
                SafetyClass::Read
            } else {
                self.safety
            },
            settle: if operation == Operation::Get {
                Duration::ZERO
            } else {
                self.settle
            },
            numbers,
            recalls_settings: self.recalls_settings && operation != Operation::Get,
            block: self.returns.kind == Kind::Block && operation == Operation::Get,
            lines: self.returns.kind == Kind::Lines && operation == Operation::Get,
        })
    }

    /// Machine-readable description for `search_commands`.
    pub fn describe(&self, channels: Option<&Channels>) -> Value {
        let form = |template: &Option<Template>| {
            template
                .as_ref()
                .map(|t| t.placeholders().iter().cloned().collect::<Vec<String>>())
        };
        let spec = |spec: &TypeSpec| {
            let mut out = Map::new();
            out.insert("type".into(), json!(spec.kind));
            if !spec.unit.is_empty() {
                out.insert("unit".into(), json!(spec.unit));
            }
            if let Some(min) = spec.min {
                out.insert("min".into(), json!(min));
            }
            if let Some(max) = spec.max {
                out.insert("max".into(), json!(max));
            }
            if !spec.keywords.is_empty() {
                out.insert(
                    "values".into(),
                    json!(spec.keywords.iter().map(|k| &k.name).collect::<Vec<_>>()),
                );
            }
            if let (Kind::Channel, Some(channels)) = (spec.kind, channels) {
                out.insert("min".into(), json!(1));
                out.insert("max".into(), json!(channels.count));
            }
            out
        };
        let args: Vec<Value> = self
            .args
            .iter()
            .map(|a| {
                let mut out = spec(&a.spec);
                out.insert("name".into(), json!(a.name));
                if !a.doc.is_empty() {
                    out.insert("doc".into(), json!(a.doc));
                }
                Value::Object(out)
            })
            .collect();
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("doc".into(), json!(self.doc));
        out.insert("safety".into(), json!(self.safety));
        out.insert("args".into(), json!(args));
        for (name, template) in [("set", &self.set), ("get", &self.get), ("run", &self.action)] {
            if let Some(names) = form(template) {
                out.insert(format!("{name}_args"), json!(names));
            }
        }
        if self.get.is_some() {
            out.insert("returns".into(), Value::Object(spec(&self.returns)));
        }
        Value::Object(out)
    }

    /// Relevance of this command to a search query; zero means no match.
    pub fn score(&self, words: &[String]) -> u32 {
        let id_parts: Vec<&str> = self.id.split(['.', '_']).collect();
        let doc = self.doc.to_ascii_lowercase();
        let mut total = 0;
        for word in words {
            let mut score = 0;
            if id_parts.iter().any(|part| part == word) {
                score += 6;
            } else if self.id.contains(word.as_str()) {
                score += 3;
            }
            if doc.contains(word.as_str()) {
                score += 2;
            }
            let in_args = self.args.iter().any(|a| {
                a.name.contains(word.as_str())
                    || a.doc.to_ascii_lowercase().contains(word.as_str())
                    || a.spec.keywords.iter().any(|k| k.name.contains(word.as_str()))
            });
            score += u32::from(in_args);
            // Every word of the query has to be found somewhere.
            if score == 0 {
                return 0;
            }
            total += score;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_template_is_filled_in_one_pass() {
        let template = Template::parse("SET {name} {value};LIMIT {limit}").unwrap();
        let plain = pairs(&[("name", "CH1"), ("value", "5"), ("limit", "10")]);
        assert_eq!(template.fill(&plain), "SET CH1 5;LIMIT 10");
        // A value that looks like a placeholder is text, whatever order the values come in.
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let all = [("name", "{limit}"), ("value", "{name}{value}"), ("limit", "10")];
            let values = pairs(&order.map(|i| all[i]));
            assert_eq!(template.fill(&values), "SET {limit} {name}{value};LIMIT 10");
        }
        // A placeholder used twice is filled twice; braces that name nothing stay.
        let twice = Template::parse("{a}:{a}").unwrap();
        assert_eq!(twice.fill(&pairs(&[("a", "x{a}")])), "x{a}:x{a}");
    }
}
