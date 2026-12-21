//! Using instruments through the core API: commands, waveforms, screenshots
//! and the safety policy, against the simulators in-process and over TCP.

use hwmcp_core::Error;
use hwmcp_driver::{Driver, Operation, Registry};
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use serde_json::{json, Map, Value};
use tokio::net::TcpListener;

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

async fn scope() -> SessionManager {
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    manager.connect("sim://scope", Some("scope")).await.unwrap();
    manager
}

/// A simulated instrument behind a real TCP socket.
async fn over_tcp(model: &'static str) -> SessionManager {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(hwmcp_sim::serve_tcp(listener, model));
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    manager
        .connect(&format!("tcp://127.0.0.1:{port}"), Some(model))
        .await
        .unwrap();
    manager
}

#[tokio::test]
async fn settings_can_be_written_and_read_back() {
    let m = scope().await;
    let set = m
        .invoke(
            "scope",
            "channel.scale",
            &args(json!({ "channel": 1, "value": "200mV" })),
        )
        .await
        .unwrap();
    assert_eq!(
        (set.operation, set.sent.as_str(), set.value),
        (Operation::Set, ":CHANnel1:SCALe 0.2", None)
    );

    let get = m
        .invoke("scope", "channel.scale", &args(json!({ "channel": 1 })))
        .await
        .unwrap();
    assert_eq!(get.operation, Operation::Get);
    assert_eq!(get.value, Some(json!({ "value": 0.2, "unit": "V" })));

    m.invoke(
        "scope",
        "trigger.edge.slope",
        &args(json!({ "value": "negative" })),
    )
    .await
    .unwrap();
    let slope = m
        .invoke("scope", "trigger.edge.slope", &Map::new())
        .await
        .unwrap();
    assert_eq!(slope.value, Some(json!("negative")));

    m.invoke(
        "scope",
        "channel.display",
        &args(json!({ "channel": 2, "value": true })),
    )
    .await
    .unwrap();
    let shown = m
        .invoke("scope", "channel.display", &args(json!({ "channel": 2 })))
        .await
        .unwrap();
    assert_eq!(shown.value, Some(json!(true)));
}

async fn status(m: &SessionManager) -> Value {
    m.invoke("scope", "trigger.status", &Map::new())
        .await
        .unwrap()
        .value
        .unwrap()
}

#[tokio::test]
async fn actions_change_instrument_state() {
    let m = scope().await;
    assert_eq!(status(&m).await, json!("td"));
    let stop = m.invoke("scope", "acquisition.stop", &Map::new()).await.unwrap();
    assert_eq!(stop.operation, Operation::Action);
    assert_eq!(status(&m).await, json!("stop"));
    m.invoke("scope", "acquisition.run", &Map::new()).await.unwrap();
    assert_eq!(status(&m).await, json!("td"));
}

#[tokio::test]
async fn invalid_invocations_never_reach_the_instrument() {
    let instrument = Scripted::new("hardware-mcp,SIM-SCOPE,SIM0002,0.1");
    let log = instrument.log();
    let m = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    m.connect_transport(
        "test://x",
        Box::new(SimTransport::new(Box::new(instrument))),
        Some("scope"),
    )
    .await
    .unwrap();

    for (command, a) in [
        ("channel.scale", json!({ "channel": 9, "value": 1 })),
        ("channel.scale", json!({ "channel": 1, "value": "1A" })),
        ("channel.scale", json!({ "value": 1 })),
        ("channel.coupling", json!({ "channel": 1, "value": "sideways" })),
        ("no.such.command", json!({})),
    ] {
        assert!(
            m.invoke("scope", command, &args(a.clone())).await.is_err(),
            "{command} {a}"
        );
    }
    assert!(
        log.lock().unwrap().is_empty(),
        "rejected requests were sent: {:?}",
        log.lock().unwrap()
    );
}

#[tokio::test]
async fn instrument_side_rejection_is_reported() {
    let m = scope().await;
    // Within the driver's limits, but more than this instrument accepts.
    match m
        .invoke(
            "scope",
            "channel.scale",
            &args(json!({ "channel": 1, "value": "5kV" })),
        )
        .await
    {
        Err(Error::Instrument(errors)) => assert_eq!(errors[0].code, -222),
        other => panic!("expected an instrument error, got {other:?}"),
    }
    // The session keeps working.
    assert!(m
        .invoke("scope", "channel.scale", &args(json!({ "channel": 1 })))
        .await
        .is_ok());
}

