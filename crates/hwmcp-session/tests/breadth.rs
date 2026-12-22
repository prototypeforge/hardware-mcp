//! Instruments that do not speak SCPI: a Modbus power supply, a network
//! analyzer with a serial shell, and devices behind an operator's bridge
//! program. All of them go through the same sessions, policy and transcripts.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_driver::Registry;
use hwmcp_session::transcript::Transcript;
use hwmcp_session::{replay, ActuatePolicy, Bound, Limit, Policy, RawPolicy, SessionManager};
use serde_json::{json, Map, Value};

/// The fake instruments in these tests listen on this computer.
fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn open() -> Policy {
    Policy::new(RawPolicy::All, ActuatePolicy::Allow)
}

fn manager() -> SessionManager {
    SessionManager::new(Registry::builtin().unwrap(), lab(open()))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hwmcp-breadth-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn instrument_error(result: Result<impl std::fmt::Debug, Error>) -> String {
    match result {
        Err(Error::Instrument(errors)) => format!("{errors:?}"),
        other => panic!("expected an instrument error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_modbus_supply_is_identified_from_its_registers() {
    let manager = manager();
    let info = manager.connect("sim://psu", None).await.unwrap();
    assert_eq!(info.driver, "sim.psu");
    assert_eq!(info.alias, "sim-psu");
    assert_eq!(info.identity.manufacturer, "hardware-mcp");
    assert_eq!(info.identity.model, "SIM-PSU");
    assert_eq!(info.identity.serial, "1001");
    assert_eq!(info.identity.firmware, "0.1");
    assert!(!info.can_sweep && !info.can_capture_waveform);
    assert!(info.quantities.contains(&"power".to_string()));
}

#[tokio::test]
async fn a_supply_is_set_switched_on_and_measured_over_modbus() {
    let manager = manager();
    manager.connect("sim://psu", Some("psu")).await.unwrap();
    let invoke = |command: &'static str, a: Value| {
        let manager = &manager;
        async move { manager.invoke("psu", command, &args(a)).await }
    };

    // Output off: nothing at the terminals.
    assert_eq!(
        manager.measure("psu", "voltage_dc").await.unwrap().value,
        Some(0.0)
    );

    let sent = invoke("output.voltage", json!({ "value": "3.3V" }))
        .await
        .unwrap();
    assert_eq!(sent.sent, "REG 8 x100 3.3");
    invoke("output.current_limit", json!({ "value": 1 }))
        .await
        .unwrap();
    invoke("output.enabled", json!({ "state": true })).await.unwrap();

    // 3.3 V into the simulated 10 ohm load.
    assert_eq!(
        manager.measure("psu", "voltage_dc").await.unwrap().value,
        Some(3.3)
    );
    assert_eq!(
        manager.measure("psu", "current_dc").await.unwrap().value,
        Some(0.33)
    );
    let power = manager.measure("psu", "power").await.unwrap();
    assert_eq!((power.value, power.unit.as_str()), (Some(1.09), "W"));
    assert_eq!(
        invoke("output.mode", json!({})).await.unwrap().value,
        Some(json!("cv"))
    );
    assert_eq!(
        invoke("output.enabled", json!({})).await.unwrap().value,
        Some(json!(true))
    );
    assert_eq!(
        invoke("output.voltage", json!({})).await.unwrap().value,
        Some(json!({ "value": 3.3, "unit": "V" }))
    );

    // Ask for more than the current limit allows: the supply limits the current.
    invoke("output.voltage", json!({ "value": 20 })).await.unwrap();
    assert_eq!(
        invoke("output.mode", json!({})).await.unwrap().value,
        Some(json!("cc"))
    );
    assert_eq!(
        manager.measure("psu", "voltage_dc").await.unwrap().value,
        Some(10.0)
    );
    assert_eq!(
        manager.measure("psu", "current_dc").await.unwrap().value,
        Some(1.0)
    );

    // Over-voltage protection trips and reports why.
    invoke("protection.over_voltage", json!({ "value": 5 }))
        .await
        .unwrap();
    assert_eq!(
        invoke("output.enabled", json!({})).await.unwrap().value,
        Some(json!(false))
    );
    assert_eq!(
        invoke("protection.tripped", json!({})).await.unwrap().value,
        Some(json!("ovp"))
    );
}

#[tokio::test]
async fn modbus_exceptions_and_bad_messages_surface_as_instrument_errors() {
    let manager = manager();
    manager.connect("sim://psu", Some("psu")).await.unwrap();

    // The simulated supply accepts at most 30 V: Modbus exception 3.
    let refused = instrument_error(manager.raw("psu", "REG 8 x100 31").await);
    assert!(
        refused.contains("Modbus exception 3: illegal data value"),
        "{refused}"
    );
    // A register it does not have, as a query: the silence is explained.
    let missing = instrument_error(manager.raw("psu", "REG? 40").await);
    assert!(
        missing.contains("Modbus exception 2: illegal data address"),
        "{missing}"
    );
    // A value that does not fit a register never reaches the wire.
    let unfit = instrument_error(manager.raw("psu", "REG 8 70000").await);
    assert!(
        unfit.contains("-222") && unfit.contains("does not fit"),
        "{unfit}"
    );
    // SCPI means nothing to a Modbus device.
    let scpi = instrument_error(manager.raw("psu", "*RST").await);
    assert!(
        scpi.contains("-113") && scpi.contains("Undefined header"),
        "{scpi}"
    );
    let syntax = instrument_error(manager.raw("psu", "REG eight 1").await);
    assert!(syntax.contains("-102"), "{syntax}");

    // None of that disturbed the session.
    assert_eq!(
        manager.raw("psu", "REG? 8 x100").await.unwrap().as_deref(),
        Some("5")
    );
}

#[tokio::test]
async fn the_policy_guards_a_modbus_supply_like_any_other_device() {
    // Default policy: nothing that energizes.
    let cautious = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    cautious.connect("sim://psu", Some("psu")).await.unwrap();
    let denied = cautious
        .invoke("psu", "output.enabled", &args(json!({ "state": true })))
        .await;
    assert!(matches!(denied, Err(Error::PolicyDenied(_))), "{denied:?}");
    // Reading stays possible.
    cautious.measure("psu", "voltage_dc").await.unwrap();
    cautious
        .invoke("psu", "output.voltage", &Map::new())
        .await
        .unwrap();

    // An operator limit below what the supply itself accepts.
    let mut policy = open();
    policy.limits.insert(
        "output.voltage".into(),
        Limit {
            arg: None,
            min: None,
            max: Some(Bound::Text("5.5V".into())),
        },
    );
    let limited = SessionManager::new(Registry::builtin().unwrap(), lab(policy));
    limited.connect("sim://psu", Some("psu")).await.unwrap();
    limited
        .invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap();
    let over = limited
        .invoke("psu", "output.voltage", &args(json!({ "value": 12 })))
        .await;
    assert!(matches!(over, Err(Error::PolicyDenied(_))), "{over:?}");
    assert_eq!(
        limited.raw("psu", "REG? 8 x100").await.unwrap().as_deref(),
        Some("5"),
        "the refused value must not have been written"
    );
}

#[tokio::test]
async fn modbus_tcp_reaches_the_same_supply_over_a_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(hwmcp_sim::psu::serve_tcp(listener));

    let manager = manager();
    let address = format!("modbus-tcp://127.0.0.1:{port}?unit=1");
    let info = manager.connect(&address, Some("psu")).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.identity.serial.as_str()),
        ("sim.psu", "1001")
    );
    manager
        .invoke("psu", "output.enabled", &args(json!({ "state": true })))
        .await
        .unwrap();
    assert_eq!(
        manager.measure("psu", "current_dc").await.unwrap().value,
        Some(0.5)
    );

    // Nobody answers as unit 9: say so instead of blaming the driver library.
    let quick = SessionManager::new(Registry::builtin().unwrap(), lab(open()))
        .with_timeout(Duration::from_millis(150));
    let silent = quick
        .connect(&format!("modbus-tcp://127.0.0.1:{port}?unit=9"), None)
        .await
        .unwrap_err();
    assert!(
        silent
            .to_string()
            .contains("did not answer Modbus requests as unit 9"),
        "{silent}"
    );
}

