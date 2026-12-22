//! Tools for driver authors: a lint for descriptors, and coverage reports
//! that show how much of a driver recorded sessions exercise and how much of
//! an instrument's command list it maps.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hwmcp_core::SafetyClass;
use hwmcp_driver::value::Kind;
use hwmcp_driver::{Coverage, Driver, Protocol, Registry, Status};
use hwmcp_protocol::modbus::RegisterAccess;
use hwmcp_session::transcript::{Entry, Transcript};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub message: String,
}

/// The findings for each descriptor checked, labelled by file or driver id.
#[derive(Debug, Default)]
pub struct LintReport(pub Vec<(String, Vec<Finding>)>);

impl LintReport {
    pub fn counts(&self) -> (usize, usize) {
        let count = |severity| {
            self.0
                .iter()
                .flat_map(|(_, findings)| findings)
                .filter(|f| f.severity == severity)
                .count()
        };
        (count(Severity::Error), count(Severity::Warning))
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for (label, findings) in &self.0 {
            if findings.is_empty() {
                out.push_str(&format!("ok       {label}\n"));
            }
            for finding in findings {
                let tag = match finding.severity {
                    Severity::Error => "error  ",
                    Severity::Warning => "warning",
                };
                out.push_str(&format!("{tag}  {label}: {}\n", finding.message));
            }
        }
        let (errors, warnings) = self.counts();
        out.push_str(&format!(
            "{} descriptor(s) checked, {errors} error(s), {warnings} warning(s)\n",
            self.0.len()
        ));
        out
    }
}