#[tokio::test]
async fn scope_measurements_need_a_channel() {
    let m = scope().await;
    let frequency = m.measure_channel("scope", "frequency", Some(1)).await.unwrap();
    assert_eq!(
        (frequency.value, frequency.unit.as_str(), frequency.channel),
        (Some(1000.0), "Hz", Some(1))
    );
    assert!(matches!(
        m.measure("scope", "frequency").await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        m.measure_channel("scope", "frequency", Some(3)).await,
        Err(Error::Unsupported(_))
    ));
    // Channel 2 is off: the scope reports "no value", which is an overload reading.
    let off = m.measure_channel("scope", "voltage_max", Some(2)).await.unwrap();
    assert!(off.overload && off.value.is_none());
}

#[tokio::test]
async fn captured_waveform_matches_the_signal() {
    let m = scope().await;
    let sine = m.capture("scope", 1).await.unwrap();
    assert_eq!(sine.samples.len(), 1200);
    assert_eq!(sine.unit, "V");
    let stats = sine.stats().unwrap();
    assert!((stats.peak_to_peak - 2.0).abs() < 0.1, "{stats:?}");
    assert!(stats.mean.abs() < 0.05);
    assert!((stats.frequency_estimate_hz.unwrap() - 1000.0).abs() < 20.0);
    // 12 divisions of 500 us, centred on the trigger.
    assert!((sine.x_origin + 3e-3).abs() < 1e-9 && (sine.duration() - 6e-3).abs() < 1e-5);

    m.invoke("scope", "timebase.scale", &args(json!({ "value": "50us" })))
        .await
        .unwrap();
    let square = m.capture("scope", 2).await.unwrap().stats().unwrap();
    assert!(
        (square.max - 3.3).abs() < 0.1 && square.min.abs() < 0.1,
        "{square:?}"
    );
    assert!((square.frequency_estimate_hz.unwrap() - 10_000.0).abs() < 300.0);
}

#[tokio::test]
async fn vertical_settings_change_resolution_not_the_measured_signal() {
    let m = scope().await;
    for (scale, offset) in [("200mV", 0.0), ("1V", 1.5), ("5V", -3.0)] {
        m.invoke(
            "scope",
            "channel.scale",
            &args(json!({ "channel": 1, "value": scale })),
        )
        .await
        .unwrap();
        m.invoke(
            "scope",
            "channel.offset",
            &args(json!({ "channel": 1, "value": offset })),
        )
        .await
        .unwrap();
        let stats = m.capture("scope", 1).await.unwrap().stats().unwrap();
        // The signal is the same; only the quantisation step (scale / 25) changes.
        let step = hwmcp_driver::value::parse_quantity(scale, "V").unwrap() / 25.0;
        assert!(
            (stats.peak_to_peak - 2.0).abs() <= 2.0 * step + 1e-9,
            "{scale}: {stats:?}"
        );
        assert!(stats.mean.abs() <= step + 1e-9, "{scale}: {stats:?}");
    }
}

#[tokio::test]
async fn waveform_and_screenshot_over_a_real_socket() {
    let m = over_tcp("scope").await;
    // Binary block, then text, then binary again: the stream must stay aligned.
    let waveform = m.capture("scope", 1).await.unwrap();
    assert_eq!(waveform.samples.len(), 1200);
    let reading = m.measure_channel("scope", "voltage_pp", Some(1)).await.unwrap();
    assert_eq!(reading.value, Some(2.0));
    let image = m.screenshot("scope").await.unwrap();
    assert!(image.starts_with(b"\x89PNG\r\n\x1a\n") && image.len() > 10_000);
    assert_eq!(
        m.capture("scope", 1).await.unwrap(),
        waveform,
        "same setup, same data"
    );
}