#[tokio::test]
async fn a_network_analyzer_sweeps_over_its_serial_shell() {
    let manager = manager();
    let info = manager.connect("sim://vna", None).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.alias.as_str()),
        ("sim.vna", "sim-vna")
    );
    assert_eq!(info.identity.firmware, "0.1");
    assert!(info.can_sweep);

    let sweep = manager.sweep("sim-vna", 50e6, 150e6, Some(101)).await.unwrap();
    assert_eq!(sweep.frequencies.len(), 101);
    assert_eq!((sweep.frequencies[0], sweep.frequencies[100]), (50e6, 150e6));
    let stats = sweep.stats();
    // The simulated device is a band-pass filter at 100 MHz: matched and transparent there.
    assert_eq!(stats[0].name, "S11");
    assert_eq!(stats[0].min_db_at_hz, 100e6);
    assert!(stats[0].min_db < -60.0 && stats[0].best_vswr.unwrap() < 1.01);
    assert_eq!(stats[1].name, "S21");
    assert_eq!(stats[1].max_db_at_hz, 100e6);
    assert!(stats[1].max_db.abs() < 0.01 && stats[1].min_db < -15.0);
    assert!(sweep
        .touchstone()
        .starts_with("! Written by hardware-mcp\n! Not measured"));

    // Default number of points, and limits checked before anything is sent.
    assert_eq!(
        manager
            .sweep("sim-vna", 1e6, 2e6, None)
            .await
            .unwrap()
            .frequencies
            .len(),
        101
    );
    for (start, stop, points) in [
        (1e3, 2e6, None),
        (1e6, 3e9, None),
        (2e6, 1e6, None),
        (1e6, 2e6, Some(102)),
        (1e6, 2e6, Some(1)),
        (f64::NAN, 2e6, None),
    ] {
        let refused = manager.sweep("sim-vna", start, stop, points).await;
        assert!(
            matches!(refused, Err(Error::Unsupported(_))),
            "{start} {stop} {points:?}: {refused:?}"
        );
    }
}

#[tokio::test]
async fn shell_commands_run_and_their_complaints_become_errors() {
    let manager = manager();
    manager.connect("sim://vna", Some("vna")).await.unwrap();

    manager
        .invoke("vna", "sweep.start", &args(json!({ "frequency": 1_000_000 })))
        .await
        .unwrap();
    manager
        .invoke("vna", "sweep.stop", &args(json!({ "frequency": 30_000_000 })))
        .await
        .unwrap();
    let range = manager.invoke("vna", "sweep.range", &Map::new()).await.unwrap();
    assert_eq!(range.sent, "sweep?");
    assert_eq!(range.value, Some(json!("1000000 30000000 101")));
    let info = manager.invoke("vna", "system.info", &Map::new()).await.unwrap();
    assert_eq!(info.value, Some(json!("SIM-VNA")));

    // Multi-line output comes back whole.
    let frequencies = manager.raw("vna", "frequencies?").await.unwrap().unwrap();
    assert_eq!(frequencies.lines().count(), 101);
    assert!(frequencies.starts_with("1000000\n"));

    // The shell's "what?" and usage messages are errors, not silent successes.
    let unknown = instrument_error(manager.raw("vna", "selfdestruct").await);
    assert!(unknown.contains("Unknown command: selfdestruct?"), "{unknown}");
    let unknown = instrument_error(manager.raw("vna", "selfdestruct?").await);
    assert!(unknown.contains("Unknown command"), "{unknown}");
    let usage = instrument_error(manager.raw("vna", "sweep sideways 5").await);
    assert!(usage.contains("usage: sweep"), "{usage}");

    // And the session is still in step afterwards.
    let version = manager
        .invoke("vna", "system.version", &Map::new())
        .await
        .unwrap();
    assert_eq!(version.value, Some(json!("0.1")));
}

#[tokio::test]
async fn only_network_analyzers_sweep() {
    let manager = manager();
    manager.connect("sim://dmm", Some("dmm")).await.unwrap();
    let refused = manager.sweep("dmm", 1e6, 2e6, None).await.unwrap_err();
    assert!(refused.to_string().contains("cannot sweep"), "{refused}");
}

#[tokio::test]
async fn sessions_without_idn_are_recorded_and_replayed() {
    for (model, alias) in [("psu", "sim-psu"), ("vna", "sim-vna")] {
        let dir = scratch(model);
        let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open())).with_recording(&dir);
        manager.connect(&format!("sim://{model}"), None).await.unwrap();
        if model == "psu" {
            manager
                .invoke(alias, "output.enabled", &args(json!({ "state": true })))
                .await
                .unwrap();
            manager.measure(alias, "voltage_dc").await.unwrap();
            let _ = manager.raw(alias, "REG? 40").await.unwrap_err();
        } else {
            manager.sweep(alias, 90e6, 110e6, Some(5)).await.unwrap();
            manager.invoke(alias, "sweep.resume", &Map::new()).await.unwrap();
            let _ = manager.raw(alias, "bogus").await.unwrap_err();
        }
        manager.disconnect(alias).await.unwrap();

        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let text = std::fs::read_to_string(&file).unwrap();
        // The identity is in the header, since no *IDN? exchange can carry it.
        assert!(text.contains(&format!("# driver: sim.{model}\n")), "{text}");
        assert!(text.contains("# identity: hardware-mcp,SIM-"), "{text}");
        let transcript = Transcript::parse(&text).unwrap();
        let report = replay(Registry::builtin().unwrap(), &transcript).await.unwrap();
        assert_eq!(report.driver, format!("sim.{model}"));
        assert_eq!(report.operations, 3);
        assert_eq!(report.differences, Vec::<String>::new(), "{text}");

        // A replay notices a driver that now sends something else.
        let changed = text
            .replacen("> REG 18 ON", "> REG 18 1", 1)
            .replacen("> resume", "> go", 1);
        assert_ne!(changed, text);
        let report = replay(
            Registry::builtin().unwrap(),
            &Transcript::parse(&changed).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(report.differences.len(), 1, "{:?}", report.differences);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A bridge program: a shell script that answers SCPI on stdin/stdout.
fn bridge(dir: &std::path::Path) -> Vec<String> {
    let script = dir.join("bridge.sh");
    std::fs::write(
        &script,
        r#"while IFS= read -r line; do
  case "$line" in
    "*IDN?") echo "ACME,BRIDGE-1,B007,2.0" ;;
    "SYSTem:ERRor?") if [ -n "$err" ]; then echo "$err"; err=""; else echo '0,"No error"'; fi ;;
    "TEMP?") echo "21.5" ;;
    "HEAT "*) ;;
    *) err='-113,"Undefined header"' ;;
  esac
done
"#,
    )
    .unwrap();
    vec!["sh".into(), script.to_string_lossy().into_owned()]
}

#[tokio::test]
async fn a_bridge_program_attaches_an_instrument_hardware_mcp_cannot_speak_to() {
    let dir = scratch("plugin");
    let plugins = BTreeMap::from([("oven".to_string(), bridge(&dir))]);
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open()))
        .with_plugins(plugins)
        .unwrap();
    assert_eq!(manager.plugins(), ["oven"]);

    let info = manager.connect("plugin://oven", None).await.unwrap();
    assert_eq!(info.address, "plugin://oven");
    assert_eq!(info.identity.model, "BRIDGE-1");
    assert_eq!(
        info.driver, "generic.scpi",
        "no dedicated driver: the generic one applies"
    );
    assert_eq!(
        manager.raw("bridge-1", "TEMP?").await.unwrap().as_deref(),
        Some("21.5")
    );
    assert_eq!(manager.raw("bridge-1", "HEAT 40").await.unwrap(), None);
    let unknown = instrument_error(manager.raw("bridge-1", "MELT").await);
    assert!(unknown.contains("-113"), "{unknown}");
    manager.disconnect("bridge-1").await.unwrap();

    // Only what the operator configured can be started.
    let missing = manager.connect("plugin://shell", None).await.unwrap_err();
    assert!(matches!(missing, Error::NotFound(_)), "{missing}");
    assert!(missing.to_string().contains("configured: oven"), "{missing}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plugin_definitions_are_checked() {
    let build = |name: &str, command: Vec<String>| {
        SessionManager::new(Registry::builtin().unwrap(), lab(open()))
            .with_plugins(BTreeMap::from([(name.to_string(), command)]))
    };
    assert!(build("bad name", vec!["true".into()]).is_err());
    assert!(build("empty", vec![]).is_err());
    assert!(build("blank", vec![String::new()]).is_err());

    let manager = build("ghost", vec!["/nonexistent/hwmcp-bridge".into()]).unwrap();
    let failed = manager.connect("plugin://ghost", None).await.unwrap_err();
    assert!(failed.to_string().contains("cannot start"), "{failed}");

    // A program that exits at once is reported as a closed connection, not a hang.
    let manager = build("quitter", vec!["true".into()])
        .unwrap()
        .with_timeout(Duration::from_secs(5));
    let failed = manager.connect("plugin://quitter", None).await.unwrap_err();
    assert!(matches!(failed, Error::Transport(_)), "{failed}");
}

