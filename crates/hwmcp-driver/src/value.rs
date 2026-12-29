//! Typed values: how arguments are checked and rendered for the wire, and how
//! responses are turned back into structured data.

use hwmcp_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A physical quantity: a number with a unit, e.g. `0.2` or `"200mV"`.
    Quantity,
    Int,
    Bool,
    /// One of a fixed set of keywords.
    Enum,
    /// Text sent in double quotes.
    String,
    /// Text sent as it is, for instruments that take the quotes as part of it.
    Text,
    /// Text of several lines that arrives as a definite-length block. Only for replies.
    Block,
    /// Text of several lines that ends with an empty line. Only for replies.
    Lines,
    /// Raw bytes, written in hex (`"0A FF"`). `min` / `max` bound how many.
    Bytes,
    /// An instrument channel number, 1-based.
    Channel,
}

/// One keyword of an enum, written in SCPI notation in the descriptor
/// (`POSitive`): uppercase letters are the short form.
#[derive(Debug, Clone, PartialEq)]
pub struct Keyword {
    /// What the model sees and sends: the lowercase long form (`positive`).
    pub name: String,
    long: String,
    short: String,
}

impl Keyword {
    pub fn new(token: &str) -> Self {
        Self {
            name: token.to_ascii_lowercase(),
            long: token.to_ascii_uppercase(),
            short: token.chars().filter(|c| !c.is_ascii_lowercase()).collect(),
        }
    }

    fn matches(&self, text: &str) -> bool {
        text.eq_ignore_ascii_case(&self.long) || text.eq_ignore_ascii_case(&self.short)
    }
}

/// The type of an argument or of a response.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeSpec {
    pub kind: Kind,
    /// Base unit for quantities (`V`, `s`, `Hz`), empty otherwise.
    pub unit: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub keywords: Vec<Keyword>,
}

/// The `dashboard` key of a measurement or a readable command: the value may be
/// placed on the virtual bench and read again and again while it is shown.
/// Written `dashboard = true`, or `dashboard = "Output voltage"` to say what the
/// tile is called.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum DashboardTag {
    Flag(bool),
    Label(String),
}

/// Longest name of a dashboard value, in characters.
pub const DASHBOARD_LABEL_CHARS: usize = 40;

impl DashboardTag {
    /// `dashboard = false` is the same as leaving the key out.
    pub fn shown(tag: &Option<Self>) -> bool {
        !matches!(tag, None | Some(Self::Flag(false)))
    }

    /// The name on the tile: the one given, or one made from `id` (`voltage_dc` → `Voltage dc`).
    pub fn label(tag: &Option<Self>, id: &str) -> String {
        if let Some(Self::Label(label)) = tag {
            return label.trim().to_string();
        }
        let words = id.replace(['_', '.'], " ");
        let mut letters = words.chars();
        match letters.next() {
            Some(first) => first.to_uppercase().chain(letters).collect(),
            None => String::new(),
        }
    }

    pub fn check(tag: &Option<Self>) -> std::result::Result<(), String> {
        match tag {
            Some(Self::Label(label)) if label.trim().is_empty() => {
                Err("dashboard: the name is empty; write `dashboard = true` to use the default".into())
            }
            Some(Self::Label(label)) if label.chars().count() > DASHBOARD_LABEL_CHARS => Err(format!(
                "dashboard: the name is longer than {DASHBOARD_LABEL_CHARS} characters"
            )),
            Some(Self::Label(label)) if label.chars().any(char::is_control) => {
                Err("dashboard: the name contains control characters".into())
            }
            _ => Ok(()),
        }
    }
}

/// How channel numbers map to protocol text, e.g. `CHANnel{n}` with four channels.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channels {
    pub count: u32,
    pub scpi: String,
}

impl Channels {
    pub fn render(&self, n: u32) -> String {
        self.scpi.replace("{n}", &n.to_string())
    }
}

/// SI prefixes as decimal exponents.
const PREFIXES: &[(&str, i32)] = &[
    ("p", -12),
    ("n", -9),
    ("u", -6),
    ("µ", -6),
    ("μ", -6),
    ("m", -3),
    ("k", 3),
    ("M", 6),
    ("G", 9),
];