#[tokio::test]
async fn capabilities_a_device_lacks_are_refused_clearly() {
    let m = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    m.connect("sim://dmm", Some("dmm")).await.unwrap();
    assert!(matches!(m.capture("dmm", 1).await, Err(Error::Unsupported(_))));
    assert!(matches!(m.screenshot("dmm").await, Err(Error::Unsupported(_))));
    let scope = scope().await;
    assert!(matches!(
        scope.capture("scope", 3).await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(scope.capture("nope", 1).await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn multimeter_configuration_persists_for_read_but_not_for_measure() {
    let m = over_tcp("dmm").await;
    m.invoke("dmm", "sense.voltage_dc.range", &args(json!({ "value": "1V" })))
        .await
        .unwrap();
    let auto = m
        .invoke("dmm", "sense.voltage_dc.autorange", &Map::new())
        .await
        .unwrap();
    assert_eq!(auto.value, Some(json!(false)));
    // 3.3 V on the 1 V range: `read` honors the configuration and overloads.
    let read = m.invoke("dmm", "read", &Map::new()).await.unwrap();
    assert_eq!(read.value.unwrap()["overload"], json!(true));
    // `measure` autoranges, as documented.
    assert!(m.measure("dmm", "voltage_dc").await.unwrap().value.is_some());
    let nplc = m
        .invoke("dmm", "sense.voltage_dc.nplc", &args(json!({ "value": 1 })))
        .await;
    assert!(nplc.is_ok());
    // A value inside the driver's range that the instrument does not offer.
    let odd = m
        .invoke("dmm", "sense.voltage_dc.nplc", &args(json!({ "value": 3 })))
        .await;
    assert!(matches!(odd, Err(Error::Instrument(_))));
}

#[tokio::test]
async fn describe_and_search_work_per_device() {
    let m = scope().await;
    let overview = m.describe("scope").await.unwrap();
    assert_eq!(overview["device"]["alias"], "scope");
    assert_eq!(overview["device"]["identity"]["model"], "SIM-SCOPE");
    assert_eq!(overview["channels"], 2);
    assert!(overview["command_count"].as_u64().unwrap() >= 15);

    let hits = m.search_commands("scope", "timebase", 10).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert!(m.search_commands("scope", "", 3).await.unwrap().len() == 3);
    assert!(matches!(m.describe("nope").await, Err(Error::NotFound(_))));
}

/// A power supply descriptor with one command of each safety class.
fn supply() -> Registry {
    let source = r#"
        [driver]
        id = "test.psu"
        name = "Test supply"
        class = ["power_supply"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,PSU1,1,1"]
        [[match]]
        idn = { manufacturer = "ACME", model = "PSU1" }
        [[command]]
        id = "output.voltage"
        doc = "Output voltage setpoint."
        safety = "actuate"
        args = [{ name = "value", type = "quantity", unit = "V", min = 0, max = 30 }]
        set = "VOLT {value}"
        get = "VOLT?"
        [[command]]
        id = "display.brightness"
        safety = "configure"
        doc = "Display brightness."
        args = [{ name = "value", type = "int", min = 0, max = 10 }]
        set = "DISP:BRIG {value}"
        get = "DISP:BRIG?"
        [[command]]
        id = "calibration.store"
        doc = "Store calibration constants."
        safety = "dangerous"
        action = "CAL:STOR"
    "#;
    let mut registry = Registry::builtin().unwrap();
    registry.add(Driver::from_toml(source, "test").unwrap()).unwrap();
    registry
}

async fn connect_supply(
    actuate: ActuatePolicy,
) -> (SessionManager, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let instrument = Scripted::new("ACME,PSU1,1,1")
        .accept("VOLT 5")
        .reply("VOLT?", "5.000")
        .accept("DISP:BRIG 3")
        .accept("CAL:STOR");
    let log = instrument.log();
    let m = SessionManager::new(supply(), lab(Policy::new(RawPolicy::Deny, actuate)));
    m.connect_transport(
        "test://psu",
        Box::new(SimTransport::new(Box::new(instrument))),
        Some("psu"),
    )
    .await
    .unwrap();
    (m, log)
}

#[tokio::test]
async fn energizing_commands_are_denied_by_default() {
    let (m, log) = connect_supply(ActuatePolicy::Deny).await;
    let denied = m
        .invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap_err();
    assert!(matches!(denied, Error::PolicyDenied(_)));
    assert!(denied.to_string().contains("--allow-actuate"), "{denied}");
    // Reading the setpoint back and harmless settings stay available.
    let setpoint = m.invoke("psu", "output.voltage", &Map::new()).await.unwrap();
    assert_eq!(setpoint.value, Some(json!({ "value": 5.0, "unit": "V" })));
    m.invoke("psu", "display.brightness", &args(json!({ "value": 3 })))
        .await
        .unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        ["VOLT?", "DISP:BRIG 3"],
        "the denied command must not be sent"
    );
}

#[tokio::test]
async fn energizing_commands_run_when_the_operator_allows_them() {
    let (m, log) = connect_supply(ActuatePolicy::Allow).await;
    m.invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap();
    // The driver's limit still applies.
    assert!(m
        .invoke("psu", "output.voltage", &args(json!({ "value": 31 })))
        .await
        .is_err());
    assert_eq!(*log.lock().unwrap(), ["VOLT 5"]);
}

#[tokio::test]
async fn dangerous_commands_are_never_run() {
    for actuate in [ActuatePolicy::Deny, ActuatePolicy::Allow] {
        let (m, log) = connect_supply(actuate).await;
        let denied = m.invoke("psu", "calibration.store", &Map::new()).await;
        assert!(matches!(denied, Err(Error::PolicyDenied(_))));
        assert!(log.lock().unwrap().is_empty());
    }
}