#[tokio::test]
async fn a_modbus_device_gets_the_driver_that_recognizes_it_not_the_first_one_tried() {
    // A driver added later is tried first. It reads the same model register but
    // does not know the simulated supply's model number, so it must not attach.
    let other = std::fs::read_to_string(format!(
        "{}/../../drivers/riden/rd6006.toml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
    .replace("riden.rd6006", "acme.lookalike");
    let mut registry = Registry::builtin().unwrap();
    registry
        .add(hwmcp_driver::Driver::from_toml(&other, "test").unwrap())
        .unwrap();
    assert_eq!(
        registry.speaking(hwmcp_driver::Protocol::Modbus)[0].id,
        "acme.lookalike"
    );

    let manager = SessionManager::new(registry, lab(open()));
    let info = manager.connect("sim://psu", None).await.unwrap();
    assert_eq!(info.driver, "sim.psu");
    assert_eq!(info.identity.model, "SIM-PSU");
    // The failed attempts left nothing behind in the error queue.
    assert_eq!(
        manager.measure("sim-psu", "input_voltage").await.unwrap().value,
        Some(36.0)
    );

    // With no driver that knows it, the device is refused rather than guessed at.
    let mut strangers = Registry::default();
    strangers
        .add(hwmcp_driver::Driver::from_toml(&other, "test").unwrap())
        .unwrap();
    let refused = SessionManager::new(strangers, lab(open()))
        .connect("sim://psu", None)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("no driver recognizes it"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_v2_family_analyzer_sweeps_over_its_binary_protocol() {
    let manager = manager();
    let info = manager.connect("sim://vna2", None).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.identity.model.as_str()),
        ("sim.vna2", "variant 83 rev 1")
    );
    assert_eq!(info.identity.firmware, "0.1");
    assert!(info.can_sweep);
    let alias = info.alias;

    // More points than one FIFO read can carry.
    let sweep = manager.sweep(&alias, 50e6, 150e6, Some(401)).await.unwrap();
    assert_eq!(sweep.frequencies.len(), 401);
    assert_eq!((sweep.frequencies[0], sweep.frequencies[400]), (50e6, 150e6));
    assert!(sweep.frequencies.windows(2).all(|pair| pair[0] < pair[1]));
    let stats = sweep.stats();
    // The same band-pass filter as the shell analyzer measures.
    assert_eq!((stats[0].name.as_str(), stats[0].min_db_at_hz), ("S11", 100e6));
    assert!(stats[0].min_db < -60.0, "{stats:?}");
    assert_eq!((stats[1].name.as_str(), stats[1].max_db_at_hz), ("S21", 100e6));
    assert!(
        stats[1].max_db.abs() < 0.01 && stats[1].min_db < -15.0,
        "{stats:?}"
    );

    // The device was told what to sweep, and got its screen back afterwards.
    let get = |command: &'static str| {
        let (manager, alias) = (&manager, alias.clone());
        async move {
            manager
                .invoke(&alias, command, &Map::new())
                .await
                .unwrap()
                .value
                .unwrap()
        }
    };
    assert_eq!(get("sweep.start").await, json!(50_000_000));
    assert_eq!(get("sweep.step").await, json!(250_000));
    assert_eq!(get("sweep.points").await, json!(401));
    assert_eq!(get("display.mode").await, json!(2));
    assert_eq!(get("system.battery").await, json!(4100));
    assert_eq!(get("system.version").await, json!("0.1"));

    // Limits are checked before anything is sent.
    for (start, stop, points) in [(1e3, 2e6, None), (1e6, 7e9, None), (1e6, 2e6, Some(1025))] {
        let refused = manager.sweep(&alias, start, stop, points).await;
        assert!(
            matches!(refused, Err(Error::Unsupported(_))),
            "{start} {stop}: {refused:?}"
        );
    }
    // Raw access speaks the adapter's dialect, and its complaints are instrument errors.
    assert_eq!(
        manager.raw(&alias, "MODEL?").await.unwrap().unwrap(),
        "variant 83 rev 1"
    );
    let unknown = instrument_error(manager.raw(&alias, "scan? 1 2 3").await);
    assert!(unknown.contains("-113"), "{unknown}");
}

#[tokio::test]
async fn a_v2_session_is_recorded_and_replayed() {
    let dir = scratch("vna2");
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open())).with_recording(&dir);
    let alias = manager.connect("sim://vna2", None).await.unwrap().alias;
    manager.sweep(&alias, 90e6, 110e6, Some(5)).await.unwrap();
    manager
        .invoke(&alias, "display.release", &Map::new())
        .await
        .unwrap();
    manager.disconnect(&alias).await.unwrap();

    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# driver: sim.vna2\n"), "{text}");
    assert!(text.contains("> SWEEP? 90000000 110000000 5\n"), "{text}");
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!((report.driver.as_str(), report.operations), ("sim.vna2", 2));
    assert_eq!(report.differences, Vec::<String>::new(), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_real_v2_or_litevna_gets_the_v2_driver_and_a_classic_nanovna_does_not() {
    use hwmcp_core::Identity;
    let registry = Registry::builtin().unwrap();
    let claims = |driver: &str, model: &str| {
        registry.get(driver).unwrap().matches(&Identity {
            manufacturer: "NanoVNA".into(),
            model: model.into(),
            serial: String::new(),
            firmware: "2.2".into(),
        })
    };
    assert!(claims("nanovna.v2", "V2 rev 2"));
    assert!(claims("nanovna.v2", "V2 rev 4"));
    assert!(!claims("nanovna.v2", "NanoVNA"));
    assert!(!claims("nanovna.v2", "variant 83 rev 1"));
    assert!(!claims("nanovna.nanovna", "V2 rev 2"));
    assert!(claims("nanovna.nanovna", "NanoVNA"));
    assert_eq!(registry.speaking(hwmcp_driver::Protocol::NanovnaV2).len(), 2);
}

#[tokio::test]
async fn an_ubertooth_scans_the_band_over_usb_requests() {
    let manager = manager();
    let info = manager.connect("sim://ubertooth", None).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.identity.model.as_str()),
        ("sim.ubertooth", "board 83")
    );
    assert_eq!(info.identity.firmware, hwmcp_sim::ubertooth::FIRMWARE);
    assert_eq!(info.identity.serial, "53494d0000000001deadbeef0000002a");
    assert!(info.can_scan_spectrum && !info.can_sweep);
    let alias = info.alias;

    // Nine passes: the advertiser is heard on three of them.
    let spectrum = manager.spectrum(&alias, 2.4e9, 2.483e9, Some(9)).await.unwrap();
    assert_eq!(spectrum.frequencies.len(), 84);
    assert_eq!(
        (spectrum.frequencies[0], spectrum.frequencies[83]),
        (2.4e9, 2.483e9)
    );
    let level = |trace: usize, mhz: usize| spectrum.traces[trace].dbm[mhz - 2400];
    assert_eq!(spectrum.traces[0].name, "peak");
    assert_eq!(spectrum.traces[1].name, "average");
    // The steady network reads the same in both traces: raw -4, minus the offset of 54.
    assert_eq!((level(0, 2437), level(1, 2437)), (-58.0, -58.0));
    // The advertiser: raw -16 on a third of the passes, the floor on the rest.
    assert_eq!(level(0, 2402), -70.0);
    assert!(
        level(1, 2402) < -80.0 && level(1, 2402) > -95.0,
        "{}",
        level(1, 2402)
    );
    assert!(level(0, 2460) <= -93.0);
    let peaks = spectrum.peaks(8, 6.0);
    assert_eq!(peaks[0].hz, 2.437e9);
    let found: Vec<f64> = peaks.iter().map(|p| p.hz).collect();
    // The advertiser stands out where it is alone; at 2426 MHz it sits on the
    // network's skirt, which is stronger, so no peak is claimed there.
    assert_eq!(found, [2.437e9, 2.402e9, 2.48e9]);

    // Settings work, and a scan resets them as the firmware does.
    let mut args = Map::new();
    args.insert("mhz".into(), json!(2402));
    manager.invoke(&alias, "radio.channel", &args).await.unwrap();
    let read = manager
        .invoke(&alias, "radio.channel", &Map::new())
        .await
        .unwrap();
    assert_eq!(read.value, Some(json!(2402)));
    manager.spectrum(&alias, 2.4e9, 2.41e9, Some(1)).await.unwrap();
    let read = manager
        .invoke(&alias, "radio.channel", &Map::new())
        .await
        .unwrap();
    assert_eq!(read.value, Some(json!(2441)));
    // The amplifier pin the firmware raises for a scan is down again afterwards.
    let amplifier = manager
        .invoke(&alias, "radio.amplifier_enabled", &Map::new())
        .await
        .unwrap();
    assert_eq!(amplifier.value, Some(json!(0)));

    // There is no way to reach a transmitting request, raw access included.
    for message in ["TXTEST", "JAM 1", "REPEATER", "PALEVEL 7", "PAEN 1", "RESET"] {
        let refused = instrument_error(manager.raw(&alias, message).await);
        assert!(
            refused.contains("-113") || refused.contains("-102"),
            "{message}: {refused}"
        );
    }
}