/// Parse a quantity given as text: `"200mV"`, `"1.5 V"`, `"2e-3"`, `"50u"`.
/// The unit may be omitted; if present it must be `unit`.
pub fn parse_quantity(text: &str, unit: &str) -> Result<f64> {
    let bad = || {
        let example = if unit.is_empty() {
            "\"1.5\" or \"200m\"".to_string()
        } else {
            format!("\"1.5{unit}\" or \"200m{unit}\"")
        };
        Error::Unsupported(format!(
            "cannot read {text:?} as a quantity in {unit:?}; write it like {example}"
        ))
    };
    let text = text.trim();
    // Longest numeric prefix that parses; "1e-3" must not stop at "1".
    let split = (1..=text.len())
        .rev()
        .filter(|&i| text.is_char_boundary(i))
        .find(|&i| text[..i].parse::<f64>().is_ok() && !text[..i].ends_with(|c: char| c.is_alphabetic()))
        .ok_or_else(bad)?;
    let (number, suffix) = (&text[..split], text[split..].trim());

    let exponent = if suffix.is_empty() || suffix == unit {
        0
    } else {
        PREFIXES
            .iter()
            .find(|(prefix, _)| {
                suffix
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.is_empty() || rest == unit)
            })
            .map(|&(_, exponent)| exponent)
            .ok_or_else(bad)?
    };
    // Apply the prefix in decimal, not by multiplying floats: "50u" must be
    // exactly the number written as 50e-6, so it renders back as 0.00005.
    let (mantissa, own_exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, e)) => (mantissa, e.parse::<i32>().map_err(|_| bad())?),
        None => (number, 0),
    };
    // An exponent the size of an i32 is nonsense, not a quantity; it must not wrap.
    let exponent = own_exponent.checked_add(exponent).ok_or_else(bad)?;
    let value: f64 = format!("{mantissa}e{exponent}").parse().map_err(|_| bad())?;
    if !value.is_finite() {
        return Err(bad());
    }
    if value.is_finite() {
        Ok(value)
    } else {
        Err(bad())
    }
}

impl TypeSpec {
    pub fn text() -> Self {
        Self {
            kind: Kind::String,
            unit: String::new(),
            min: None,
            max: None,
            keywords: Vec::new(),
        }
    }

    fn check_range(&self, name: &str, value: f64) -> Result<()> {
        let unit = &self.unit;
        if self.min.is_some_and(|min| value < min) || self.max.is_some_and(|max| value > max) {
            let bound = |b: Option<f64>| b.map_or("unbounded".to_string(), |b| format!("{b}{unit}"));
            return Err(Error::Unsupported(format!(
                "{name} = {value}{unit} is outside the allowed range {} to {}",
                bound(self.min),
                bound(self.max)
            )));
        }
        Ok(())
    }

    /// A valid value for an argument of this type, for tests and lint.
    pub fn sample(&self) -> Value {
        match self.kind {
            Kind::Quantity => json!(self.min.or(self.max).unwrap_or(1.0)),
            Kind::Int => json!(self.min.or(self.max).unwrap_or(1.0) as i64),
            Kind::Bool => json!(true),
            Kind::Enum => json!(self.keywords.first().map(|k| k.name.clone()).unwrap_or_default()),
            Kind::String | Kind::Text | Kind::Block | Kind::Lines => json!("TEST"),
            Kind::Bytes => json!("00".repeat(self.min.unwrap_or(1.0).max(1.0) as usize)),
            Kind::Channel => json!(1),
        }
    }