/// Checks beyond what loading a descriptor already enforces.
pub fn lint_driver(driver: &Driver) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut add = |severity, message: String| findings.push(Finding { severity, message });

    // Every message the driver can send must make sense in its protocol.
    for (what, message) in driver.sample_messages() {
        let problem = match driver.protocol {
            Protocol::Modbus => match RegisterAccess::parse(&message) {
                Ok(Some(_)) => None,
                Ok(None) => Some("is not in the register dialect (REG, REG?, IREG?)".to_string()),
                Err(why) => Some(why),
            },
            Protocol::Bpio2 => (!hwmcp_protocol::bpio::allowed(&message))
                .then(|| "is not in the Bus Pirate 5 facade dialect".to_string()),
            Protocol::Dps150 => (!hwmcp_protocol::dps150::allowed(&message))
                .then(|| "is not in the DPS-150 facade dialect".to_string()),
            Protocol::Fnb58 => (!hwmcp_protocol::fnb58::allowed(&message))
                .then(|| "is not in the FNB58 facade dialect".to_string()),
            Protocol::Saleae => (!hwmcp_protocol::saleae::allowed(&message))
                .then(|| "is not in the Saleae facade dialect".to_string()),
            Protocol::Robotell => (!hwmcp_protocol::robotell::allowed(&message))
                .then(|| "is not in the Robotell USB-CAN facade dialect".to_string()),
            Protocol::Ch9143 => (!hwmcp_protocol::ch9143::allowed(&message))
                .then(|| "is not in the CH9143 facade dialect".to_string()),
            Protocol::Fx2Logic => (!hwmcp_protocol::fx2logic::allowed(&message))
                .then(|| "is not in the FX2 logic analyzer facade dialect".to_string()),
            Protocol::CcDebugger => (!hwmcp_protocol::ccdebugger::allowed(&message))
                .then(|| "is not in the CC Debugger facade dialect".to_string()),
            Protocol::Rtlsdr => (!hwmcp_protocol::rtlsdr::allowed(&message))
                .then(|| "is not in the RTL-SDR facade dialect".to_string()),
            Protocol::Ft4232h => (!hwmcp_protocol::ft4232h::allowed(&message))
                .then(|| "is not in the FT4232H facade dialect".to_string()),
            Protocol::Weact => (!hwmcp_protocol::weact::allowed(&message))
                .then(|| "is not in the WeAct Power Monitor facade dialect".to_string()),
            Protocol::NanovnaV2 => match hwmcp_protocol::nanovna2::Command::parse(&message) {
                Ok(Some(_)) => None,
                Ok(None) => {
                    Some("is not in the NanoVNA V2 dialect (MODEL?, FW?, REG, REG?, SWEEP?)".to_string())
                }
                Err(why) => Some(why),
            },
            Protocol::Ubertooth => match hwmcp_protocol::ubertooth::Command::parse(&message) {
                Ok(Some(_)) => None,
                Ok(None) => Some(
                    "is not in the Ubertooth adapter's dialect (see hwmcp_protocol::ubertooth)".to_string(),
                ),
                Err(why) => Some(why),
            },
            // A second line would be a second command the driver never declared.
            Protocol::Scpi | Protocol::Shell => message
                .contains(';')
                .then(|| "chains several commands with ';'; declare them separately".to_string()),
        };
        if let Some(problem) = problem {
            add(Severity::Error, format!("{what}: {message:?} {problem}"));
        }
    }

    if driver.status != Status::Simulated && !driver.fallback && driver.notes.is_empty() {
        add(
            Severity::Warning,
            "no notes: say which manual or source the driver was written from, and what is not mapped".into(),
        );
    }
    if driver.status == Status::Untested && driver.coverage == Coverage::Full {
        add(
            Severity::Warning,
            "claims full coverage but has never been run against the instrument".into(),
        );
    }
    for command in &driver.commands {
        if matches!(command.safety, SafetyClass::Actuate | SafetyClass::Dangerous) {
            for arg in &command.args {
                let numeric = matches!(arg.spec.kind, Kind::Quantity | Kind::Int | Kind::Bytes);
                if numeric && (arg.spec.min.is_none() || arg.spec.max.is_none()) {
                    add(
                        Severity::Warning,
                        format!(
                            "command {}: argument {:?} of an energizing command has no min and max",
                            command.id, arg.name
                        ),
                    );
                }
            }
        }
        // Words that suggest the command energizes or switches something.
        let energizing = [
            "output.enabled",
            "output.state",
            "relay",
            "source.voltage",
            "source.current",
        ];
        if command.safety == SafetyClass::Configure
            && (command.set.is_some() || command.action.is_some())
            && energizing.iter().any(|word| command.id.contains(word))
        {
            add(
                Severity::Warning,
                format!(
                    "command {}: looks like it energizes or switches hardware but is classed \"configure\"",
                    command.id
                ),
            );
        }
    }
    for measure in &driver.measures {
        if measure.doc.trim().is_empty() {
            add(Severity::Warning, format!("measure {}: no doc", measure.quantity));
        }
    }
    // The virtual bench shows what a driver marks for it; a driver that measures and marks
    // nothing cannot be put on it.
    if !driver.measures.is_empty() && driver.dashboard().is_empty() {
        add(
            Severity::Warning,
            "no value is marked `dashboard`: mark the measurements that are safe to read continuously, \
             so the device can be placed on the virtual bench"
                .to_string(),
        );
    }
    findings
}

pub fn lint_registry(registry: &Registry) -> LintReport {
    LintReport(
        registry
            .drivers()
            .iter()
            .map(|d| (d.id.clone(), lint_driver(d)))
            .collect(),
    )
}

fn descriptors(path: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() || entry.extension().is_some_and(|e| e == "toml") {
                descriptors(&entry, found)?;
            }
        }
    } else {
        found.push(path.to_path_buf());
    }
    Ok(())
}