#[tokio::test]
async fn an_ubertooth_is_only_ever_sent_receive_only_requests() {
    use hwmcp_protocol::scpi::ScpiClient;
    use hwmcp_protocol::ubertooth::{UbertoothFacade, REQUESTS};
    let (usb, log) = hwmcp_sim::ubertooth::connect_logged();
    let facade = UbertoothFacade::connect(usb, std::time::Duration::from_millis(200))
        .await
        .unwrap();
    let mut client = ScpiClient::new(Box::new(facade));
    let driver = Registry::builtin().unwrap().get("sim.ubertooth").unwrap().clone();
    // Everything the driver can say, plus things it cannot.
    let mut messages: Vec<String> = driver.sample_messages().into_iter().map(|(_, m)| m).collect();
    messages.extend(["TXTEST", "RANGETEST", "JAM 2", "REG 0x05 0xFFFF", "PALEVEL 7"].map(String::from));
    for message in &messages {
        match message.split_whitespace().next().unwrap().ends_with('?') {
            true => drop(client.query(message).await),
            false => drop(client.write(message).await),
        }
    }
    let sent = log.lock().unwrap().clone();
    assert!(sent.len() > 20, "{sent:?}");
    assert!(sent.iter().all(|request| REQUESTS.contains(request)), "{sent:?}");
    for transmitting in [2u8, 17, 20, 29, 30, 31, 54, 58, 59, 60, 65, 68, 71] {
        assert!(!sent.contains(&transmitting));
    }
}

#[tokio::test]
async fn an_ubertooth_session_is_recorded_and_replayed() {
    let dir = scratch("ubertooth");
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open())).with_recording(&dir);
    let alias = manager.connect("sim://ubertooth", None).await.unwrap().alias;
    manager.spectrum(&alias, 2.402e9, 2.48e9, Some(3)).await.unwrap();
    manager.invoke(&alias, "radio.stop", &Map::new()).await.unwrap();
    manager.disconnect(&alias).await.unwrap();

    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# driver: sim.ubertooth\n"), "{text}");
    assert!(text.contains("> SPECAN? 2402000000 2480000000 3\n"), "{text}");
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!((report.driver.as_str(), report.operations), ("sim.ubertooth", 2));
    assert_eq!(report.differences, Vec::<String>::new(), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_real_ubertooth_gets_the_real_driver_and_the_simulator_its_own() {
    use hwmcp_core::Identity;
    let registry = Registry::builtin().unwrap();
    let claims = |driver: &str, manufacturer: &str, model: &str| {
        registry.get(driver).unwrap().matches(&Identity {
            manufacturer: manufacturer.into(),
            model: model.into(),
            serial: "0123456789abcdef0123456789abcdef".into(),
            firmware: "2020-12-R1".into(),
        })
    };
    let real = "greatscott.ubertooth_one";
    assert!(claims(real, "Great Scott Gadgets", "Ubertooth One"));
    assert!(claims(real, "Great Scott Gadgets", "Ubertooth Zero"));
    // A conference badge with other hardware, and the simulator's made-up board.
    assert!(!claims(real, "Great Scott Gadgets", "ToorCon 13 Badge"));
    assert!(!claims(real, "Great Scott Gadgets", "board 83"));
    assert!(claims("sim.ubertooth", "hardware-mcp", "board 83"));
    assert!(!claims("sim.ubertooth", "hardware-mcp", "Ubertooth One"));
    assert_eq!(registry.speaking(hwmcp_driver::Protocol::Ubertooth).len(), 2);
    let driver = registry.get(real).unwrap();
    assert_eq!(driver.status, hwmcp_driver::Status::Untested);
    // Nothing in the driver energizes or transmits.
    assert!(driver
        .commands
        .iter()
        .all(|c| c.safety <= hwmcp_core::SafetyClass::Configure));
}

#[tokio::test]
async fn a_connected_device_can_be_renamed() {
    let manager = manager();
    manager.connect("sim://dmm", None).await.unwrap();
    manager.connect("sim://scope", Some("scope")).await.unwrap();
    let (_, mut events) = manager.subscribe();

    let info = manager.rename("sim-dmm", "rail-meter").await.unwrap();
    assert_eq!(
        (info.alias.as_str(), info.address.as_str()),
        ("rail-meter", "sim://dmm")
    );
    // The session is the same one: it answers under the new name only.
    assert_eq!(
        manager.measure("rail-meter", "voltage_dc").await.unwrap().unit,
        "V"
    );
    assert!(matches!(
        manager.measure("sim-dmm", "voltage_dc").await,
        Err(Error::NotFound(_))
    ));
    let names: Vec<String> = manager.devices().await.into_iter().map(|d| d.alias).collect();
    assert_eq!(names, ["rail-meter", "scope"]);
    // Watchers see the old name leave and the new one arrive.
    let gone = events.recv().await.unwrap();
    let here = events.recv().await.unwrap();
    assert_eq!(gone.device, "sim-dmm");
    assert_eq!(here.device, "rail-meter");

    // Renaming to itself is a no-op; a taken, invalid or unknown name is refused and changes nothing.
    assert_eq!(manager.rename("scope", "scope").await.unwrap().alias, "scope");
    for (from, to, why) in [
        ("rail-meter", "scope", "already in use"),
        ("rail-meter", "my meter", "must be 1-64 characters"),
        ("nope", "x", "no connected device"),
    ] {
        let said = manager.rename(from, to).await.unwrap_err().to_string();
        assert!(said.contains(why), "{said}");
    }
    assert_eq!(manager.devices().await.len(), 2);
    assert_eq!(
        manager.measure("rail-meter", "voltage_dc").await.unwrap().unit,
        "V"
    );
}

#[tokio::test]
async fn bp5_serializes_queries_and_refuses_raw_even_with_open_policy() {
    let manager = manager();
    let (a, b) = tokio::join!(
        manager.connect("sim://bp5", Some("one")),
        manager.connect("sim://bp5", Some("two"))
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let info = a.or(b).unwrap();
    assert_eq!(info.driver, "buspirate.5");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let alias = &info.alias;
    for command in ["DEVICE?", "CONFIG", "*RST", "DATA?"] {
        assert!(matches!(
            manager.raw(alias, command).await,
            Err(Error::PolicyDenied(_))
        ));
    }
    let empty = Map::new();
    assert!(manager.invoke(alias, "power.voltage", &empty).await.is_err());
    assert!(manager
        .invoke(alias, "status.power", &args(json!({"enable":true})))
        .await
        .is_err());
    let (pins, power) = tokio::join!(
        manager.invoke(alias, "status.pins", &empty),
        manager.invoke(alias, "status.power", &empty)
    );
    assert!(pins.unwrap().value.unwrap().as_str().unwrap().contains("adc_mv"));
    assert!(power
        .unwrap()
        .value
        .unwrap()
        .as_str()
        .unwrap()
        .contains("measured_mv"));
    manager.disconnect(alias).await.unwrap();
    manager.connect("sim://bp5", Some("again")).await.unwrap();
}

#[tokio::test]
async fn bp5_simulated_status_replays() {
    let dir = scratch("bp5");
    let manager = manager().with_recording(&dir);
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    manager.invoke("bp", "status.device", &Map::new()).await.unwrap();
    manager.disconnect("bp").await.unwrap();
    let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("SIMULATED"));
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!(report.operations, 1);
    assert!(report.differences.is_empty(), "{report:?}");
}

fn text(result: hwmcp_core::Result<hwmcp_session::Invocation>) -> String {
    result.unwrap().value.unwrap().as_str().unwrap().to_owned()
}

#[tokio::test]
async fn bp5_scans_and_reads_the_simulated_vl53l0x() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let empty = Map::new();
    // Not in I2C mode yet: refused by the adapter before any bus traffic.
    assert!(matches!(
        manager.invoke("bp", "i2c.scan", &empty).await,
        Err(Error::Instrument(_))
    ));
    manager
        .invoke("bp", "i2c.begin", &args(json!({"speed": 100})))
        .await
        .unwrap();
    // Unpowered, nothing pulls the lines up: an error, not a bus full of devices.
    let unpowered = manager.invoke("bp", "i2c.scan", &empty).await;
    assert!(
        matches!(&unpowered, Err(Error::Instrument(e)) if e[0].message.contains("the supply is off")),
        "{unpowered:?}"
    );
    manager.invoke("bp", "power.enable", &empty).await.unwrap();
    assert_eq!(text(manager.invoke("bp", "i2c.scan", &empty).await), "[41]");
    let id: Value = serde_json::from_str(&text(
        manager
            .invoke(
                "bp",
                "i2c.read",
                &args(json!({"address": 41, "register": 192, "count": 3})),
            )
            .await,
    ))
    .unwrap();
    assert_eq!(id["hex"], "EEAA10");
    assert_eq!(id["data"], json!([238, 170, 16]));
    // A missing device is the instrument's error; the link survives it.
    let missing = manager
        .invoke(
            "bp",
            "i2c.read",
            &args(json!({"address": 48, "register": 0, "count": 1})),
        )
        .await;
    assert!(
        matches!(&missing, Err(Error::Instrument(e)) if e[0].message.contains("0x30")),
        "{missing:?}"
    );
    for bad in [
        json!({"address": 7, "register": 0, "count": 1}),
        json!({"address": 41, "register": 0, "count": 513}),
    ] {
        assert!(manager.invoke("bp", "i2c.read", &args(bad)).await.is_err());
    }
    assert!(manager
        .invoke("bp", "i2c.begin", &args(json!({"speed": 1001})))
        .await
        .is_err());
    // Ranging needs the start sequence first.
    assert!(matches!(
        manager.invoke("bp", "ranging.distance", &empty).await,
        Err(Error::Instrument(_))
    ));
    manager.invoke("bp", "ranging.start", &empty).await.unwrap();
    for _ in 0..3 {
        let sample: Value =
            serde_json::from_str(&text(manager.invoke("bp", "ranging.distance", &empty).await)).unwrap();
        assert_eq!(sample["distance_mm"], hwmcp_sim::bpio::DISTANCE_MM);
        assert_eq!(sample["valid"], true);
    }
    manager.invoke("bp", "ranging.stop", &empty).await.unwrap();
    manager
        .invoke("bp", "pullups.set", &args(json!({"state": true})))
        .await
        .unwrap();
    manager.invoke("bp", "system.safe_state", &empty).await.unwrap();
    let status: Value =
        serde_json::from_str(&text(manager.invoke("bp", "status.device", &empty).await)).unwrap();
    assert_eq!(status["mode"], "HiZ");
    assert_eq!(status["power"]["enabled"], false);
    assert_eq!(status["pins"]["pullups"], false);
}