    /// Validate an argument and turn it into protocol text.
    pub fn render(&self, name: &str, value: &Value, channels: Option<&Channels>) -> Result<String> {
        let wrong = |expected: &str| Error::Unsupported(format!("{name} must be {expected}, got {value}"));
        match self.kind {
            Kind::Quantity => {
                let number = match value {
                    Value::Number(n) => n.as_f64().ok_or_else(|| wrong("a number"))?,
                    Value::String(s) => parse_quantity(s, &self.unit)?,
                    _ => return Err(wrong("a number or a string like \"200mV\"")),
                };
                if !number.is_finite() {
                    return Err(wrong("a finite number"));
                }
                self.check_range(name, number)?;
                Ok(format!("{number}"))
            }
            Kind::Int => {
                let number = value.as_i64().ok_or_else(|| wrong("an integer"))?;
                self.check_range(name, number as f64)?;
                Ok(number.to_string())
            }
            Kind::Bool => Ok(if value.as_bool().ok_or_else(|| wrong("true or false"))? {
                "ON"
            } else {
                "OFF"
            }
            .into()),
            Kind::Enum => {
                let names = || {
                    self.keywords
                        .iter()
                        .map(|k| k.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let text = value
                    .as_str()
                    .ok_or_else(|| wrong(&format!("one of: {}", names())))?;
                self.keywords
                    .iter()
                    .find(|k| k.matches(text.trim()))
                    .map(|k| k.short.clone())
                    .ok_or_else(|| wrong(&format!("one of: {}", names())))
            }
            Kind::String => {
                let text = value.as_str().ok_or_else(|| wrong("a string"))?;
                // Quotes would end the string early; control characters could end the message.
                if text.chars().any(|c| c == '"' || c.is_control()) || !text.is_ascii() {
                    return Err(wrong("plain ASCII text without quotes or control characters"));
                }
                Ok(format!("\"{text}\""))
            }
            Kind::Text => {
                let text = value.as_str().ok_or_else(|| wrong("a string"))?;
                // Without quotes around it, a comma would start another argument and a
                // semicolon another command.
                if text.is_empty()
                    || text.trim() != text
                    || text
                        .chars()
                        .any(|c| matches!(c, '"' | '\'' | ',' | ';') || c.is_control())
                    || !text.is_ascii()
                {
                    return Err(wrong(
                        "plain ASCII text without quotes, commas, semicolons, control characters \
                         or spaces around it",
                    ));
                }
                Ok(text.to_string())
            }
            Kind::Block | Kind::Lines => Err(wrong("left out: this type is only for replies")),
            Kind::Bytes => {
                let text = value.as_str().ok_or_else(|| wrong("a string of hex bytes"))?;
                let hex: String = text.chars().filter(|c| *c != ' ').collect();
                if hex.is_empty()
                    || !hex.len().is_multiple_of(2)
                    || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(wrong("bytes in hex, two digits each, like \"0A FF\""));
                }
                let count = (hex.len() / 2) as f64;
                if self.min.is_some_and(|min| count < min) || self.max.is_some_and(|max| count > max) {
                    let bound = |b: Option<f64>| b.map_or("any number of".to_string(), |b| b.to_string());
                    return Err(Error::Unsupported(format!(
                        "{name} has {count} bytes; allowed are {} to {}",
                        bound(self.min),
                        bound(self.max)
                    )));
                }
                Ok(hex.to_ascii_uppercase())
            }
            Kind::Channel => {
                let channels = channels.ok_or_else(|| {
                    Error::Driver("channel argument used but the driver declares no channels".into())
                })?;
                let expected = format!("a channel number from 1 to {}", channels.count);
                let n = value
                    .as_u64()
                    .filter(|n| (1..=u64::from(channels.count)).contains(n));
                Ok(channels.render(n.ok_or_else(|| wrong(&expected))? as u32))
            }
        }
    }

    /// Turn a response into structured data. Text that does not fit the
    /// declared type is passed through unchanged rather than rejected: the
    /// instrument's own words are more useful than a parse error.
    pub fn parse(&self, response: &str, channels: Option<&Channels>) -> Value {
        let text = response.trim();
        let number = hwmcp_protocol_number(text);
        match self.kind {
            Kind::Quantity => match number {
                Some(value) if value.abs() >= hwmcp_core::SCPI_OVERLOAD => {
                    json!({ "value": null, "unit": self.unit, "overload": true })
                }
                Some(value) => json!({ "value": value, "unit": self.unit }),
                None => json!(text),
            },
            Kind::Int => match number {
                Some(value) if value.fract() == 0.0 && value.abs() < 9e15 => json!(value as i64),
                _ => json!(text),
            },
            Kind::Bool => match text.to_ascii_uppercase().as_str() {
                "1" | "ON" => json!(true),
                "0" | "OFF" => json!(false),
                _ => json!(text),
            },
            Kind::Enum => match self.keywords.iter().find(|k| k.matches(text)) {
                Some(keyword) => json!(keyword.name),
                None => json!(text),
            },
            Kind::String | Kind::Text => json!(text.trim_matches('"')),
            Kind::Bytes | Kind::Block | Kind::Lines => json!(text),
            Kind::Channel => channels
                .and_then(|c| (1..=c.count).find(|&n| Keyword::new(&c.render(n)).matches(text)))
                .map_or(json!(text), |n| json!(n)),
        }
    }
}

/// Parse a whole numeric response (no trailing unit suffix accepted here).
fn hwmcp_protocol_number(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: Kind) -> TypeSpec {
        TypeSpec {
            kind,
            ..TypeSpec::text()
        }
    }

