//! The bench: instruments the user has named, remembered between runs.
//!
//! A saved device has a name, an address and a description in the user's
//! words. Tools accept the name (or, when it is unambiguous, the kind of
//! instrument) instead of an address, and the server connects on first use.

use std::path::{Path, PathBuf};

use hwmcp_core::DeviceClass;
use hwmcp_session::DeviceInfo;
use hwmcp_transport::Address;
use serde::{Deserialize, Serialize};

/// One remembered instrument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The label the user calls it by.
    pub name: String,
    pub address: String,
    /// What it is and what it is wired to, in the user's words.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// What it identified as at its last connection. Filled in by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Its classes at its last connection. Filled in by the server.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<DeviceClass>,
}

impl Entry {
    /// Record what a connected device turned out to be.
    pub fn learn(&mut self, info: &DeviceInfo) {
        let maker = info.identity.manufacturer.trim();
        let model = info.identity.model.trim();
        let identity = format!("{maker} {model}");
        self.kind = Some(format!("{} ({})", info.driver_name, identity.trim()));
        self.classes.clone_from(&info.classes);
    }

    /// "vna (LiteVNA on the RF bench)" for messages.
    fn label(&self) -> String {
        match (self.description.is_empty(), &self.kind) {
            (false, _) => format!("{} ({})", self.name, self.description),
            (true, Some(kind)) => format!("{} ({kind})", self.name),
            (true, None) => self.name.clone(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    device: Vec<Entry>,
}

const HEADER: &str = "# Instruments hardware-mcp knows by name. Edit freely while the server is stopped,\n# or use `hardware-mcp bench add / remove`. `kind` and `classes` are filled in by the\n# server when a device connects.\n\n";

pub struct Bench {
    path: PathBuf,
    entries: Vec<Entry>,
}

/// Names follow the rule for device aliases, because a saved device connects under its name.
pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then_some(()).ok_or_else(|| {
        format!("device name {name:?} must be 1-64 characters of letters, digits, '-', '_' or '.'")
    })
}

impl Bench {
    /// Where the bench is kept when nothing else is asked for: the user's configuration directory.
    pub fn default_path() -> PathBuf {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let dir = if cfg!(windows) {
            var("APPDATA")
        } else if cfg!(target_os = "macos") {
            var("HOME").map(|home| home.join("Library").join("Application Support"))
        } else {
            var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config")))
        };
        dir.unwrap_or_else(std::env::temp_dir)
            .join("hardware-mcp")
            .join("bench.toml")
    }

    /// Read the bench file. A file that does not exist yet is an empty bench.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let file: File = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut bench = Self {
            path: path.to_path_buf(),
            entries: Vec::new(),
        };
        for entry in file.device {
            let problem = |e: String| format!("{}: {e}", path.display());
            validate_name(&entry.name).map_err(problem)?;
            Address::parse(&entry.address).map_err(|e| problem(format!("device {:?}: {e}", entry.name)))?;
            if bench.get(&entry.name).is_some() {
                return Err(problem(format!("device {:?} is defined twice", entry.name)));
            }
            bench.entries.push(entry);
        }
        Ok(bench)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Names are matched without regard to case: people say "VNA" and "vna".
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name.eq_ignore_ascii_case(name))
    }

    pub fn by_address(&self, address: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.address == address)
    }

    /// Add a device, or replace the one with the same name. A device has one name: saving an
    /// address again under a new name renames it.
    pub fn put(&mut self, entry: Entry) -> Result<(), String> {
        validate_name(&entry.name)?;
        Address::parse(&entry.address).map_err(|e| e.to_string())?;
        let before = self.entries.clone();
        self.entries
            .retain(|e| !e.name.eq_ignore_ascii_case(&entry.name) && e.address != entry.address);
        self.entries.push(entry);
        self.entries.sort_by(|a, b| a.name.cmp(&b.name));
        self.save().inspect_err(|_| self.entries = before)
    }

    pub fn remove(&mut self, name: &str) -> Result<Entry, String> {
        let at = self
            .entries
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("no saved device named {name:?}"))?;
        let entry = self.entries.remove(at);
        match self.save() {
            Ok(()) => Ok(entry),
            Err(e) => {
                self.entries.insert(at, entry);
                Err(e)
            }
        }
    }

    /// Written to a neighbouring file first, so a crash never leaves half a bench.
    fn save(&self) -> Result<(), String> {
        let problem = |e: std::io::Error| format!("cannot write {}: {e}", self.path.display());
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(problem)?;
        }
        let file = File {
            device: self.entries.clone(),
        };
        let body = toml::to_string(&file).map_err(|e| format!("cannot write the bench: {e}"))?;
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".new");
        std::fs::write(&temporary, format!("{HEADER}{body}")).map_err(problem)?;
        std::fs::rename(&temporary, &self.path).map_err(problem)
    }
}