#[tokio::test]
async fn bp5_offers_its_supply_and_pins_to_the_virtual_bench() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let offered: Vec<String> = manager
        .dashboard("bp")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    let mut expected: Vec<String> = [
        "measure:voltage_dc",
        "measure:current_dc",
        "command:power.enabled",
    ]
    .map(String::from)
    .to_vec();
    expected.extend((0..8).map(|n| format!("command:pins.io{n}_voltage")));
    assert_eq!(offered, expected);
    let watch = |id: &'static str| {
        let manager = &manager;
        async move { manager.watch("bp", id, None).await.unwrap() }
    };
    assert_eq!(watch("command:power.enabled").await.value, json!(false));
    for (command, arguments) in [
        ("power.set", json!({"voltage": 1.8, "current": 0.02})),
        ("pins.output", json!({"pin": 2, "high": true})),
        ("pins.output", json!({"pin": 3, "high": false})),
    ] {
        manager.invoke("bp", command, &args(arguments)).await.unwrap();
    }
    assert_eq!(watch("command:power.enabled").await.value, json!(true));
    for (id, value, unit) in [
        ("measure:voltage_dc", 1.8, "V"),
        ("measure:current_dc", 0.005, "A"),
        ("command:pins.io2_voltage", 1.8, "V"),
        ("command:pins.io3_voltage", 0.0, "V"),
    ] {
        let seen = watch(id).await;
        assert_eq!(
            (seen.value.as_f64(), seen.unit.as_str()),
            (Some(value), unit),
            "{id}"
        );
    }
}

#[tokio::test]
async fn bp5_general_commands_reach_any_register_and_pin() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("bp", command, &args(arguments)).await }
    };
    let status =
        || async { serde_json::from_str::<Value>(&text(call("status.device", json!({})).await)).unwrap() };
    call("power.set", json!({"voltage": "2.8V", "current": "100mA"}))
        .await
        .unwrap();
    call("pins.output", json!({"pin": 2, "high": true}))
        .await
        .unwrap();
    call("pins.output", json!({"pin": 3, "high": false}))
        .await
        .unwrap();
    let now = status().await;
    assert_eq!(now["power"]["set_mv"], 2800);
    assert_eq!(now["power"]["set_ma"], 100);
    assert_eq!(now["pins"]["direction_mask"], 0b1100);
    assert_eq!(now["pins"]["value_mask"], 0b0100);
    assert_eq!(now["pins"]["adc_mv"][3], 0);

    // I2C mode is refused while one of its pins is an output, and then owns them.
    call("pins.output", json!({"pin": 0, "high": true}))
        .await
        .unwrap();
    assert!(call("i2c.begin", json!({"speed": 400})).await.is_err());
    call("pins.input", json!({"pin": 0})).await.unwrap();
    call("i2c.begin", json!({"speed": 400})).await.unwrap();
    assert!(call("pins.output", json!({"pin": 1, "high": true}))
        .await
        .is_err());
    call("pins.input", json!({"pin": 2})).await.unwrap();

    // Write two registers, then read them back in each of the three ways.
    call("i2c.write", json!({"address": 41, "data": "40 12 34"}))
        .await
        .unwrap();
    let read = |reply: String| serde_json::from_str::<Value>(&reply).unwrap()["hex"].clone();
    let register = json!({"address": 41, "register": 0x40, "count": 2});
    assert_eq!(read(text(call("i2c.read", register).await)), "1234");
    let transfer = json!({"address": 41, "write": "40", "count": 1});
    assert_eq!(read(text(call("i2c.transfer", transfer).await)), "12");
    let receive = json!({"address": 41, "count": 1});
    assert_eq!(read(text(call("i2c.receive", receive).await)), "34");
    let missing = call("i2c.write", json!({"address": 48, "data": "00 01"})).await;
    assert!(
        matches!(&missing, Err(Error::Instrument(e)) if e[0].message.contains("0x30")),
        "{missing:?}"
    );

    for (command, bad) in [
        ("power.set", json!({"voltage": 5.1, "current": 0.1})),
        ("power.set", json!({"voltage": 3.3, "current": 0})),
        ("pins.output", json!({"pin": 8, "high": true})),
        ("i2c.write", json!({"address": 41, "data": "4"})),
        ("i2c.write", json!({"address": 41, "data": "00".repeat(512)})),
    ] {
        assert!(call(command, bad).await.is_err(), "{command}");
    }
    call("power.off", json!({})).await.unwrap();
    assert_eq!(status().await["power"]["enabled"], false);
    call("system.safe_state", json!({})).await.unwrap();
    assert_eq!(status().await["pins"]["direction_mask"], 0);
}

