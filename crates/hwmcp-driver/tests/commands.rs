//! The command model: validation at load time, planning and response parsing.

use hwmcp_core::{Error, SafetyClass};
use hwmcp_driver::{Driver, Operation, Registry};
use serde_json::{json, Map, Value};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn driver(id: &str) -> std::sync::Arc<Driver> {
    Registry::builtin()
        .unwrap()
        .drivers()
        .iter()
        .find(|d| d.id == id)
        .unwrap()
        .clone()
}

/// A descriptor with one command, for validation tests.
fn with_command(command: &str) -> hwmcp_core::Result<Driver> {
    let source = format!(
        r#"
        [driver]
        id = "test.dut"
        name = "DUT"
        class = ["power_supply"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,PSU1,1,1"]
        [[match]]
        idn = {{ manufacturer = "ACME", model = "PSU1" }}
        [topology]
        channel = {{ count = 2, scpi = "CH{{n}}" }}
        [[command]]
        {command}
        "#
    );
    Driver::from_toml(&source, "test")
}

#[test]
fn set_and_get_are_chosen_by_the_arguments_given() {
    let scope = driver("rigol.ds1000z");
    let set = scope
        .plan("channel.scale", &args(json!({ "channel": 2, "value": "200mV" })))
        .unwrap();
    assert_eq!(set.operation, Operation::Set);
    assert_eq!(set.message, ":CHANnel2:SCALe 0.2");
    assert_eq!(set.safety, SafetyClass::Configure);

    let get = scope
        .plan("channel.scale", &args(json!({ "channel": 2 })))
        .unwrap();
    assert_eq!(get.operation, Operation::Get);
    assert_eq!(get.message, ":CHANnel2:SCALe?");
    assert_eq!(get.safety, SafetyClass::Read, "reading back is always safe");

    let run = scope.plan("acquisition.single", &args(json!({}))).unwrap();
    assert_eq!(
        (run.operation, run.message.as_str()),
        (Operation::Action, ":SINGle")
    );
}

#[test]
fn wrong_argument_sets_explain_the_valid_ones() {
    let scope = driver("rigol.ds1000z");
    for bad in [
        json!({}),
        json!({ "value": 1 }),
        json!({ "channel": 1, "value": 1, "extra": 1 }),
        json!({ "chan": 1 }),
    ] {
        let error = scope
            .plan("channel.scale", &args(bad.clone()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("set with args {channel, value} or get with args {channel}"),
            "{bad}: {error}"
        );
    }
    assert!(matches!(
        scope.plan("channel.nope", &args(json!({}))),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn arguments_are_validated_before_anything_is_sent() {
    let scope = driver("rigol.ds1000z");
    let plan = |command, a| scope.plan(command, &args(a));
    assert!(
        plan("channel.scale", json!({ "channel": 5, "value": 1 })).is_err(),
        "channel out of range"
    );
    assert!(
        plan("channel.scale", json!({ "channel": 1, "value": "1A" })).is_err(),
        "wrong unit"
    );
    assert!(
        plan("channel.scale", json!({ "channel": 1, "value": 0 })).is_err(),
        "below minimum"
    );
    assert!(plan("channel.coupling", json!({ "channel": 1, "value": "sideways" })).is_err());
    assert!(
        plan("acquire.averages", json!({ "value": 4096 })).is_err(),
        "above maximum"
    );
    assert_eq!(
        plan("channel.coupling", json!({ "channel": 1, "value": "ac" }))
            .unwrap()
            .message,
        ":CHANnel1:COUPling AC"
    );
    assert_eq!(
        plan("trigger.edge.slope", json!({ "value": "negative" }))
            .unwrap()
            .message,
        ":TRIGger:EDGe:SLOPe NEG"
    );
    assert_eq!(
        plan("trigger.edge.source", json!({ "value": "channel3" }))
            .unwrap()
            .message,
        ":TRIGger:EDGe:SOURce CHAN3"
    );
    assert_eq!(
        plan("timebase.scale", json!({ "value": "500us" }))
            .unwrap()
            .message,
        ":TIMebase:MAIN:SCALe 0.0005"
    );
    assert_eq!(
        plan("channel.display", json!({ "channel": 4, "value": false }))
            .unwrap()
            .message,
        ":CHANnel4:DISPlay OFF"
    );
}

#[test]
fn responses_are_typed() {
    let scope = driver("rigol.ds1000z");
    let parse = |command, text| scope.parse_response(command, text).unwrap();
    assert_eq!(
        parse("channel.scale", "2.000000e-01"),
        json!({ "value": 0.2, "unit": "V" })
    );
    assert_eq!(parse("channel.display", "1"), json!(true));
    assert_eq!(parse("channel.coupling", "DC"), json!("dc"));
    assert_eq!(parse("trigger.edge.source", "CHAN2"), json!("channel2"));
    assert_eq!(parse("trigger.status", "TD"), json!("td"));
    assert_eq!(parse("acquire.averages", "16"), json!(16));
    assert_eq!(
        parse("acquire.sample_rate", "1.000000e+09"),
        json!({ "value": 1e9, "unit": "Sa/s" })
    );

    let dmm = driver("keysight.truevolt");
    assert_eq!(
        dmm.parse_response("sense.function", "\"VOLT\"").unwrap(),
        json!("VOLT")
    );
    assert_eq!(
        dmm.plan("display.text", &args(json!({ "value": "HELLO" })))
            .unwrap()
            .message,
        "DISPlay:TEXT \"HELLO\""
    );
}

#[test]
fn search_ranks_by_relevance() {
    let scope = driver("rigol.ds1000z");
    let ids = |query: &str| -> Vec<String> {
        scope
            .search(query, 5)
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids("trigger level")[0], "trigger.edge.level");
    assert_eq!(ids("holdoff"), ["trigger.holdoff"]);
    assert_eq!(ids("volts per division")[0], "channel.scale");
    assert!(ids("coupling").contains(&"channel.coupling".to_string()));
    assert!(ids("coupling").contains(&"trigger.coupling".to_string()));
    assert!(ids("espresso").is_empty());
    // An empty query lists everything, up to the limit.
    assert_eq!(scope.search("", 1000).len(), scope.commands.len());
    assert_eq!(scope.search("", 3).len(), 3);
}

#[test]
fn search_results_say_how_to_call_the_command() {
    let scope = driver("rigol.ds1000z");
    let hit = &scope.search("channel scale", 1)[0];
    assert_eq!(hit["id"], "channel.scale");
    assert_eq!(hit["safety"], "configure");
    assert_eq!(hit["set_args"], json!(["channel", "value"]));
    assert_eq!(hit["get_args"], json!(["channel"]));
    assert_eq!(
        hit["args"][0],
        json!({ "name": "channel", "type": "channel", "min": 1, "max": 4 })
    );
    assert_eq!(hit["args"][1]["unit"], "V");
    assert_eq!(hit["returns"]["type"], "quantity");
    let action = &scope.search("autoscale", 1)[0];
    assert_eq!(action["run_args"], json!([]));
    assert!(action.get("returns").is_none());
}

#[test]
fn describe_gives_an_overview() {
    let overview = driver("rigol.ds1000z").describe();
    assert_eq!(overview["channels"], 4);
    assert_eq!(overview["coverage"], "partial");
    assert_eq!(overview["capabilities"]["waveform_capture"], true);
    assert_eq!(overview["capabilities"]["screenshot"], true);
    let groups: Vec<&str> = overview["command_groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["group"].as_str().unwrap())
        .collect();
    for expected in ["channel", "timebase", "trigger", "acquire", "acquisition"] {
        assert!(groups.contains(&expected), "{expected} missing from {groups:?}");
    }
    let generic = driver("generic.scpi").describe();
    assert_eq!(generic["command_count"], 0);
    assert_eq!(generic["capabilities"]["waveform_capture"], false);
}

#[test]
fn measurements_with_and_without_channels() {
    let scope = driver("rigol.ds1000z");
    assert_eq!(
        scope.measure_query("voltage_pp", Some(2)).unwrap().1,
        ":MEASure:ITEM? VPP,CHANnel2"
    );
    let error = scope.measure_query("voltage_pp", None).unwrap_err().to_string();
    assert!(error.contains("channel from 1 to 4"), "{error}");
    assert!(scope.measure_query("voltage_pp", Some(9)).is_err());

    let dmm = driver("keysight.truevolt");
    assert_eq!(
        dmm.measure_query("voltage_dc", None).unwrap().1,
        "MEASure:VOLTage:DC?"
    );
    assert!(
        dmm.measure_query("voltage_dc", Some(1)).is_err(),
        "a multimeter has no channels"
    );
}

#[test]
fn waveform_decoding_applies_the_preamble() {
    let scope = driver("rigol.ds1000z");
    let (capture, setup) = scope.waveform_setup(3).unwrap();
    assert_eq!(setup[0], ":WAVeform:SOURce CHANnel3");
    // 1 V/div: 0.04 V per count; offset 0; reference 127.
    let preamble = "0,0,4,1,1.000000e-06,-2.000000e-06,0,4.000000e-02,0,127";
    let wave = capture.decode(preamble, &[127, 152, 102, 255]).unwrap();
    assert_eq!(wave.unit, "V");
    assert_eq!((wave.x_increment, wave.x_origin), (1e-6, -2e-6));
    let expected = [0.0, 1.0, -1.0, 5.12];
    for (got, want) in wave.samples.iter().zip(expected) {
        assert!((got - want).abs() < 1e-9, "{got} vs {want}");
    }
    assert!(capture.decode("1,2,3", &[0]).is_err());
    // A record that would take hundreds of megabytes as numbers and text is refused whole.
    let too_long = vec![127u8; hwmcp_driver::MAX_WAVEFORM_SAMPLES + 1];
    let error = capture.decode(preamble, &too_long).unwrap_err().to_string();
    assert!(error.contains("memory depth"), "{error}");
    let longest = &too_long[..hwmcp_driver::MAX_WAVEFORM_SAMPLES];
    assert_eq!(
        capture.decode(preamble, longest).unwrap().samples.len(),
        longest.len()
    );
    assert!(capture.decode("0,0,4,1,x,0,0,1,0,127", &[0]).is_err());
    assert!(driver("keysight.truevolt").waveform_setup(1).is_err());
}

/// A reply of several lines is read as a block or as lines, and only a reply can be one.
#[test]
fn blocks_and_lines_are_types_of_reply_only() {
    for (kind, block, lines) in [
        ("block", true, false),
        ("lines", false, true),
        ("string", false, false),
    ] {
        let table = with_command(&format!(
            r#"id = "bus.data"
            doc = "The table of decoded data."
            get = "BUS:DATA?"
            returns = {{ type = "{kind}" }}"#
        ))
        .unwrap();
        let plan = table.plan("bus.data", &Default::default()).unwrap();
        assert_eq!((plan.block, plan.lines), (block, lines), "{kind}");
    }
    for kind in ["block", "lines"] {
        let argument = format!(
            r#"id = "x.y"
            doc = "Something."
            args = [{{ name = "value", type = "{kind}" }}]
            action = "X {{value}}""#
        );
        let error = with_command(&argument).unwrap_err().to_string();
        assert!(error.contains("only types of reply"), "{error}");
    }
}

/// Some instruments take the quotes around a name as part of it.
#[test]
fn text_is_sent_without_quotes() {
    let store = with_command(
        r#"id = "save.image"
        doc = "Save the display as a file."
        safety = "configure"
        args = [{ name = "path", type = "text" }]
        action = "SAVE:IMAGE {path}""#,
    )
    .unwrap();
    let path = |p: &str| json!({ "path": p });
    let plan = store
        .plan("save.image", path("C:/a.png").as_object().unwrap())
        .unwrap();
    assert_eq!(plan.message, "SAVE:IMAGE C:/a.png");
    assert!(store
        .plan("save.image", path("C:/a.png;*RST").as_object().unwrap())
        .is_err());
}

/// Format 1 in the preamble means two bytes per sample, the low one first.
#[test]
fn waveform_decoding_reads_two_byte_samples() {
    let scope = driver("rigol.ds1000z");
    let (capture, _) = scope.waveform_setup(1).unwrap();
    let preamble = "1,0,3,1,2.000000E-8,-1.000000E-5,0.000000,1.0000E-03,0,32768";
    let wave = capture
        .decode(preamble, &[0x00, 0x80, 0x01, 0x80, 0xFF, 0x7F])
        .unwrap();
    let millivolts: Vec<f64> = wave.samples.iter().map(|v| (v * 1000.0).round()).collect();
    assert_eq!(millivolts, [0.0, 1.0, -1.0]);
    let error = capture.decode(preamble, &[0, 128, 0]).unwrap_err().to_string();
    assert!(error.contains("two-byte"), "{error}");
}

#[test]
fn descriptor_mistakes_are_caught_at_load_time() {
    let ok = r#"id = "output.voltage"
        doc = "Output voltage."
        safety = "actuate"
        args = [{ name = "channel", type = "channel" }, { name = "value", type = "quantity", unit = "V", min = 0, max = "30V" }]
        set = "SOUR:VOLT {value},(@{channel})"
        get = "SOUR:VOLT? (@{channel})""#;
    let psu = with_command(ok).unwrap();
    let plan = psu
        .plan("output.voltage", &args(json!({ "channel": 2, "value": 3.3 })))
        .unwrap();
    assert_eq!(plan.message, "SOUR:VOLT 3.3,(@CH2)");
    assert_eq!(plan.safety, SafetyClass::Actuate);
    assert!(psu
        .plan("output.voltage", &args(json!({ "channel": 1, "value": 31 })))
        .is_err());

    let broken = [
        (
            "no forms",
            r#"id = "a.b"
            doc = "x""#,
        ),
        (
            "missing doc",
            r#"id = "a.b"
            doc = ""
            action = "*RST""#,
        ),
        (
            "bad id",
            r#"id = "A B"
            doc = "x"
            action = "*RST""#,
        ),
        (
            "undeclared placeholder",
            r#"id = "a.b"
            doc = "x"
            set = "FOO {value}""#,
        ),
        (
            "unused argument",
            r#"id = "a.b"
            doc = "x"
            args = [{ name = "value", type = "int" }]
            action = "FOO""#,
        ),
        (
            "set that is a query",
            r#"id = "a.b"
            doc = "x"
            args = [{ name = "value", type = "int" }]
            set = "FOO? {value}""#,
        ),
        (
            "get that is not a query",
            r#"id = "a.b"
            doc = "x"
            get = "FOO""#,
        ),
        (
            "action with get",
            r#"id = "a.b"
            doc = "x"
            action = "FOO"
            get = "FOO?""#,
        ),
        (
            "set and get with the same arguments",
            r#"id = "a.b"
            doc = "x"
            set = "FOO"
            get = "FOO?""#,
        ),
        (
            "enum without values",
            r#"id = "a.b"
            doc = "x"
            args = [{ name = "value", type = "enum" }]
            set = "FOO {value}""#,
        ),
        (
            "unit on a non-quantity",
            r#"id = "a.b"
            doc = "x"
            args = [{ name = "value", type = "int", unit = "V" }]
            set = "FOO {value}""#,
        ),
        (
            "min above max",
            r#"id = "a.b"
            doc = "x"
            args = [{ name = "value", type = "quantity", unit = "V", min = 5, max = 1 }]
            set = "FOO {value}""#,
        ),
        (
            "unclosed placeholder",
            r#"id = "a.b"
            doc = "x"
            action = "FOO {value""#,
        ),
        (
            "unknown safety class",
            r#"id = "a.b"
            doc = "x"
            safety = "harmless"
            action = "FOO""#,
        ),
        (
            "unknown key",
            r#"id = "a.b"
            doc = "x"
            action = "FOO"
            colour = "red""#,
        ),
    ];
    for (what, command) in broken {
        assert!(with_command(command).is_err(), "{what} should be rejected");
    }
}

#[test]
fn every_command_in_the_library_is_well_formed() {
    for driver in Registry::builtin().unwrap().drivers() {
        let mut ids = std::collections::BTreeSet::new();
        for command in &driver.commands {
            assert!(ids.insert(&command.id), "{}: duplicate {}", driver.id, command.id);
            assert!(
                command.doc.ends_with('.'),
                "{}: {} doc should be a sentence",
                driver.id,
                command.id
            );
            assert!(
                command.doc.len() >= 15,
                "{}: {} doc is too terse to be useful",
                driver.id,
                command.id
            );
            // Describing must not panic and must name every argument.
            let described = command.describe(driver.channels.as_ref());
            assert_eq!(described["args"].as_array().unwrap().len(), command.args.len());
        }
    }
}

#[test]
fn only_a_query_only_actuating_command_keeps_its_class_when_read() {
    let psu = with_command(
        r#"id = "output.voltage"
        doc = "Output voltage."
        safety = "actuate"
        args = [{ name = "value", type = "quantity", unit = "V", min = 0, max = 30 }]
        set = "VOLT {value}"
        get = "VOLT?""#,
    )
    .unwrap();
    // Reading a setpoint back changes nothing.
    assert_eq!(
        psu.plan("output.voltage", &Map::new()).unwrap().safety,
        SafetyClass::Read
    );

    let bus = with_command(
        r#"id = "bus.read"
        doc = "Clock a byte in from the bus."
        safety = "actuate"
        get = "BUS:READ?""#,
    )
    .unwrap();
    let plan = bus.plan("bus.read", &Map::new()).unwrap();
    assert_eq!(
        (plan.operation, plan.safety),
        (Operation::Get, SafetyClass::Actuate)
    );

    let status = with_command(
        r#"id = "status.word"
        doc = "Status word."
        get = "STAT?""#,
    )
    .unwrap();
    assert_eq!(
        status.plan("status.word", &Map::new()).unwrap().safety,
        SafetyClass::Read
    );
}

/// A power supply, generator or load drives whatever is wired to it, and an
/// unclassed command would be `configure`, which no policy holds back.
#[test]
fn a_sourcing_instrument_must_state_the_safety_of_every_command_that_writes() {
    let descriptor = |class: &str, safety: &str| {
        format!(
            r#"
            [driver]
            id = "test.source"
            name = "Test source"
            class = ["{class}"]
            protocol = "scpi"
            status = "untested"
            idn_examples = ["ACME,S1,1,1"]
            [[match]]
            idn = {{ manufacturer = "ACME", model = "S1" }}
            [[command]]
            id = "protection.over_voltage_enabled"
            doc = "Over-voltage protection on or off."
            {safety}
            args = [{{ name = "state", type = "bool" }}]
            set = "VOLT:PROT:STAT {{state}}"
            get = "VOLT:PROT:STAT?"
            [[command]]
            id = "status.temperature"
            doc = "Heat sink temperature."
            get = "SYST:TEMP?"
            "#
        )
    };
    for class in ["power_supply", "signal_generator", "electronic_load"] {
        let error = Driver::from_toml(&descriptor(class, ""), "test")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("protection.over_voltage_enabled") && error.contains("must state its safety"),
            "{class}: {error}"
        );
        // Stating it, either way, is the author's decision on record. A read needs none.
        for safety in ["actuate", "configure"] {
            let stated = format!("safety = \"{safety}\"");
            Driver::from_toml(&descriptor(class, &stated), "test").unwrap();
        }
    }
    // An instrument that only measures keeps the default.
    Driver::from_toml(&descriptor("multimeter", ""), "test").unwrap();
}

/// The shipped drivers class everything that changes what an output delivers,
/// or what protects the load, as `actuate`: the default policy refuses it.
#[test]
fn shipped_drivers_class_protection_levels_and_generator_outputs_as_actuate() {
    let registry = hwmcp_driver::Registry::builtin().unwrap();
    for (driver, commands) in [
        (
            "rigol.dp800",
            &[
                "protection.over_voltage",
                "protection.over_voltage_enabled",
                "protection.over_current",
                "protection.over_current_enabled",
                "source.voltage",
                "system.reset",
            ][..],
        ),
        (
            "riden.rd6006",
            &[
                "protection.over_voltage",
                "protection.over_current",
                "memory.recall",
            ][..],
        ),
        (
            "rigol.dg1000z",
            &[
                "source.function",
                "source.frequency",
                "source.amplitude",
                "source.offset",
                "output.load",
                "system.reset",
            ][..],
        ),
    ] {
        let driver = registry
            .get(driver)
            .unwrap_or_else(|| panic!("{driver} is built in"));
        for id in commands {
            let command = driver.command(id).unwrap();
            assert_eq!(
                command.safety,
                hwmcp_core::SafetyClass::Actuate,
                "{}.{id}",
                driver.id
            );
        }
    }
}

/// An exponent near the limits of an integer used to overflow when the unit
/// prefix was added to it: a panic in a debug build, and in a release build a
/// wrapped exponent that turned the request into a different, valid number.
#[test]
fn a_quantity_with_an_absurd_exponent_is_refused() {
    use hwmcp_driver::value::parse_quantity;
    for text in [
        "1e2147483647k",
        "1e2147483647kV",
        "1e-2147483648m",
        "1e2147483647",
        "1e400",
        "-1e400",
    ] {
        assert!(parse_quantity(text, "V").is_err(), "{text}");
    }
    assert_eq!(parse_quantity("1e3m", "V").unwrap(), 1.0);
    assert_eq!(parse_quantity("50u", "V").unwrap(), 50e-6);
}

// ---- the virtual bench: what a driver offers to it ---------------------------

#[test]
fn a_driver_offers_the_values_it_marks_dashboard() {
    let psu = driver("sim.psu");
    let offered = psu.dashboard();
    let ids: Vec<&str> = offered.iter().map(|v| v.id.as_str()).collect();
    assert!(
        ids.starts_with(&["measure:voltage_dc", "measure:current_dc", "measure:power"]),
        "{ids:?}"
    );
    assert!(ids.contains(&"command:output.enabled"), "{ids:?}");
    // Settings nobody marked stay off the bench.
    assert!(!ids.contains(&"command:protection.over_voltage"), "{ids:?}");
    let voltage = &offered[0];
    assert_eq!(
        (
            voltage.label.as_str(),
            voltage.unit.as_str(),
            voltage.kind,
            voltage.channels
        ),
        ("Output voltage", "V", "number", 0)
    );
    let enabled = offered.iter().find(|v| v.id == "command:output.enabled").unwrap();
    assert_eq!(enabled.kind, "boolean");

    // A scope's measurements exist once per channel.
    let scope = driver("sim.scope");
    let frequency = scope
        .dashboard()
        .into_iter()
        .find(|v| v.id == "measure:frequency")
        .unwrap();
    assert_eq!(frequency.channels, 2);
}

#[test]
fn only_marked_values_can_be_read_for_the_bench() {
    use hwmcp_driver::DashboardRead;
    let psu = driver("sim.psu");
    assert!(matches!(
        psu.dashboard_read("measure:voltage_dc", None).unwrap(),
        DashboardRead::Measure { quantity, unit, .. } if quantity == "voltage_dc" && unit == "V"
    ));
    assert_eq!(
        psu.dashboard_read("command:output.enabled", None).unwrap(),
        DashboardRead::Command {
            command: "output.enabled".into(),
            args: Map::new()
        }
    );
    for refused in [
        "command:protection.over_voltage",
        "measure:nope",
        "output.enabled",
        "command:",
        "",
    ] {
        assert!(
            matches!(psu.dashboard_read(refused, None), Err(Error::Unsupported(_))),
            "{refused}"
        );
    }
    // A measurement the driver did not mark (a diode test drives current through the part).
    let meter = driver("keysight.truevolt");
    assert!(meter.measure("diode").is_some());
    assert!(matches!(
        meter.dashboard_read("measure:diode", None),
        Err(Error::Unsupported(_))
    ));
    assert!(meter.dashboard_read("measure:voltage_dc", None).is_ok());
    // Channels are required where the value has them, and refused where it has none.
    let scope = driver("sim.scope");
    assert!(scope.dashboard_read("measure:frequency", None).is_err());
    assert!(scope.dashboard_read("measure:frequency", Some(3)).is_err());
    assert_eq!(
        scope.dashboard_read("command:channel.scale", Some(2)).unwrap(),
        DashboardRead::Command {
            command: "channel.scale".into(),
            args: args(json!({ "channel": 2 }))
        }
    );
    assert!(scope.dashboard_read("command:channel.scale", None).is_err());
    assert!(psu.dashboard_read("measure:voltage_dc", Some(1)).is_err());
}

#[test]
fn the_dashboard_key_is_checked_when_a_driver_loads() {
    let base = r#"id = "x.y"
        doc = "A value."
        safety = "actuate""#;
    // A name, or just the flag; `false` is the same as no key.
    let named = with_command(&format!("{base}\nargs = [{{ name = \"v\", type = \"bool\" }}]\nset = \"X {{v}}\"\nget = \"X?\"\ndashboard = \"Output on\"")).unwrap();
    assert_eq!(named.dashboard()[0].label, "Output on");
    let flagged = with_command(&format!("{base}\nargs = [{{ name = \"v\", type = \"bool\" }}]\nset = \"X {{v}}\"\nget = \"X?\"\ndashboard = true")).unwrap();
    assert_eq!(flagged.dashboard()[0].label, "X y");
    let off = with_command(&format!("{base}\nargs = [{{ name = \"v\", type = \"bool\" }}]\nset = \"X {{v}}\"\nget = \"X?\"\ndashboard = false")).unwrap();
    assert!(off.dashboard().is_empty());

    let refused = |command: &str, why: &str| {
        let error = with_command(command).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
    };
    // Nothing to read.
    refused(
        &format!("{base}\naction = \"GO\"\ndashboard = true"),
        "dashboard needs a get",
    );
    // A query that acts on the hardware must not be read over and over.
    refused(
        &format!("{base}\nget = \"SCAN?\"\ndashboard = true"),
        "acts on the hardware",
    );
    // The bench cannot choose arguments other than a channel.
    refused(
        &format!("{base}\nargs = [{{ name = \"slot\", type = \"int\" }}, {{ name = \"v\", type = \"bool\" }}]\nset = \"X{{slot}} {{v}}\"\nget = \"X{{slot}}?\"\ndashboard = true"),
        "no argument, or one channel",
    );
    refused(&format!("{base}\nargs = [{{ name = \"v\", type = \"bool\" }}]\nset = \"X {{v}}\"\nget = \"X?\"\ndashboard = \"\""), "name is empty");
    refused(
        &format!("{base}\nargs = [{{ name = \"v\", type = \"bool\" }}]\nset = \"X {{v}}\"\nget = \"X?\"\ndashboard = \"{}\"", "n".repeat(41)),
        "longer than 40",
    );
}

/// A label printer whose print capability and print command are given.
fn printer(capability: &str, command: &str) -> hwmcp_core::Result<Driver> {
    let source = format!(
        r#"
        [driver]
        id = "test.printer"
        name = "Printer"
        class = ["label_printer"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,LP1,1,1"]
        [[match]]
        idn = {{ manufacturer = "ACME", model = "LP1" }}
        [capability.print]
        {capability}
        [[command]]
        id = "label.print_rows"
        doc = "Print rows of dots."
        {command}
        "#
    );
    Driver::from_toml(&source, "test")
}

const PRINT: &str = r#"command = "label.print_rows"
        head_dots = 96
        dots_per_mm = 8
        default_length_mm = 30
        min_length_mm = 10
        max_length_mm = 100"#;
const ROWS: &str = r#"safety = "actuate"
        args = [{ name = "rows", type = "bytes", min = 12, max = 9600 }]
        action = "PRINT {rows}""#;

#[test]
fn a_print_capability_names_the_command_that_takes_the_rows() {
    let plain = printer(PRINT, ROWS).unwrap();
    let print = plain.print.as_ref().unwrap();
    assert_eq!(
        (print.command.as_str(), print.argument.as_str()),
        ("label.print_rows", "rows")
    );
    assert_eq!(
        (print.leading, print.max_copies),
        (hwmcp_driver::LeadingEdge::Left, 1)
    );
    // The label in dots: along the tape, then across the head.
    assert_eq!(print.dots(None).unwrap(), (240, 96));
    assert_eq!(print.dots(Some(100)).unwrap(), (800, 96));
    for length in [0, 9, 101] {
        let why = print.dots(Some(length)).unwrap_err().to_string();
        assert!(why.contains("10 to 100 mm"), "{why}");
    }
    assert_eq!(print.copies(None).unwrap(), 1);
    assert!(print.copies(Some(0)).is_err() && print.copies(Some(2)).is_err());
    let several = printer(&format!("{PRINT}\nmax_copies = 5\nleading = \"right\""), ROWS).unwrap();
    let print = several.print.as_ref().unwrap();
    assert_eq!(print.leading, hwmcp_driver::LeadingEdge::Right);
    assert_eq!(print.copies(Some(5)).unwrap(), 5);
    assert!(print
        .copies(Some(6))
        .unwrap_err()
        .to_string()
        .contains("1 to 5 copies"));
    assert_eq!(
        several.describe()["capabilities"]["print_label"],
        json!({ "tape_width_mm": 12.0, "default_length_mm": 30, "min_length_mm": 10, "max_length_mm": 100, "max_copies": 5 })
    );
    assert_eq!(
        driver("sim.dmm").describe()["capabilities"]["print_label"],
        Value::Null
    );
}

#[test]
fn a_print_capability_that_cannot_work_is_caught_at_load_time() {
    let why = |capability: &str, command: &str| printer(capability, command).unwrap_err().to_string();
    let swap = |from: &str, to: &str| PRINT.replace(from, to);
    assert!(why(&swap("label.print_rows", "label.other"), ROWS).contains("there is no command"));
    // The command must be an action with the rows as its one argument, and classed actuate.
    for command in [
        r#"safety = "actuate"
        action = "PRINT""#,
        r#"safety = "actuate"
        args = [{ name = "rows", type = "string" }]
        action = "PRINT {rows}""#,
        r#"safety = "actuate"
        args = [{ name = "rows", type = "bytes" }, { name = "n", type = "int" }]
        action = "PRINT {rows} {n}""#,
        r#"safety = "actuate"
        args = [{ name = "rows", type = "bytes" }]
        set = "PRINT {rows}""#,
    ] {
        assert!(
            why(PRINT, command).contains("one argument of type \"bytes\""),
            "{command}"
        );
    }
    for class in ["read", "configure"] {
        let lax = ROWS.replace("actuate", class);
        assert!(
            why(PRINT, &lax).contains("must be classed \"actuate\""),
            "{class}"
        );
    }
    for (from, to) in [
        ("head_dots = 96", "head_dots = 8"),
        ("dots_per_mm = 8", "dots_per_mm = 0"),
        ("min_length_mm = 10", "min_length_mm = 40"),
        ("max_length_mm = 100", "max_length_mm = 20"),
        ("default_length_mm = 30", "default_length_mm = 30\nmax_copies = 0"),
    ] {
        assert!(why(&swap(from, to), ROWS).contains("inconsistent"), "{to}");
    }
    // The longest label has to fit into the argument.
    let short = ROWS.replace("max = 9600", "max = 9599");
    assert!(why(PRINT, &short).contains("more than the command's argument takes"));
    assert!(why(&format!("{PRINT}\nspeed = 3"), ROWS).contains("unknown field"));
}

#[test]
fn a_small_device_lists_its_commands_in_the_overview() {
    let driver = Driver::from_toml(
        r#"
        [driver]
        id = "test.small"
        name = "Small"
        class = ["power_supply"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,S1,1,1"]
        [[match]]
        idn = { manufacturer = "ACME", model = "S1" }
        [[command]]
        id = "output.voltage"
        doc = "Voltage setpoint."
        safety = "actuate"
        args = [{ name = "value", type = "quantity", unit = "V", min = 0, max = 30 }]
        set = "VOLT {value}"
        get = "VOLT?"
        "#,
        "test",
    )
    .unwrap();
    let overview = driver.describe();
    assert_eq!(
        overview["commands"],
        json!(["output.voltage set(value) | get(); value: V 0..30 [actuate]. Voltage setpoint."])
    );
    assert_eq!(overview["command_groups"], Value::Null);
}

#[test]
fn a_search_falls_back_to_some_of_the_words() {
    let registry = Registry::builtin().unwrap();
    let scope = registry.get("rigol.ds1000z").unwrap();
    let hits = scope.search("timebase unicorn", 5);
    assert!(
        hits[0]["id"].as_str().unwrap().starts_with("timebase"),
        "{hits:?}"
    );
    assert!(scope.search("unicorn", 5).is_empty());
}
