//! Descriptors for instruments that do not speak SCPI: identification without
//! `*IDN?`, shell settings, and the sweep capability.

use hwmcp_core::Identity;
use hwmcp_driver::{Driver, Protocol, Registry};

const MODBUS: &str = r#"
[driver]
id = "acme.psu"
name = "ACME supply"
class = ["power_supply"]
protocol = "modbus"
status = "untested"
idn_examples = ["ACME,P1,77,1.2"]
[identify]
manufacturer = "ACME"
model = "REG? 0 map=P1:10,P1:11"
serial = "REG? 1 u32"
firmware = "REG? 3 x10"
[[match]]
idn = { manufacturer = "ACME", model = "P1" }
[[command]]
id = "output.enabled"
doc = "Output."
safety = "actuate"
args = [{ name = "state", type = "bool" }]
set = "REG 18 {state}"
get = "REG? 18"
"#;

const SHELL: &str = r#"
[driver]
id = "acme.vna"
name = "ACME analyzer"
class = ["vna"]
protocol = "shell"
status = "untested"
idn_examples = ["ACME,V1,,3"]
[shell]
prompt = "> "
[identify]
manufacturer = "ACME"
model = "V1"
firmware = "version?"
[[match]]
idn = { manufacturer = "ACME", model = "V1" }
[capability.sweep]
query = "scan? {start} {stop} {points}"
decoder = "frequency_pairs"
parameters = ["S11"]
min_frequency = 1e3
max_frequency = 1e9
max_points = 201
default_points = 101
"#;

fn rejected(source: &str) -> String {
    Driver::from_toml(source, "test").unwrap_err().to_string()
}

#[test]
fn a_modbus_driver_describes_how_to_identify_its_instrument() {
    let driver = Driver::from_toml(MODBUS, "test").unwrap();
    assert_eq!(driver.protocol, Protocol::Modbus);
    let identity = Identity::parse_idn("ACME,P1,77,1.2").unwrap();
    // The fixed manufacturer is not asked for; the rest is, with the instrument's answers.
    assert_eq!(
        driver.identify_script(&identity),
        [
            ("REG? 0 map=P1:10,P1:11".to_string(), "P1".to_string()),
            ("REG? 1 u32".to_string(), "77".to_string()),
            ("REG? 3 x10".to_string(), "1.2".to_string()),
        ]
    );
    let messages: Vec<String> = driver.sample_messages().into_iter().map(|(_, m)| m).collect();
    assert!(messages.contains(&"REG 18 ON".to_string()), "{messages:?}");
    assert!(messages.contains(&"REG? 18".to_string()));
    assert_eq!(driver.describe()["protocol"], "modbus");
}