pub fn lint_paths(paths: &[PathBuf]) -> Result<LintReport, String> {
    let mut files = Vec::new();
    for path in paths {
        descriptors(path, &mut files).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if files.is_empty() {
        return Err("no *.toml descriptors found".into());
    }
    let mut report = LintReport::default();
    let mut ids: BTreeMap<String, PathBuf> = BTreeMap::new();
    for file in files {
        let label = file.display().to_string();
        let loaded = std::fs::read_to_string(&file)
            .map_err(|e| e.to_string())
            .and_then(|source| {
                Driver::from_toml(&source, &label).map_err(|e| {
                    let text = e.to_string();
                    // The label is already in front of every finding.
                    text.trim_start_matches("driver error: ")
                        .trim_start_matches(&format!("{label}: "))
                        .to_string()
                })
            });
        let findings = match loaded {
            Err(message) => vec![Finding {
                severity: Severity::Error,
                message,
            }],
            Ok(driver) => {
                let mut findings = lint_driver(&driver);
                if let Some(other) = ids.insert(driver.id.clone(), file.clone()) {
                    findings.push(Finding {
                        severity: Severity::Error,
                        message: format!("driver id {:?} is also used by {}", driver.id, other.display()),
                    });
                }
                findings
            }
        };
        report.0.push((label, findings));
    }
    Ok(report)
}

/// What recorded sessions exercised, per driver.
#[derive(Debug, Default)]
pub struct Usage {
    sessions: BTreeMap<String, usize>,
    commands: BTreeMap<String, BTreeSet<String>>,
    quantities: BTreeMap<String, BTreeSet<String>>,
}

impl Usage {
    pub fn add(&mut self, driver: &str, transcript: &Transcript) {
        *self.sessions.entry(driver.to_string()).or_default() += 1;
        for entry in &transcript.entries {
            let Entry::Op(op) = entry else { continue };
            let (set, key) = match op["op"].as_str() {
                Some("invoke") => (&mut self.commands, "command"),
                Some("measure") => (&mut self.quantities, "quantity"),
                _ => continue,
            };
            if let Some(name) = op[key].as_str() {
                set.entry(driver.to_string())
                    .or_default()
                    .insert(name.to_string());
            }
        }
    }

    fn exercised<'a>(&'a self, driver: &Driver) -> (Vec<&'a str>, Vec<&'a str>) {
        let known = |set: &'a BTreeMap<String, BTreeSet<String>>, exists: &dyn Fn(&str) -> bool| {
            set.get(&driver.id)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .filter(|name| exists(name))
                .collect::<Vec<_>>()
        };
        (
            known(&self.commands, &|id| driver.command(id).is_ok()),
            known(&self.quantities, &|q| driver.measure(q).is_some()),
        )
    }
}

fn share(part: usize, whole: usize) -> String {
    if whole == 0 {
        "-".into()
    } else {
        format!("{part}/{whole}")
    }
}

/// One line per driver: what it declares and what recorded sessions exercise.
pub fn coverage_table(registry: &Registry, usage: &Usage) -> String {
    let mut out = format!(
        "{:<22} {:<10} {:<8} {:>8} {:>10} {:>9}\n",
        "driver", "status", "declared", "sessions", "commands", "measures"
    );
    for driver in registry.drivers() {
        let (commands, quantities) = usage.exercised(driver);
        out.push_str(&format!(
            "{:<22} {:<10} {:<8} {:>8} {:>10} {:>9}\n",
            driver.id,
            format!("{:?}", driver.status).to_lowercase(),
            format!("{:?}", driver.coverage).to_lowercase(),
            usage.sessions.get(&driver.id).copied().unwrap_or(0),
            share(commands.len(), driver.commands.len()),
            share(quantities.len(), driver.measures.len()),
        ));
    }
    out.push_str(
        "commands and measures: exercised by recorded sessions / declared by the driver.\n\
         \"declared\" is the driver's own claim about how much of the instrument it maps.\n",
    );
    out
}

/// A command header reduced to what identifies it: optional parts, numeric
/// suffixes and parameters removed, each word in its short form.
/// `:SOURce[<n>]:VOLTage[:LEVel]? {MIN|MAX}` and `SOUR1:VOLT` both give `SOUR:VOLT`.
pub fn normalize_header(text: &str) -> String {
    let mut plain = String::new();
    let mut depth = 0usize;
    for c in text.trim().chars() {
        match c {
            '[' | '<' | '{' => depth += 1,
            ']' | '>' | '}' => depth = depth.saturating_sub(1),
            c if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let header = plain.split_whitespace().next().unwrap_or_default();
    header
        .trim_end_matches('?')
        .split(':')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let word = word.trim_end_matches(|c: char| c.is_ascii_digit());
            // In the manual's notation the capitals are the short form.
            if word.chars().any(|c| c.is_ascii_lowercase()) && word.chars().any(|c| c.is_ascii_uppercase()) {
                word.chars().filter(|c| !c.is_ascii_lowercase()).collect()
            } else {
                word.to_ascii_uppercase()
            }
        })
        .collect::<Vec<String>>()
        .join(":")
}