    #[test]
    fn quantities_with_prefixes_and_units() {
        let q = |text| parse_quantity(text, "V").unwrap();
        assert_eq!(q("200mV"), 0.2);
        assert_eq!(q("1.5 V"), 1.5);
        assert_eq!(q("2e-3"), 0.002);
        assert_eq!(q("1E3mV"), 1.0);
        assert_eq!(q("50u"), 50e-6);
        assert_eq!(q("50µV"), 50e-6);
        assert_eq!(q("-3 kV"), -3000.0);
        assert_eq!(q("5"), 5.0);
        // "m" is both a prefix and a unit: metres stay metres.
        assert_eq!(parse_quantity("5m", "m").unwrap(), 5.0);
        assert_eq!(parse_quantity("5mm", "m").unwrap(), 0.005);
        assert_eq!(parse_quantity("20MHz", "Hz").unwrap(), 20e6);
        assert_eq!(parse_quantity("20mHz", "Hz").unwrap(), 0.02);
    }

    #[test]
    fn rejects_wrong_units_and_garbage() {
        for bad in [
            "200mA",
            "fast",
            "",
            "1.5 volts",
            "1..5V",
            "V",
            "inf",
            "nan",
            "1e999",
        ] {
            assert!(parse_quantity(bad, "V").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn renders_quantities_with_range_checks() {
        let volts = TypeSpec {
            unit: "V".into(),
            min: Some(0.001),
            max: Some(10.0),
            ..spec(Kind::Quantity)
        };
        assert_eq!(volts.render("value", &json!("200mV"), None).unwrap(), "0.2");
        assert_eq!(volts.render("value", &json!(5), None).unwrap(), "5");
        assert_eq!(volts.render("value", &json!(1e-3), None).unwrap(), "0.001");
        let error = volts.render("value", &json!(30), None).unwrap_err().to_string();
        assert!(
            error.contains("outside the allowed range 0.001V to 10V"),
            "{error}"
        );
        assert!(volts.render("value", &json!("0.5mV"), None).is_err());
        assert!(volts.render("value", &json!(true), None).is_err());
        // Tiny values render without exponent surprises.
        let time = TypeSpec {
            unit: "s".into(),
            ..spec(Kind::Quantity)
        };
        assert_eq!(time.render("t", &json!("5ns"), None).unwrap(), "0.000000005");
    }

    #[test]
    fn renders_other_kinds() {
        assert_eq!(spec(Kind::Bool).render("on", &json!(true), None).unwrap(), "ON");
        assert_eq!(spec(Kind::Bool).render("on", &json!(false), None).unwrap(), "OFF");
        assert!(spec(Kind::Bool).render("on", &json!("yes"), None).is_err());

        let count = TypeSpec {
            min: Some(2.0),
            max: Some(1024.0),
            ..spec(Kind::Int)
        };
        assert_eq!(count.render("n", &json!(16), None).unwrap(), "16");
        assert!(count.render("n", &json!(1), None).is_err());
        assert!(count.render("n", &json!(2.5), None).is_err());

        let slope = TypeSpec {
            keywords: ["POSitive", "NEGative", "RFALl"].map(Keyword::new).to_vec(),
            ..spec(Kind::Enum)
        };
        for accepted in ["positive", "POS", "Positive"] {
            assert_eq!(slope.render("slope", &json!(accepted), None).unwrap(), "POS");
        }
        let error = slope.render("slope", &json!("up"), None).unwrap_err().to_string();
        assert!(error.contains("positive, negative, rfall"), "{error}");
        // A prefix that is neither short nor long form is not accepted.
        assert!(slope.render("slope", &json!("POSI"), None).is_err());

        let channels = Channels {
            count: 4,
            scpi: "CHANnel{n}".into(),
        };
        assert_eq!(
            spec(Kind::Channel)
                .render("channel", &json!(2), Some(&channels))
                .unwrap(),
            "CHANnel2"
        );
        for bad in [json!(0), json!(5), json!("1"), json!(-1), json!(1.5)] {
            assert!(
                spec(Kind::Channel)
                    .render("channel", &bad, Some(&channels))
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn strings_cannot_smuggle_commands() {
        let bytes = TypeSpec {
            min: Some(1.0),
            max: Some(2.0),
            ..spec(Kind::Bytes)
        };
        assert_eq!(bytes.render("data", &json!("0a fF"), None).unwrap(), "0AFF");
        assert_eq!(bytes.sample(), json!("00"));
        for bad in [
            json!(""),
            json!("0"),
            json!("0x0A"),
            json!("GG"),
            json!("00 11 22"),
            json!(10),
        ] {
            assert!(bytes.render("data", &bad, None).is_err(), "{bad}");
        }

        let text = spec(Kind::String);
        assert_eq!(
            text.render("label", &json!("VCC 3V3"), None).unwrap(),
            "\"VCC 3V3\""
        );
        for bad in ["a\"b", "a\nOUTP ON", "a\rb", "tab\there", "naïve"] {
            assert!(text.render("label", &json!(bad), None).is_err(), "{bad:?}");
        }

        let bare = spec(Kind::Text);
        assert_eq!(
            bare.render("path", &json!("C:/a b.png"), None).unwrap(),
            "C:/a b.png"
        );
        for bad in [
            "", " a", "a ", "a,b", "a;*RST", "a\n*RST", "a\"b", "it's", "naïve",
        ] {
            assert!(bare.render("path", &json!(bad), None).is_err(), "{bad:?}");
        }
        assert!(bare.render("path", &json!(1), None).is_err());
    }

    #[test]
    fn parses_responses() {
        let volts = TypeSpec {
            unit: "V".into(),
            ..spec(Kind::Quantity)
        };
        assert_eq!(
            volts.parse("2.000000e-01\n", None),
            json!({ "value": 0.2, "unit": "V" })
        );
        assert_eq!(
            volts.parse("9.9E37", None),
            json!({ "value": null, "unit": "V", "overload": true })
        );
        assert_eq!(volts.parse("AUTO", None), json!("AUTO"));

        assert_eq!(spec(Kind::Int).parse("16", None), json!(16));
        assert_eq!(spec(Kind::Int).parse("1.600000e+01", None), json!(16));
        assert_eq!(spec(Kind::Bool).parse("1", None), json!(true));
        assert_eq!(spec(Kind::Bool).parse("off", None), json!(false));
        assert_eq!(spec(Kind::String).parse("\"hello\"", None), json!("hello"));

        let coupling = TypeSpec {
            keywords: ["AC", "DC", "GND"].map(Keyword::new).to_vec(),
            ..spec(Kind::Enum)
        };
        assert_eq!(coupling.parse("DC", None), json!("dc"));
        let sweep = TypeSpec {
            keywords: ["AUTO", "NORMal", "SINGle"].map(Keyword::new).to_vec(),
            ..spec(Kind::Enum)
        };
        assert_eq!(sweep.parse("NORM", None), json!("normal"));
        assert_eq!(sweep.parse("NORMAL", None), json!("normal"));
        assert_eq!(sweep.parse("WEIRD", None), json!("WEIRD"));

        let channels = Channels {
            count: 4,
            scpi: "CHANnel{n}".into(),
        };
        assert_eq!(spec(Kind::Channel).parse("CHAN3", Some(&channels)), json!(3));
        assert_eq!(spec(Kind::Channel).parse("CHANNEL1", Some(&channels)), json!(1));
        assert_eq!(spec(Kind::Channel).parse("EXT", Some(&channels)), json!("EXT"));
    }
}