/// Notes whether it was shut down, like an adapter that switches a supply off.
struct Supply {
    inner: Box<dyn hwmcp_transport::Transport>,
    off: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl hwmcp_transport::Transport for Supply {
    async fn write_message(&mut self, message: &[u8]) -> hwmcp_core::Result<()> {
        self.inner.write_message(message).await
    }
    async fn read_message(&mut self, timeout: std::time::Duration) -> hwmcp_core::Result<Vec<u8>> {
        self.inner.read_message(timeout).await
    }
    async fn read_block(&mut self, timeout: std::time::Duration) -> hwmcp_core::Result<Vec<u8>> {
        self.inner.read_block(timeout).await
    }
    async fn shut_down(&mut self) -> hwmcp_core::Result<()> {
        self.off.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.shut_down().await?;
        Err(Error::Transport("its supply may still be on".into()))
    }
}

#[tokio::test]
async fn bp5_is_shut_down_on_disconnect_even_when_recorded() {
    let off = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let manager = manager().with_recording(&scratch("bp5-off"));
    for alias in ["one", "two"] {
        let link = hwmcp_protocol::bpio::Link::from(hwmcp_sim::bpio::connect());
        let facade = hwmcp_protocol::bpio::Facade::connect(link, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let supply = Supply {
            inner: Box::new(facade),
            off: off.clone(),
        };
        manager
            .connect_transport_as(
                &format!("bpio2://{alias}"),
                Box::new(supply),
                Some(alias),
                "buspirate.5",
            )
            .await
            .unwrap();
        manager.invoke(alias, "power.enable", &Map::new()).await.unwrap();
    }
    // The failure is reported, and the session is gone all the same.
    let failed = manager.disconnect("one").await.unwrap_err().to_string();
    assert!(failed.contains("may still be on"), "{failed}");
    assert_eq!(off.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(manager.devices().await.len(), 1);
    let failed = manager.disconnect_all().await;
    assert_eq!(failed.len(), 1);
    assert_eq!(off.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(manager.devices().await.is_empty());
}

#[tokio::test]
async fn bp5_bus_and_power_commands_need_the_actuate_policy() {
    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let empty = Map::new();
    for (command, arguments) in [
        ("power.enable", json!({})),
        ("power.set", json!({"voltage": 1.8, "current": 0.1})),
        ("power.off", json!({})),
        ("pins.output", json!({"pin": 2, "high": true})),
        ("pins.input", json!({"pin": 2})),
        ("i2c.write", json!({"address": 41, "data": "00"})),
        ("i2c.transfer", json!({"address": 41, "write": "00", "count": 1})),
        ("i2c.receive", json!({"address": 41, "count": 1})),
        ("pullups.set", json!({"state": true})),
        ("i2c.begin", json!({"speed": 100})),
        ("i2c.scan", json!({})),
        ("i2c.read", json!({"address": 41, "register": 192, "count": 1})),
        ("ranging.start", json!({})),
        ("ranging.distance", json!({})),
        ("ranging.stop", json!({})),
        ("system.safe_state", json!({})),
    ] {
        assert!(
            matches!(
                manager.invoke("bp", command, &args(arguments)).await,
                Err(Error::PolicyDenied(_))
            ),
            "{command}"
        );
    }
    assert!(manager.invoke("bp", "status.device", &empty).await.is_ok());
}

#[tokio::test]
async fn dps150_reads_sets_and_checks_what_it_set() {
    let manager = manager();
    let info = manager.connect("sim://dps150", Some("psu")).await.unwrap();
    assert_eq!(info.driver, "fnirsi.dps150");
    assert_eq!(info.identity.model, "DPS-150");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("psu", command, &args(arguments)).await }
    };
    let reading = |q: &'static str| {
        let manager = &manager;
        async move { manager.measure("psu", q).await.unwrap().value.unwrap() }
    };
    assert_eq!(reading("input_voltage").await, 20.0);
    assert_eq!(reading("voltage_dc").await, 0.0);
    call("output.voltage", json!({"value": "3.3V"})).await.unwrap();
    call("output.current_limit", json!({"value": "250mA"}))
        .await
        .unwrap();
    call("output.enabled", json!({"state": true})).await.unwrap();
    assert!((reading("voltage_dc").await - 3.3).abs() < 1e-4);
    assert_eq!(text(call("output.mode", json!({})).await), "cv");
    let status: Value = serde_json::from_str(&text(call("status.all", json!({})).await)).unwrap();
    assert_eq!(
        (status["set_a"].as_f64(), status["output"].as_bool()),
        (Some(0.25), Some(true))
    );
    call("protection.over_voltage", json!({"value": 6}))
        .await
        .unwrap();
    let level = call("protection.over_voltage", json!({})).await.unwrap().value;
    assert_eq!(level, Some(json!({"unit": "V", "value": 6.0})), "{level:?}");
    // A setpoint above the input is kept, as on the real supply; the output stops below the input.
    call("output.voltage", json!({"value": 25})).await.unwrap();
    assert!((reading("voltage_dc").await - 19.85).abs() < 1e-4);
    for (command, bad) in [
        ("output.voltage", json!({"value": 31})),
        ("output.current_limit", json!({"value": 5.2})),
    ] {
        assert!(call(command, bad).await.is_err(), "{command}");
    }
    let shown: Vec<String> = manager
        .dashboard("psu")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert!(
        shown.contains(&"measure:voltage_dc".to_string())
            && shown.contains(&"command:output.enabled".to_string())
    );
    call("output.enabled", json!({"state": false})).await.unwrap();
    manager.disconnect("psu").await.unwrap();
    manager.connect("sim://dps150", Some("again")).await.unwrap();
}

#[tokio::test]
async fn dps150_writes_need_the_actuate_policy() {
    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://dps150", Some("psu")).await.unwrap();
    assert!(manager.measure("psu", "voltage_dc").await.is_ok());
    for (command, arguments) in [
        ("output.enabled", json!({"state": true})),
        ("output.voltage", json!({"value": 1})),
    ] {
        assert!(matches!(
            manager.invoke("psu", command, &args(arguments)).await,
            Err(Error::PolicyDenied(_))
        ));
    }
}

#[tokio::test]
async fn fnb58_measures_counts_and_traces() {
    let manager = manager();
    let info = manager.connect("sim://fnb58", Some("usb")).await.unwrap();
    assert_eq!(info.driver, "fnirsi.fnb58");
    assert_eq!(
        (info.identity.model.as_str(), info.identity.serial.as_str()),
        ("FNB58", "SIM")
    );
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("usb", command, &args(arguments)).await }
    };
    let reading = |q: &'static str| {
        let manager = &manager;
        async move { manager.measure("usb", q).await.unwrap().value.unwrap() }
    };
    assert!((reading("voltage_dc").await - 5.08).abs() < 1e-6);
    assert!((reading("current_dc").await - 0.25).abs() < 0.0101);
    assert!((reading("dplus_voltage").await - 2.7).abs() < 1e-6);
    assert!((reading("temperature").await - 28.6).abs() < 1e-6);
    // Charge and energy are counted from the samples.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status: Value = serde_json::from_str(&text(call("status.all", json!({})).await)).unwrap();
    let counted = status["counted_s"].as_f64().unwrap();
    assert!(counted >= 0.2, "{status}");
    assert!(
        (status["charge_ah"].as_f64().unwrap() * 3600.0 / counted - 0.25).abs() < 0.011,
        "{status}"
    );
    assert!(reading("energy").await > 0.0);
    call("counter.reset", json!({})).await.unwrap();
    assert!(reading("charge").await < 1e-5);
    let trace: Value =
        serde_json::from_str(&text(call("trace.recent", json!({"seconds": "100ms"})).await)).unwrap();
    assert_eq!(trace["rate_hz"], 100.0);
    assert_eq!(trace["volts"].as_array().unwrap().len(), 10);
    assert!(call("trace.recent", json!({"seconds": 11})).await.is_err());
    // It keeps sending while connected: past the 1.5 s it would stop after on its own.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!((reading("voltage_dc").await - 5.08).abs() < 1e-6);
    let shown: Vec<String> = manager
        .dashboard("usb")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert!(
        shown.contains(&"measure:power".to_string()) && shown.contains(&"measure:dplus_voltage".to_string()),
        "{shown:?}"
    );
    manager.disconnect("usb").await.unwrap();
    manager.connect("sim://fnb58", Some("again")).await.unwrap();
}