#[test]
fn identification_rules_are_enforced() {
    assert!(rejected(&MODBUS.replace("[identify]", "[[ignore]]\n")).contains("unknown field"));
    let without = MODBUS
        .lines()
        .filter(|l| {
            ![
                "[identify]",
                "manufacturer = ",
                "model = \"REG",
                "serial",
                "firmware",
            ]
            .iter()
            .any(|p| l.starts_with(p))
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rejected(&without).contains("needs an [identify] section"),
        "{}",
        rejected(&without)
    );
    assert!(
        rejected(&MODBUS.replace("manufacturer = \"ACME\"", "manufacturer = \"REG? 5\""))
            .contains("fixed text")
    );
    assert!(
        rejected(&MODBUS.replace("model = \"REG? 0 map=P1:10,P1:11\"", "model = \"\""))
            .contains("identify.model")
    );
    assert!(
        rejected(&MODBUS.replace("serial = \"REG? 1 u32\"", "serial = \"REG? {n}\""))
            .contains("placeholders")
    );
    // The examples must agree with the fixed manufacturer.
    let other = MODBUS.replace(
        "idn_examples = [\"ACME,P1,77,1.2\"]",
        "idn_examples = [\"Acme,P1,77,1.2\"]",
    );
    assert!(
        rejected(&other).contains("identify.manufacturer"),
        "{}",
        rejected(&other)
    );
    // SCPI instruments identify themselves.
    let scpi = MODBUS.replace("protocol = \"modbus\"", "protocol = \"scpi\"");
    assert!(rejected(&scpi).contains("SCPI uses *IDN?"));
    let fallback = MODBUS.replace("status = \"untested\"", "status = \"untested\"\nfallback = true");
    assert!(rejected(&fallback).contains("fallback"));
}

#[test]
fn block_data_capabilities_need_a_protocol_with_blocks() {
    let screenshot = "\n[capability.screenshot]\nquery = \"REG? 99\"\n";
    for text in [MODBUS, SHELL] {
        assert!(rejected(&format!("{text}{screenshot}")).contains("only SCPI and adapters"));
    }
    // An adapter hands over a picture whole, but no waveform decoder reads its data.
    let adapter = MODBUS.replace("protocol = \"modbus\"", "protocol = \"dps150\"");
    let driver = Driver::from_toml(&format!("{adapter}{screenshot}"), "test").unwrap();
    assert_eq!(driver.screenshot.unwrap().query, "REG? 99");
    let waveform =
        "\n[topology]\nchannel = { count = 1, scpi = \"CH{n}\" }\n[capability.waveform]\npreamble = \"P?\"\ndata = \"D?\"\ndecoder = \"rigol\"\nunit = \"V\"\n";
    let why = rejected(&format!("{adapter}{waveform}"));
    assert!(why.contains("only SCPI"), "{why}");
}

#[test]
fn a_shell_driver_needs_its_shell_settings() {
    let driver = Driver::from_toml(SHELL, "test").unwrap();
    let shell = driver.shell.as_ref().unwrap();
    assert_eq!((shell.prompt.as_str(), shell.terminator.as_str()), ("> ", "\r"));
    assert!(!shell.echo && shell.error_suffix.is_empty());
    // Either spelling of the terminator ends up as the control character.
    for spelled in ["terminator = \"\\n\"", "terminator = '\\n'"] {
        let source = SHELL.replace("prompt = \"> \"", &format!("prompt = \"> \"\n{spelled}"));
        assert_eq!(
            Driver::from_toml(&source, "test")
                .unwrap()
                .shell
                .unwrap()
                .terminator,
            "\n"
        );
    }

    assert!(rejected(&SHELL.replace("[shell]\nprompt = \"> \"\n", "")).contains("needs a [shell] section"));
    assert!(rejected(&SHELL.replace("prompt = \"> \"", "prompt = \"\"")).contains("prompt"));
    let on_modbus = MODBUS.replace("[identify]", "[shell]\nprompt = \"> \"\n[identify]");
    assert!(rejected(&on_modbus).contains("only for protocol = \"shell\""));
}

#[test]
fn sweep_queries_are_range_checked_and_filled_in() {
    let driver = Driver::from_toml(SHELL, "test").unwrap();
    let sweep = driver.sweep.as_ref().unwrap();
    assert_eq!(
        sweep.query(1e6, 2.5e6, Some(51)).unwrap(),
        "scan? 1000000 2500000 51"
    );
    assert_eq!(sweep.query(1e3, 1e9, None).unwrap(), "scan? 1000 1000000000 101");
    // Fractions of a hertz are rounded, not sent as decimals.
    assert_eq!(sweep.query(1000.4, 2000.6, Some(2)).unwrap(), "scan? 1000 2001 2");
    for (start, stop, points) in [
        (999.0, 1e6, None),
        (1e6, 1.1e9, None),
        (2e6, 2e6, None),
        (3e6, 2e6, None),
        (1e6, 2e6, Some(1)),
        (1e6, 2e6, Some(202)),
        (f64::INFINITY, 2e6, None),
    ] {
        assert!(
            sweep.query(start, stop, points).is_err(),
            "{start} {stop} {points:?}"
        );
    }
    assert_eq!(driver.describe()["capabilities"]["sweep"]["max_points"], 201);
}

#[test]
fn sweep_output_is_decoded_strictly() {
    let driver = Driver::from_toml(SHELL, "test").unwrap();
    let sweep = driver.sweep.as_ref().unwrap();
    // Trailing spaces and blank lines, as analyzers print them.
    let decoded = sweep.decode("1000 0.5 -0.5 \r\n\r\n2000 1e-3 0 \r\n").unwrap();
    assert_eq!(decoded.frequencies, [1000.0, 2000.0]);
    assert_eq!(decoded.parameters[0].name, "S11");
    assert_eq!(decoded.parameters[0].points, [[0.5, -0.5], [0.001, 0.0]]);
    for bad in [
        "",
        "1000 0.5",
        "1000 0.5 0.5 0.5 0.5",
        "1000 half 0.5",
        "usage: scan {start}",
        "1000 nan 0",
    ] {
        assert!(sweep.decode(bad).is_err(), "{bad:?} should be rejected");
    }
}

#[test]
fn sweep_declarations_are_validated() {
    for (from, to, expected) in [
        (
            "scan? {start} {stop} {points}",
            "scan? {start} {stop}",
            "{start}, {stop} and {points}",
        ),
        (
            "scan? {start} {stop} {points}",
            "scan {start} {stop} {points}",
            "must be a query",
        ),
        ("parameters = [\"S11\"]", "parameters = []", "parameters"),
        ("parameters = [\"S11\"]", "parameters = [\"gain\"]", "parameters"),
        ("min_frequency = 1e3", "min_frequency = 2e9", "inconsistent"),
        ("default_points = 101", "default_points = 500", "inconsistent"),
        ("max_points = 201", "max_points = 1", "inconsistent"),
    ] {
        let source = SHELL.replace(from, to);
        assert_ne!(source, SHELL);
        let message = rejected(&source);
        assert!(message.contains(expected), "{to}: {message}");
    }
}

#[test]
fn instruments_are_only_matched_against_drivers_for_their_protocol() {
    let mut registry = Registry::builtin().unwrap();
    registry.add(Driver::from_toml(MODBUS, "test").unwrap()).unwrap();
    // An instrument answering *IDN? with the same names gets the SCPI fallback, not the Modbus driver.
    let identity = Identity::parse_idn("ACME,P1,77,1.2").unwrap();
    assert_eq!(registry.find(&identity).unwrap().id, "generic.scpi");
    assert_eq!(registry.get("acme.psu").unwrap().protocol, Protocol::Modbus);
    assert!(registry.get("acme.none").is_none());
    let modbus: Vec<String> = registry
        .speaking(Protocol::Modbus)
        .iter()
        .map(|d| d.id.clone())
        .collect();
    assert_eq!(modbus[0], "acme.psu", "drivers added later are tried first");
    assert!(modbus.contains(&"sim.psu".to_string()) && modbus.contains(&"riden.rd6006".to_string()));
    assert!(registry
        .speaking(Protocol::Shell)
        .iter()
        .all(|d| d.shell.is_some()));
}

#[test]
fn riden_model_numbers_map_to_model_names() {
    let registry = Registry::builtin().unwrap();
    let small = registry.get("riden.rd6006").unwrap();
    let large = registry.get("riden.rd6012_18_24").unwrap();
    let model = |driver: &Driver| driver.identify.as_ref().unwrap().model.clone();
    for id in 60060..=60064 {
        assert!(model(&small).contains(&format!("RD6006:{id}")), "{id}");
    }
    assert!(!model(&small).contains("60065"), "the RD6006P scales differently");
    for (name, id) in [("RD6012", 60120), ("RD6018", 60181), ("RD6024", 60241)] {
        assert!(model(&large).contains(&format!("{name}:{id}")), "{name}");
    }
    // The two drivers differ where the hardware does: current resolution.
    assert_eq!(small.measure("current_dc").unwrap().query, "REG? 11 x1000");
    assert_eq!(large.measure("current_dc").unwrap().query, "REG? 11 x100");
}