/// One driver in detail: what no session exercises, and what a reference
/// command list has that the driver does not map.
pub fn coverage_detail(driver: &Driver, usage: &Usage, reference: Option<&str>) -> String {
    let (commands, quantities) = usage.exercised(driver);
    let mut out = format!(
        "{} ({})\n  status: {}, declared coverage: {}\n  recorded sessions: {}\n",
        driver.id,
        driver.name,
        format!("{:?}", driver.status).to_lowercase(),
        format!("{:?}", driver.coverage).to_lowercase(),
        usage.sessions.get(&driver.id).copied().unwrap_or(0),
    );
    let mut by_safety: BTreeMap<String, usize> = BTreeMap::new();
    for command in &driver.commands {
        *by_safety
            .entry(format!("{:?}", command.safety).to_lowercase())
            .or_default() += 1;
    }
    let classes: Vec<String> = by_safety.iter().map(|(k, n)| format!("{n} {k}")).collect();
    out.push_str(&format!(
        "  commands: {} declared ({}), {} exercised by sessions\n",
        driver.commands.len(),
        if classes.is_empty() {
            "none".to_string()
        } else {
            classes.join(", ")
        },
        commands.len()
    ));
    for command in driver
        .commands
        .iter()
        .filter(|c| !commands.contains(&c.id.as_str()))
    {
        out.push_str(&format!("    not exercised: {}\n", command.id));
    }
    out.push_str(&format!(
        "  measures: {} declared, {} exercised by sessions\n",
        driver.measures.len(),
        quantities.len()
    ));
    for measure in driver
        .measures
        .iter()
        .filter(|m| !quantities.contains(&m.quantity.as_str()))
    {
        out.push_str(&format!("    not exercised: {}\n", measure.quantity));
    }

    if let Some(reference) = reference {
        let mapped: BTreeSet<String> = driver
            .sample_messages()
            .iter()
            .map(|(_, message)| normalize_header(message))
            .collect();
        let listed: BTreeSet<String> = reference
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(normalize_header)
            .filter(|header| !header.is_empty())
            .collect();
        let missing: Vec<&String> = listed.difference(&mapped).collect();
        out.push_str(&format!(
            "  reference list: {} commands, {} mapped by the driver, {} not mapped\n",
            listed.len(),
            listed.len() - missing.len(),
            missing.len()
        ));
        for header in missing {
            out.push_str(&format!("    not mapped: {header}\n"));
        }
        if driver.protocol != Protocol::Scpi {
            out.push_str("  note: reference lists are compared as SCPI headers; this driver is not SCPI\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn driver(extra: &str, commands: &str) -> Driver {
        let source = format!(
            r#"
            [driver]
            id = "test.device"
            name = "Test device"
            class = ["multimeter"]
            status = "untested"
            idn_examples = ["ACME,X1,1,1"]
            {extra}
            [[match]]
            idn = {{ manufacturer = "ACME", model = "X1" }}
            {commands}
            "#
        );
        Driver::from_toml(&source, "test").unwrap()
    }

    fn messages(findings: &[Finding], severity: Severity) -> Vec<&str> {
        findings
            .iter()
            .filter(|f| f.severity == severity)
            .map(|f| f.message.as_str())
            .collect()
    }

    #[test]
    fn the_shipped_library_is_clean() {
        let report = lint_registry(&Registry::builtin().unwrap());
        assert_eq!(report.counts(), (0, 0), "{}", report.text());
        assert!(report.0.len() >= 11);
    }

    #[test]
    fn a_tidy_driver_has_no_findings() {
        let tidy = driver(
            "protocol = \"scpi\"\nnotes = \"From the X1 manual, rev 2.\"",
            r#"
            [[command]]
            id = "output.enabled"
            doc = "Output on or off."
            safety = "actuate"
            args = [{ name = "state", type = "bool" }]
            set = "OUTP {state}"
            get = "OUTP?"
            "#,
        );
        assert_eq!(lint_driver(&tidy), []);
    }

    #[test]
    fn a_driver_that_measures_is_asked_to_offer_something_to_the_virtual_bench() {
        let measure = |extra: &str| {
            driver(
                "protocol = \"scpi\"\nnotes = \"From the X1 manual, rev 2.\"",
                &format!(
                    "[[capability.measure]]\nquantity = \"voltage_dc\"\nunit = \"V\"\nquery = \"MEAS:VOLT?\"\ndoc = \"Voltage.\"\n{extra}"
                ),
            )
        };
        let warnings = lint_driver(&measure(""));
        assert_eq!(messages(&warnings, Severity::Error), Vec::<&str>::new());
        assert!(
            messages(&warnings, Severity::Warning)
                .iter()
                .any(|w| w.contains("marked `dashboard`")),
            "{warnings:?}"
        );
        assert_eq!(lint_driver(&measure("dashboard = \"DC voltage\"")), []);
    }

    #[test]
    fn habits_that_make_a_driver_unsafe_or_untrustworthy_are_flagged() {
        let sloppy = driver(
            "protocol = \"scpi\"\ncoverage = \"full\"",
            r#"
            [[capability.measure]]
            quantity = "voltage_dc"
            unit = "V"
            query = "MEAS:VOLT?"
            [[command]]
            id = "source.voltage"
            doc = "Voltage setpoint."
            args = [{ name = "value", type = "quantity", unit = "V" }]
            set = "VOLT {value}"
            get = "VOLT?"
            [[command]]
            id = "output.ramp"
            doc = "Ramp to a voltage."
            safety = "actuate"
            args = [{ name = "value", type = "quantity", unit = "V", min = 0 }]
            action = "RAMP {value}"
            [[command]]
            id = "system.both"
            doc = "Two things at once."
            action = "*CLS;*RST"
            "#,
        );
        let findings = lint_driver(&sloppy);
        let warnings = messages(&findings, Severity::Warning).join("\n");
        assert!(warnings.contains("no notes"), "{warnings}");
        assert!(warnings.contains("claims full coverage"), "{warnings}");
        assert!(
            warnings.contains("command source.voltage: looks like it energizes"),
            "{warnings}"
        );
        assert!(
            warnings.contains("command output.ramp: argument \"value\""),
            "{warnings}"
        );
        assert!(warnings.contains("measure voltage_dc: no doc"), "{warnings}");
        let errors = messages(&findings, Severity::Error);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("command system.both") && errors[0].contains("';'"));
    }

    #[test]
    fn modbus_templates_must_be_in_the_register_dialect() {
        let modbus = driver(
            "protocol = \"modbus\"\nnotes = \"n\"\n[identify]\nmanufacturer = \"ACME\"\nmodel = \"REG? 0 map=X1:7\"",
            r#"
            [[capability.measure]]
            quantity = "voltage_dc"
            unit = "V"
            query = "MEAS:VOLT?"
            doc = "Voltage."
            [[command]]
            id = "panel.level"
            doc = "Level."
            args = [{ name = "level", type = "int", min = 0, max = 5 }]
            set = "REG 99999 {level}"
            get = "REG? 72 x0"
            [[command]]
            id = "panel.locked"
            doc = "Lock."
            args = [{ name = "state", type = "bool" }]
            set = "REG 15 {state}"
            get = "REG? 15"
            "#,
        );
        let findings = lint_driver(&modbus);
        let errors = messages(&findings, Severity::Error);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors[0].contains("measure voltage_dc") && errors[0].contains("not in the register dialect")
        );
        assert!(errors[1].contains("panel.level") && errors[1].contains("register address"));
        assert!(errors[2].contains("panel.level") && errors[2].contains("scale"));
    }

    #[test]
    fn headers_are_compared_in_their_short_form() {
        for (text, expected) in [
            (
                ":SOURce[<n>]:VOLTage[:LEVel][:IMMediate][:AMPLitude] {<v>|MIN|MAX}",
                "SOUR:VOLT",
            ),
            (":SOURce1:VOLTage 5", "SOUR:VOLT"),
            ("SOUR2:VOLT?", "SOUR:VOLT"),
            (":OUTPut[:STATe]? [CH1]", "OUTP"),
            (":OUTPut? CH1", "OUTP"),
            (":MEASure:POWEr[:DC]?", "MEAS:POWE"),
            ("*RST", "*RST"),
            ("measure:voltage?", "MEASURE:VOLTAGE"),
            ("", ""),
        ] {
            assert_eq!(normalize_header(text), expected, "{text}");
        }
    }

    #[test]
    fn coverage_reports_what_sessions_and_a_reference_list_show() {
        let registry = Registry::builtin().unwrap();
        let transcript = Transcript::parse(
            "# address: sim://dmm\n\
             @ {\"op\":\"measure\",\"quantity\":\"voltage_dc\",\"channel\":null}\n\
             @ {\"op\":\"invoke\",\"command\":\"sense.voltage_dc.range\",\"args\":{}}\n\
             @ {\"op\":\"invoke\",\"command\":\"no.such.command\",\"args\":{}}\n\
             @ {\"op\":\"raw\",\"command\":\"*OPC?\"}\n",
        )
        .unwrap();
        let mut usage = Usage::default();
        usage.add("sim.dmm", &transcript);
        usage.add("sim.dmm", &transcript);

        let table = coverage_table(&registry, &usage);
        let row = table.lines().find(|l| l.starts_with("sim.dmm ")).unwrap();
        let dmm = registry.get("sim.dmm").unwrap();
        assert!(row.contains("simulated") && row.contains(" 2 "), "{row}");
        assert!(row.contains(&format!("1/{}", dmm.commands.len())), "{row}");
        assert!(row.contains(&format!("1/{}", dmm.measures.len())), "{row}");
        let untouched = table.lines().find(|l| l.starts_with("rigol.dp800 ")).unwrap();
        assert!(
            untouched.contains(" 0 ") && untouched.contains("0/"),
            "{untouched}"
        );

        let dp800 = registry.get("rigol.dp800").unwrap();
        let reference = "# from the programming guide\n\
                         :SOURce[<n>]:VOLTage[:LEVel][:IMMediate][:AMPLitude] {<v>|MIN|MAX}\n\
                         :OUTPut[:STATe] [CH1|CH2|CH3,]{ON|OFF}\n\
                         :OUTPut:TRACk\n\
                         :TIMEr:CYCLEs\n\n";
        let detail = coverage_detail(&dp800, &usage, Some(reference));
        assert!(
            detail.contains("reference list: 4 commands, 2 mapped by the driver, 2 not mapped"),
            "{detail}"
        );
        assert!(
            detail.contains("not mapped: OUTP:TRAC\n") && detail.contains("not mapped: TIME:CYCLE\n"),
            "{detail}"
        );
        assert!(detail.contains("not exercised: source.voltage\n"), "{detail}");
        assert!(
            detail.contains("commands: 9 declared (8 actuate, 1 configure), 0 exercised"),
            "{detail}"
        );
    }

    #[test]
    fn lint_reads_files_and_reports_broken_ones() {
        let dir = std::env::temp_dir().join(format!("hwmcp-lint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        let good = include_str!("../../../drivers/sim/dmm.toml");
        std::fs::write(dir.join("vendor/a.toml"), good).unwrap();
        std::fs::write(dir.join("vendor/b.toml"), good).unwrap();
        std::fs::write(dir.join("broken.toml"), "[driver]\nid = 3\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a descriptor").unwrap();

        let report = lint_paths(std::slice::from_ref(&dir)).unwrap();
        assert_eq!(report.0.len(), 3, "{}", report.text());
        assert_eq!(report.counts(), (2, 0), "{}", report.text());
        let text = report.text();
        // The separator before the file name is the platform's own.
        let a = dir.join("vendor").join("a.toml");
        assert!(
            text.contains("ok       ") && text.contains(&a.display().to_string()),
            "{text}"
        );
        assert!(
            text.contains("b.toml: driver id \"sim.dmm\" is also used by"),
            "{text}"
        );
        assert!(text.contains("broken.toml: "), "{text}");
        // A file that cannot be read is a finding, not a crash.
        assert_eq!(
            lint_paths(&[dir.join("vendor/missing.toml")]).unwrap().counts(),
            (1, 0)
        );
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        assert!(
            lint_paths(&[dir.join("empty")]).is_err(),
            "nothing to check is an error"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