async fn ask(manager: &SessionManager, id: &str, given: serde_json::Value) -> serde_json::Value {
    let answer = manager
        .invoke("la", id, &args(given))
        .await
        .unwrap_or_else(|e| panic!("{id}: {e}"));
    let text = answer.value.as_ref().and_then(|v| v.as_str()).unwrap_or("null");
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

async fn refused(manager: &SessionManager, id: &str, given: serde_json::Value) -> String {
    let e = manager.invoke("la", id, &args(given)).await.unwrap_err();
    e.to_string()
}

#[tokio::test]
async fn every_saleae_model_is_recognized_with_its_own_limits() {
    for (model, name, last_digital, last_analog) in [
        ("logic8", "Logic 8", 7, 7),
        ("logicpro8", "Logic Pro 8", 7, 7),
        ("logicpro16", "Logic Pro 16", 15, 15),
        ("logicmso", "Logic MSO", 19, 3),
    ] {
        let manager = manager();
        let info = manager
            .connect(&format!("sim://{model}"), Some("la"))
            .await
            .unwrap();
        assert_eq!(info.identity.model, name);
        for (kind, last) in [("digital", last_digital), ("analog", last_analog)] {
            let id = format!("channels.{kind}");
            ask(&manager, &id, json!({ "channels": format!("0,{last}") })).await;
            let why = refused(&manager, &id, json!({ "channels": format!("{}", last + 1) })).await;
            assert!(why.contains(&format!("0 to {last}")), "{why}");
        }
        let threshold = manager
            .invoke("la", "threshold", &args(json!({ "volts": 1.8 })))
            .await;
        assert_eq!(threshold.is_ok(), model != "logic8", "{model}");
        assert!(manager.raw("la", "STATUS?").await.is_err());
    }
}

#[tokio::test]
async fn a_saleae_capture_is_made_read_and_decoded() {
    for model in ["logicpro16", "logicmso"] {
        let manager = manager();
        manager
            .connect(&format!("sim://{model}"), Some("la"))
            .await
            .unwrap();
        assert!(refused(&manager, "edges.stats", json!({ "channel": 0 }))
            .await
            .contains("no capture yet"));
        ask(&manager, "channels.analog", json!({ "channels": "0" })).await;
        let made = ask(&manager, "capture.timed", json!({ "seconds": "10ms" })).await;
        assert_eq!(made["running"], false);

        let stats = ask(&manager, "edges.stats", json!({ "channel": 1 })).await;
        assert!(
            (stats["frequency_hz"].as_f64().unwrap() - 2000.0).abs() < 1e-3,
            "{stats}"
        );
        assert!(
            (stats["duty_percent"].as_f64().unwrap() - 25.0).abs() < 1e-6,
            "{stats}"
        );
        assert_eq!(stats["rising_edges"], 20);
        let list = ask(
            &manager,
            "edges.list",
            json!({ "channel": 1, "from": 1, "count": 2 }),
        )
        .await;
        assert_eq!(list["total_edges"], 40);
        let edges = list["time_s_and_level"].as_array().unwrap();
        // The second edge falls, the third rises.
        assert_eq!(
            (edges.len(), &edges[0][1], &edges[1][1]),
            (2, &json!(0), &json!(1))
        );

        let data = json!({ "channel": 0, "start": 0, "stop": "5ms", "points": 100 });
        let wave = ask(&manager, "wave.data", data).await;
        let points = wave["time_s_and_volts"].as_array().unwrap();
        assert!((50..=100).contains(&points.len()), "{}", points.len());
        assert!((points[0][1].as_f64().unwrap() - 1.65).abs() < 1e-3);
        let stats = ask(&manager, "wave.stats", json!({ "channel": 0 })).await;
        assert!((stats["max_v"].as_f64().unwrap() - 2.65).abs() < 1e-2, "{stats}");

        let i2c = json!({ "sda": 0, "scl": 1, "from": 1, "count": 1 });
        let table = ask(&manager, "decode.i2c", i2c).await;
        assert_eq!(
            (&table["total_rows"], table["rows"].as_array().unwrap().len()),
            (&json!(3), 1)
        );
        assert_eq!(table["rows"][0][4], "0x19");
        let same = json!({ "sda": 1, "scl": 1, "from": 0, "count": 1 });
        assert!(refused(&manager, "decode.i2c", same)
            .await
            .contains("own channel"));

        // Measurements come from captures of their own, and leave this one.
        let hz = manager.measure("la", "frequency").await.unwrap().value.unwrap();
        assert!((hz - 1000.0).abs() < 1e-3, "{hz}");
        let volts = manager.measure("la", "voltage_dc").await.unwrap().value.unwrap();
        assert!((volts - 1.65).abs() < 1e-3, "{volts}");
        assert_eq!(
            ask(&manager, "edges.stats", json!({ "channel": 1 })).await["rising_edges"],
            20
        );

        // Started and stopped by hand: nothing is read or measured in between.
        ask(&manager, "capture.start", json!({})).await;
        assert!(refused(&manager, "edges.stats", json!({ "channel": 1 }))
            .await
            .contains("still running"));
        assert!(manager.measure("la", "frequency").await.is_err());
        assert!(refused(&manager, "capture.timed", json!({ "seconds": 1 }))
            .await
            .contains("is running"));
        ask(&manager, "capture.stop", json!({})).await;
        assert_eq!(
            ask(&manager, "edges.stats", json!({ "channel": 0 })).await["rising_edges"],
            500
        );
        manager.disconnect("la").await.unwrap();
    }
}

#[tokio::test]
async fn saleae_triggers_that_do_not_come_are_given_up_and_refusals_are_explained() {
    let manager = manager();
    manager.connect("sim://logicpro16", Some("la")).await.unwrap();
    let edge = |channel: u32| json!({ "edge": "rising", "channel": channel, "before": "1ms", "after": "10ms", "wait": "50ms" });
    ask(&manager, "capture.on_edge", edge(0)).await;
    assert!(refused(&manager, "capture.on_edge", edge(9))
        .await
        .contains("not recorded"));
    ask(&manager, "channels.digital", json!({ "channels": "0,9" })).await;
    let late = refused(&manager, "capture.on_edge", edge(9)).await;
    assert!(late.contains("did not come within 0.05 s"), "{late}");
    // The capture made before is still there.
    assert!(
        ask(&manager, "edges.stats", json!({ "channel": 0 })).await["rising_edges"]
            .as_u64()
            .unwrap()
            > 0
    );

    // The server's own words, valid values included, and longer than an error queue allows.
    ask(&manager, "rate.digital", json!({ "rate": 1234 })).await;
    let why = refused(&manager, "capture.timed", json!({ "seconds": 1 })).await;
    assert!(
        why.contains("1234 is not supported") && why.contains("25000000"),
        "{why}"
    );
}

#[tokio::test]
async fn weact_measures_lists_pd_steps_and_requests_one() {
    let manager = manager();
    let info = manager.connect("sim://weact", Some("pm")).await.unwrap();
    assert_eq!(info.driver, "weact.power_monitor_mini");
    assert_eq!(info.identity.model, "Power Monitor Mini V1");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("pm", command, &args(arguments)).await }
    };
    let reading = |q: &'static str| {
        let manager = &manager;
        async move { manager.measure("pm", q).await.unwrap().value.unwrap() }
    };
    assert_eq!(reading("voltage_dc").await, 5.0);
    assert_eq!(reading("current_dc").await, 0.5);
    assert_eq!(text(call("input.kind", json!({})).await), "pd");
    let sources: Value = serde_json::from_str(&text(call("pd.sources", json!({})).await)).unwrap();
    assert_eq!(sources["fixed"][1], json!({"step": 2, "volts": 9.0, "amps": 3.0}));
    call("pd.request", json!({"step": 2, "voltage": "9V"}))
        .await
        .unwrap();
    assert_eq!(reading("voltage_dc").await, 9.0);
    assert_eq!(reading("peak_voltage").await, 9.0);
    // A step the source does not have is reported, not passed over.
    let refused = call("pd.request", json!({"step": 2, "voltage": "12V"})).await;
    assert!(
        matches!(&refused, Err(Error::Instrument(e)) if e[0].message.contains("did not take")),
        "{refused:?}"
    );
    call("counter.reset", json!({})).await.unwrap();
    let status: Value = serde_json::from_str(&text(call("status.all", json!({})).await)).unwrap();
    assert_eq!(status["input"], "PD");
    let shown: Vec<String> = manager
        .dashboard("pm")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert!(
        shown.contains(&"measure:power".to_string()) && shown.contains(&"command:input.kind".to_string())
    );
    call("pd.request", json!({"step": 1, "voltage": "5V"}))
        .await
        .unwrap();
    manager.disconnect("pm").await.unwrap();
}

#[tokio::test]
async fn weact_pd_requests_need_the_actuate_policy() {
    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://weact", Some("pm")).await.unwrap();
    assert!(manager.measure("pm", "voltage_dc").await.is_ok());
    assert!(matches!(
        manager
            .invoke("pm", "pd.request", &args(json!({"step": 2, "voltage": 9})))
            .await,
        Err(Error::PolicyDenied(_))
    ));
}

#[tokio::test]
async fn ft4232h_talks_i2c_spi_and_jtag_and_needs_the_actuate_policy() {
    let manager = manager();
    let info = manager.connect("sim://ft4232h", Some("ft")).await.unwrap();
    assert_eq!(info.driver, "ftdi.ft4232h");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("ft", command, &args(arguments)).await }
    };
    // Before i2c.begin the reason is given, not a timeout.
    let early = instrument_error(call("i2c.scan", json!({})).await);
    assert!(early.contains("i2c.begin"), "{early}");
    call("i2c.begin", json!({"speed": 400})).await.unwrap();
    assert_eq!(text(call("i2c.scan", json!({})).await), "[80]");
    call("i2c.write", json!({"address": 80, "data": "10 AB"}))
        .await
        .unwrap();
    let read: Value = serde_json::from_str(&text(
        call("i2c.read", json!({"address": 80, "register": 16, "count": 2})).await,
    ))
    .unwrap();
    assert_eq!(read["hex"], "AB11");
    call("spi.begin", json!({"speed": 1000, "mode": "0"}))
        .await
        .unwrap();
    assert!(text(call("spi.transfer", json!({"data": "9F 00"})).await).contains("9F00"));
    call("jtag.begin", json!({"speed": 1000})).await.unwrap();
    assert!(text(call("jtag.scan", json!({})).await).contains("0x12345A5B"));
    manager.disconnect("ft").await.unwrap();

    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://ft4232h", Some("ft")).await.unwrap();
    manager.invoke("ft", "status.channel", &Map::new()).await.unwrap();
    assert!(matches!(
        manager
            .invoke("ft", "i2c.begin", &args(json!({"speed": 100})))
            .await,
        Err(Error::PolicyDenied(_))
    ));
}