/// What a device reference in a tool call turned out to mean.
#[derive(Debug, PartialEq)]
pub enum Target {
    /// A connected device, by its alias.
    Connected(String),
    /// A saved device that is not connected yet.
    Saved(Entry),
}

/// The words people use for each kind of instrument.
const KINDS: &[(DeviceClass, &[&str])] = &[
    (
        DeviceClass::Multimeter,
        &["multimeter", "dmm", "meter", "voltmeter", "digital multimeter"],
    ),
    (DeviceClass::Oscilloscope, &["oscilloscope", "scope", "oscope"]),
    (
        DeviceClass::PowerSupply,
        &["power supply", "psu", "supply", "bench supply"],
    ),
    (
        DeviceClass::Vna,
        &[
            "vna",
            "network analyzer",
            "network analyser",
            "vector network analyzer",
            "vector network analyser",
        ],
    ),
    (
        DeviceClass::SignalGenerator,
        &[
            "signal generator",
            "generator",
            "function generator",
            "siggen",
            "awg",
        ],
    ),
    (
        DeviceClass::SpectrumAnalyzer,
        &["spectrum analyzer", "spectrum analyser"],
    ),
    (DeviceClass::ElectronicLoad, &["electronic load", "load"]),
];

fn kind_of(wanted: &str) -> Option<DeviceClass> {
    let words = wanted.to_ascii_lowercase().replace(['-', '_'], " ");
    let words = words.trim();
    let words = words
        .strip_prefix("the ")
        .or_else(|| words.strip_prefix("my "))
        .unwrap_or(words);
    KINDS
        .iter()
        .find(|(_, names)| names.contains(&words))
        .map(|(class, _)| *class)
}

fn is_connected(entry: &Entry, connected: &[DeviceInfo]) -> Option<String> {
    connected
        .iter()
        .find(|d| d.address == entry.address || d.alias.eq_ignore_ascii_case(&entry.name))
        .map(|d| d.alias.clone())
}

/// Saved devices that are not connected right now.
pub fn idle<'a>(saved: &'a [Entry], connected: &[DeviceInfo]) -> Vec<&'a Entry> {
    saved
        .iter()
        .filter(|e| is_connected(e, connected).is_none())
        .collect()
}

/// Work out which device a tool call means: an alias, a saved name, or a kind of
/// instrument when exactly one device of that kind is known.
pub fn resolve(wanted: &str, connected: &[DeviceInfo], saved: &[Entry]) -> Result<Target, String> {
    let wanted = wanted.trim();
    if let Some(device) = connected.iter().find(|d| d.alias == wanted) {
        return Ok(Target::Connected(device.alias.clone()));
    }
    if let Some(device) = connected.iter().find(|d| d.alias.eq_ignore_ascii_case(wanted)) {
        return Ok(Target::Connected(device.alias.clone()));
    }
    if let Some(entry) = saved.iter().find(|e| e.name.eq_ignore_ascii_case(wanted)) {
        return Ok(match is_connected(entry, connected) {
            Some(alias) => Target::Connected(alias),
            None => Target::Saved(entry.clone()),
        });
    }
    let waiting = idle(saved, connected);
    let describe = |device: &DeviceInfo| match saved
        .iter()
        .find(|e| is_connected(e, connected).as_ref() == Some(&device.alias))
    {
        Some(entry) if !entry.description.is_empty() => format!("{} ({})", device.alias, entry.description),
        _ => format!("{} ({})", device.alias, device.driver_name),
    };
    if let Some(class) = kind_of(wanted) {
        let live: Vec<&DeviceInfo> = connected.iter().filter(|d| d.classes.contains(&class)).collect();
        let stored: Vec<&&Entry> = waiting.iter().filter(|e| e.classes.contains(&class)).collect();
        match (live.as_slice(), stored.as_slice()) {
            ([one], []) => return Ok(Target::Connected(one.alias.clone())),
            ([], [one]) => return Ok(Target::Saved((**one).clone())),
            ([], []) => {}
            _ => {
                let mut names: Vec<String> = live.iter().map(|d| describe(d)).collect();
                names.extend(stored.iter().map(|e| e.label()));
                return Err(format!(
                    "{wanted:?} could be any of: {}. Ask the user which one, then use its name",
                    names.join("; ")
                ));
            }
        }
    }
    let mut known: Vec<String> = connected.iter().map(describe).collect();
    known.extend(waiting.iter().map(|e| e.label()));
    Err(if known.is_empty() {
        format!("no device named {wanted:?}, and none is connected or saved; use discover to look for instruments or connect to add one by address")
    } else {
        format!(
            "no device named {wanted:?}. Known devices: {}. Use connect to add another by address",
            known.join("; ")
        )
    })
}

/// Prefer an address that survives replugging. On Linux a USB serial port is `/dev/ttyACM0`
/// today and `/dev/ttyACM1` tomorrow, while its link under `/dev/serial/by-id` stays.
pub fn stable_address(address: &str) -> String {
    stable_address_in(address, Path::new("/dev/serial/by-id"))
}

fn stable_address_in(address: &str, by_id: &Path) -> String {
    let Some((scheme, rest)) = address.split_once("://") else {
        return address.to_string();
    };
    let (path, options) = match rest.split_once('?') {
        Some((path, options)) => (path, Some(options)),
        None => (rest, None),
    };
    if !path.starts_with("/dev/tty") {
        return address.to_string();
    }
    let Ok(target) = std::fs::canonicalize(path) else {
        return address.to_string();
    };
    let Ok(links) = std::fs::read_dir(by_id) else {
        return address.to_string();
    };
    let mut links: Vec<PathBuf> = links.flatten().map(|l| l.path()).collect();
    links.sort();
    let stable = links
        .into_iter()
        .filter(|link| link.to_str().is_some_and(|l| !l.contains(['?', '&'])))
        .find(|link| std::fs::canonicalize(link).is_ok_and(|t| t == target));
    match (stable, options) {
        (Some(link), Some(options)) => format!("{scheme}://{}?{options}", link.display()),
        (Some(link), None) => format!("{scheme}://{}", link.display()),
        (None, _) => address.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmcp_core::Identity;
    use hwmcp_session::PolicySummary;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hwmcp-bench-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(name: &str, address: &str, description: &str, classes: &[DeviceClass]) -> Entry {
        Entry {
            name: name.into(),
            address: address.into(),
            description: description.into(),
            kind: None,
            classes: classes.to_vec(),
        }
    }

    fn live(alias: &str, address: &str, classes: &[DeviceClass]) -> DeviceInfo {
        let registry = hwmcp_driver::Registry::builtin().unwrap();
        let driver = registry.get("sim.dmm").unwrap();
        DeviceInfo {
            alias: alias.into(),
            address: address.into(),
            identity: Identity {
                manufacturer: "ACME".into(),
                model: "X1".into(),
                serial: String::new(),
                firmware: String::new(),
            },
            driver: "x.y".into(),
            driver_name: "ACME X1 thing".into(),
            driver_status: driver.status,
            classes: classes.to_vec(),
            channels: None,
            quantities: Vec::new(),
            commands: 0,
            can_capture_waveform: false,
            can_screenshot: false,
            can_sweep: false,
            can_scan_spectrum: false,
            policy: PolicySummary {
                raw: Default::default(),
                actuate: Default::default(),
                limits: 0,
                limits_not_applied: Vec::new(),
            },
        }
    }

    #[test]
    fn a_bench_survives_being_saved_and_loaded() {
        let path = scratch("roundtrip").join("deep").join("bench.toml");
        let mut bench = Bench::load(&path).unwrap();
        assert!(bench.entries().is_empty());
        bench
            .put(entry(
                "vna",
                "nanovna2:///dev/ttyACM0",
                "LiteVNA, port 1 on the antenna",
                &[DeviceClass::Vna],
            ))
            .unwrap();
        bench.put(entry("dmm", "tcp://10.0.0.5", "", &[])).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# Instruments hardware-mcp knows by name"),
            "{text}"
        );
        assert!(text.contains("classes = [\"vna\"]"), "{text}");

        let again = Bench::load(&path).unwrap();
        assert_eq!(again.entries(), bench.entries());
        assert_eq!(again.entries()[0].name, "dmm", "sorted by name");
        assert_eq!(
            again.get("VNA").unwrap().description,
            "LiteVNA, port 1 on the antenna"
        );
        assert_eq!(again.by_address("tcp://10.0.0.5").unwrap().name, "dmm");
    }

    #[test]
    fn saving_replaces_by_name_and_by_address() {
        let path = scratch("replace").join("bench.toml");
        let mut bench = Bench::load(&path).unwrap();
        bench.put(entry("a", "sim://dmm", "first", &[])).unwrap();
        bench.put(entry("A", "sim://scope", "same name", &[])).unwrap();
        assert_eq!(bench.entries().len(), 1);
        assert_eq!(bench.entries()[0].address, "sim://scope");
        bench.put(entry("b", "sim://scope", "same address", &[])).unwrap();
        assert_eq!(bench.entries().len(), 1);
        assert_eq!(bench.entries()[0].name, "b");

        assert!(bench.remove("missing").unwrap_err().contains("no saved device"));
        assert_eq!(bench.remove("B").unwrap().name, "b");
        assert!(Bench::load(&path).unwrap().entries().is_empty());
    }

    #[test]
    fn bad_names_addresses_and_files_are_refused() {
        let path = scratch("bad").join("bench.toml");
        let mut bench = Bench::load(&path).unwrap();
        assert!(bench
            .put(entry("my vna", "sim://vna", "", &[]))
            .unwrap_err()
            .contains("must be"));
        assert!(bench.put(entry("vna", "nowhere", "", &[])).is_err());
        assert!(bench.entries().is_empty());
        assert!(!path.exists(), "nothing is written for a refused entry");

        for (text, problem) in [
            ("[[device]]\nname = \"a\"\naddress = \"sim://dmm\"\n[[device]]\nname = \"A\"\naddress = \"sim://scope\"\n", "defined twice"),
            ("[[device]]\nname = \"a b\"\naddress = \"sim://dmm\"\n", "must be"),
            ("[[device]]\nname = \"a\"\naddress = \"bogus\"\n", "device \"a\""),
            ("[[device]]\nname = \"a\"\naddress = \"sim://dmm\"\ncolour = 1\n", "colour"),
            ("device = 3\n", "bench.toml"),
        ] {
            std::fs::write(&path, text).unwrap();
            let said = Bench::load(&path).err().unwrap();
            assert!(said.contains(problem), "{said}");
        }
    }

    #[test]
    fn a_failed_save_changes_nothing() {
        let dir = scratch("readonly");
        // The bench file's parent is a file, so nothing can be written there.
        std::fs::write(dir.join("blocker"), "").unwrap();
        let mut bench = Bench::load(&dir.join("blocker").join("bench.toml")).unwrap_or(Bench {
            path: dir.join("blocker").join("bench.toml"),
            entries: Vec::new(),
        });
        assert!(bench
            .put(entry("a", "sim://dmm", "", &[]))
            .unwrap_err()
            .contains("cannot write"));
        assert!(bench.entries().is_empty());
    }

    #[test]
    fn a_device_is_found_by_alias_name_or_kind() {
        let saved = [
            entry(
                "vna",
                "nanovna2:///dev/ttyACM0",
                "LiteVNA on the RF bench",
                &[DeviceClass::Vna],
            ),
            entry("fluke", "tcp://10.0.0.5", "", &[DeviceClass::Multimeter]),
            entry("new", "tcp://10.0.0.9", "never connected", &[]),
        ];
        let connected = [
            live("scope-1", "sim://scope", &[DeviceClass::Oscilloscope]),
            live("fluke", "tcp://10.0.0.5", &[DeviceClass::Multimeter]),
        ];
        let found = |wanted: &str| resolve(wanted, &connected, &saved);
        assert_eq!(found("scope-1"), Ok(Target::Connected("scope-1".into())));
        assert_eq!(found(" Scope-1 "), Ok(Target::Connected("scope-1".into())));
        assert_eq!(found("FLUKE"), Ok(Target::Connected("fluke".into())));
        assert_eq!(found("vna"), Ok(Target::Saved(saved[0].clone())));
        assert_eq!(found("new"), Ok(Target::Saved(saved[2].clone())));
        // By kind, in the words people use.
        assert_eq!(found("the oscilloscope"), Ok(Target::Connected("scope-1".into())));
        assert_eq!(found("scope"), Ok(Target::Connected("scope-1".into())));
        assert_eq!(found("multimeter"), Ok(Target::Connected("fluke".into())));
        assert_eq!(found("Network-Analyzer"), Ok(Target::Saved(saved[0].clone())));
        assert_eq!(found("my network_analyser"), Ok(Target::Saved(saved[0].clone())));

        let unknown = found("psu").unwrap_err();
        assert!(unknown.contains("no device named \"psu\""), "{unknown}");
        assert!(unknown.contains("scope-1 (ACME X1 thing)"), "{unknown}");
        assert!(unknown.contains("vna (LiteVNA on the RF bench)"), "{unknown}");
        assert!(unknown.contains("new (never connected)"), "{unknown}");
        // A connected saved device is listed once, not twice.
        assert_eq!(unknown.matches("fluke").count(), 1, "{unknown}");

        let nothing = resolve("dmm", &[], &[]).unwrap_err();
        assert!(nothing.contains("none is connected or saved"), "{nothing}");
    }

    #[test]
    fn a_kind_with_several_candidates_is_not_guessed() {
        let saved = [
            entry(
                "lite",
                "nanovna2:///dev/ttyACM0",
                "LiteVNA 64",
                &[DeviceClass::Vna],
            ),
            entry(
                "bench-dmm",
                "sim://dmm",
                "on the 5 V rail",
                &[DeviceClass::Multimeter],
            ),
        ];
        let connected = [
            live("nano", "shell:///dev/ttyACM1", &[DeviceClass::Vna]),
            live("bench-dmm", "sim://dmm", &[DeviceClass::Multimeter]),
            live("other-dmm", "tcp://10.0.0.7", &[DeviceClass::Multimeter]),
        ];
        let said = resolve("vna", &connected, &saved).unwrap_err();
        assert!(said.contains("could be any of"), "{said}");
        assert!(
            said.contains("nano (ACME X1 thing)") && said.contains("lite (LiteVNA 64)"),
            "{said}"
        );
        let said = resolve("dmm", &connected, &saved).unwrap_err();
        assert!(
            said.contains("bench-dmm (on the 5 V rail)") && said.contains("other-dmm"),
            "{said}"
        );
        // Names still work.
        assert_eq!(
            resolve("lite", &connected, &saved),
            Ok(Target::Saved(saved[0].clone()))
        );
        assert_eq!(idle(&saved, &connected), vec![&saved[0]]);
    }

    #[test]
    fn learning_records_what_the_device_is() {
        let mut e = entry("x", "sim://dmm", "", &[]);
        e.learn(&live("x", "sim://dmm", &[DeviceClass::Multimeter]));
        assert_eq!(e.kind.as_deref(), Some("ACME X1 thing (ACME X1)"));
        assert_eq!(e.classes, [DeviceClass::Multimeter]);
        assert_eq!(e.label(), "x (ACME X1 thing (ACME X1))");
    }

    #[cfg(unix)]
    #[test]
    fn serial_addresses_are_saved_by_their_stable_link() {
        let dir = scratch("by-id");
        let by_id = dir.join("by-id");
        std::fs::create_dir_all(&by_id).unwrap();
        // /dev/tty exists everywhere and stands in for a USB serial port.
        std::os::unix::fs::symlink("/dev/tty", by_id.join("usb-Maker_VNA_400-if00")).unwrap();
        std::os::unix::fs::symlink("/dev/null", by_id.join("usb-Other-if00")).unwrap();
        let link = by_id.join("usb-Maker_VNA_400-if00");
        assert_eq!(
            stable_address_in("nanovna2:///dev/tty?baud=115200", &by_id),
            format!("nanovna2://{}?baud=115200", link.display())
        );
        assert_eq!(
            stable_address_in("shell:///dev/tty", &by_id),
            format!("shell://{}", link.display())
        );
        // Everything else is kept as it is.
        for same in [
            "tcp://10.0.0.5:5025",
            "serial://COM3",
            "sim://dmm",
            "serial:///dev/ttyNOPE9",
            "plain",
        ] {
            assert_eq!(stable_address_in(same, &by_id), same);
        }
        assert_eq!(
            stable_address_in("shell:///dev/tty", &dir.join("missing")),
            "shell:///dev/tty"
        );
    }
}