#[tokio::test]
async fn rtlsdr_scans_and_measures_and_refuses_raw() {
    let manager = manager();
    let info = manager.connect("sim://rtlsdr", Some("sdr")).await.unwrap();
    assert_eq!(info.driver, "realtek.rtlsdr_r820t");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let scan = manager.spectrum("sdr", 98e6, 104e6, Some(2)).await.unwrap();
    assert_eq!(scan.frequencies.len(), 601);
    let average = &scan.traces[1].dbm;
    let strongest = (0..601)
        .max_by(|a, b| average[*a].total_cmp(&average[*b]))
        .unwrap();
    assert_eq!(scan.frequencies[strongest], 100e6);
    manager
        .invoke(
            "sdr",
            "tuner.frequency",
            &args(json!({"frequency": "433.92 MHz"})),
        )
        .await
        .unwrap();
    let level = manager
        .measure("sdr", "signal_level")
        .await
        .unwrap()
        .value
        .unwrap();
    assert!((level + 20.0).abs() < 0.5, "{level}");
    let refused = manager
        .invoke("sdr", "tuner.sample_rate", &args(json!({"rate": 500000})))
        .await;
    assert!(refused.is_err());
    manager.disconnect("sdr").await.unwrap();
}

#[tokio::test]
async fn ccdebugger_reads_a_chip_and_guards_its_flash() {
    let manager = manager();
    let info = manager.connect("sim://ccdebugger", Some("cc")).await.unwrap();
    assert_eq!(info.driver, "ti.cc_debugger");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("cc", command, &args(arguments)).await }
    };
    call("target.connect", json!({})).await.unwrap();
    assert!(text(call("target.info", json!({})).await).contains("CC2531"));
    let write = json!({"offset": 4096, "data": "01 02 03 04"});
    let refused = instrument_error(call("flash.write", write.clone()).await);
    assert!(refused.contains("nothing was written"), "{refused}");
    call("flash.erase_page", json!({"page": 2})).await.unwrap();
    call("flash.write", write).await.unwrap();
    assert!(text(call("flash.read", json!({"offset": 4096, "count": 4})).await).contains("01020304"));
    manager.disconnect("cc").await.unwrap();
}

#[tokio::test]
async fn ch9143_carries_data_and_takes_settings() {
    let manager = manager();
    let info = manager.connect("sim://ch9143", Some("ble")).await.unwrap();
    assert_eq!(info.driver, "wch.ch9143");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("ble", command, &args(arguments)).await }
    };
    call("data.write", json!({"data": "68 69"})).await.unwrap();
    assert!(text(call("data.read", json!({"count": 2, "wait_ms": 500})).await).contains("\"hi\""));
    let early = instrument_error(call("at.info", json!({})).await);
    assert!(early.contains("at.test"), "{early}");
    assert_eq!(text(call("at.test", json!({})).await), "on");
    call("at.set_power", json!({"dbm": "-14"})).await.unwrap();
    assert!(text(call("at.info", json!({})).await).contains("\"power_dbm\":-14"));
    manager.disconnect("ble").await.unwrap();
}

#[tokio::test]
async fn robotell_sends_and_receives_frames() {
    let manager = manager();
    let info = manager.connect("sim://robotell", Some("can")).await.unwrap();
    assert_eq!(info.driver, "robotell.usb_can");
    assert_eq!(info.identity.serial, hwmcp_sim::robotell::SERIAL);
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("can", command, &args(arguments)).await }
    };
    call(
        "filter.set",
        json!({"filter": 0, "format": "std", "id": 2024, "mask": 2047}),
    )
    .await
    .unwrap();
    call("can.clear", json!({})).await.unwrap();
    call(
        "can.send",
        json!({"format": "std", "id": 2016, "data": "02 01 0C"}),
    )
    .await
    .unwrap();
    let got: Value = serde_json::from_str(&text(
        call("can.receive", json!({"count": 1, "wait_ms": 1000})).await,
    ))
    .unwrap();
    assert_eq!(
        (&got["frames"][0]["id"], &got["frames"][0]["data"]),
        (&json!(2024), &json!("02010C"))
    );
    call("filter.all", json!({})).await.unwrap();
    call("can.set_bitrate", json!({"bitrate": "250000"}))
        .await
        .unwrap();
    assert!(text(call("status.adapter", json!({})).await).contains("250000"));
    manager.disconnect("can").await.unwrap();
}

#[tokio::test]
async fn fx2logic_captures_triggers_and_decodes() {
    let manager = manager();
    let info = manager.connect("sim://fx2logic", Some("la")).await.unwrap();
    assert_eq!(info.driver, "cypress.fx2_logic8");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("la", command, &args(arguments)).await }
    };
    let parsed = |reply| -> Value { serde_json::from_str(&text(reply)).unwrap() };

    let none = instrument_error(call("edges.stats", json!({"channel": 0})).await);
    assert!(none.contains("no capture yet"), "{none}");
    assert!((manager.measure("la", "frequency").await.unwrap().value.unwrap() - 1000.0).abs() < 0.1);
    assert!((manager.measure("la", "duty_cycle").await.unwrap().value.unwrap() - 25.0).abs() < 0.1);
    let levels = parsed(call("inputs.read", json!({})).await);
    assert_eq!(levels[0], "moving");

    call("rate.digital", json!({"rate": "24MHz"})).await.unwrap();
    let capture = parsed(call("capture.timed", json!({"seconds": "10ms"})).await);
    assert_eq!(capture["samples"], 240_000);
    let first = parsed(call("edges.stats", json!({"channel": 0})).await);
    assert_eq!(first["shortest_high_s"], 0.00025);

    let page = |mut lines: Value| {
        lines["from"] = json!(0);
        lines["count"] = json!(100);
        lines
    };
    let column = |table: &Value, n: usize| -> Vec<Value> {
        table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[n].clone())
            .collect()
    };
    let serial = page(json!({"channel": 1, "baud": 115200, "bits": 8, "parity": "NONE", "inverted": false}));
    let table = parsed(call("decode.serial", serial).await);
    assert_eq!(column(&table, 1), [json!("0x48"), json!("0x69")]);
    assert_eq!(column(&table, 2), [Value::Null, Value::Null]);
    let table = parsed(call("decode.i2c", page(json!({"sda": 2, "scl": 3}))).await);
    let kinds: Vec<Value> = ["start", "address", "data", "data", "stop"]
        .map(|k| json!(k))
        .to_vec();
    assert_eq!(column(&table, 1), kinds);
    assert_eq!(
        column(&table, 2)[1..4],
        [json!("0x50"), json!("0x10"), json!("0x42")]
    );
    assert_eq!(column(&table, 4)[1..4], [json!(true), json!(true), json!(false)]);
    let spi = page(json!({"clock": 4, "mosi": 5, "miso": 6, "enable": 7, "mode": 0, "bits": 8}));
    let table = parsed(call("decode.spi", spi).await);
    assert_eq!(column(&table, 2)[1..3], [json!("0x9F"), json!("0x00")]);
    assert_eq!(column(&table, 3)[1..3], [json!("0x00"), json!("0xEF")]);

    let shared = instrument_error(call("decode.i2c", page(json!({"sda": 2, "scl": 2}))).await);
    assert!(shared.contains("its own channel"), "{shared}");

    // Chip select falls 5 ms into the frame.
    let edge = json!({"edge": "FALLING", "channel": 7, "before": "1ms", "after": "1ms", "wait": "1s"});
    let capture = parsed(call("capture.on_edge", edge).await);
    assert_eq!(
        (&capture["from_s"], &capture["to_s"]),
        (&json!(-0.001), &json!(0.001))
    );
    let list = parsed(call("edges.list", json!({"channel": 7, "from": 0, "count": 1})).await);
    assert_eq!(list["time_s_and_level"][0], json!([0.0, 0]));
    let pulse = json!({"level": "HIGH", "channel": 0, "min": "1ms", "max": "2ms", "before": 0, "after": "1ms", "wait": "20ms"});
    let never = instrument_error(call("capture.on_pulse", pulse).await);
    assert!(never.contains("did not come"), "{never}");
    manager.disconnect("la").await.unwrap();
}
