//! End-to-end tests of the core API against simulated instruments,
//! both in-process and over a real TCP socket.

use hwmcp_core::{DeviceClass, Error};
use hwmcp_driver::Registry;
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use tokio::net::TcpListener;

/// The fake instruments in these tests listen on this computer.
fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

fn manager(raw: RawPolicy) -> SessionManager {
    SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(raw, ActuatePolicy::Deny)),
    )
}

#[tokio::test]
async fn connect_identify_measure_disconnect() {
    let m = manager(RawPolicy::Deny);
    let info = m.connect("sim://dmm", Some("bench-dmm")).await.unwrap();
    assert_eq!(info.driver, "sim.dmm");
    assert_eq!(info.identity.model, "SIM-DMM");
    assert_eq!(info.classes, vec![DeviceClass::Multimeter]);
    assert!(info.quantities.contains(&"voltage_dc".to_string()));

    let reading = m.measure("bench-dmm", "voltage_dc").await.unwrap();
    assert_eq!(reading.unit, "V");
    assert!((reading.value.unwrap() - 3.3).abs() < 0.01);

    assert_eq!(m.devices().await.len(), 1);
    m.disconnect("bench-dmm").await.unwrap();
    assert!(m.devices().await.is_empty());
    assert!(matches!(
        m.measure("bench-dmm", "voltage_dc").await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn works_over_tcp() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(hwmcp_sim::serve_tcp(listener, "dmm"));

    let m = manager(RawPolicy::Queries);
    let info = m.connect(&format!("tcp://127.0.0.1:{port}"), None).await.unwrap();
    assert_eq!(info.alias, "sim-dmm");
    for _ in 0..3 {
        let r = m.measure("sim-dmm", "resistance").await.unwrap();
        assert_eq!(r.unit, "Ohm");
        assert!((r.value.unwrap() - 9985.0).abs() < 10.0);
    }
    assert_eq!(m.raw("sim-dmm", "*OPC?").await.unwrap().as_deref(), Some("1"));
}

#[tokio::test]
async fn unsupported_quantity_lists_alternatives() {
    let m = manager(RawPolicy::Deny);
    m.connect("sim://dmm", None).await.unwrap();
    let err = m.measure("sim-dmm", "capacitance").await.unwrap_err().to_string();
    assert!(err.contains("voltage_dc"), "{err}");
}

#[tokio::test]
async fn aliases_and_duplicate_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(hwmcp_sim::serve_tcp(listener, "dmm"));

    let m = manager(RawPolicy::Deny);
    assert_eq!(m.connect("sim://dmm", None).await.unwrap().alias, "sim-dmm");
    // Same address twice is refused; a second device of the same model gets a suffix.
    assert!(m.connect("sim://dmm", None).await.is_err());
    let second = m.connect(&format!("tcp://127.0.0.1:{port}"), None).await.unwrap();
    assert_eq!(second.alias, "sim-dmm-2");
    assert!(m.connect("sim://nope", None).await.is_err());
}

#[tokio::test]
async fn raw_policy_is_enforced() {
    let deny = manager(RawPolicy::Deny);
    deny.connect("sim://dmm", None).await.unwrap();
    assert!(matches!(
        deny.raw("sim-dmm", "*IDN?").await,
        Err(Error::PolicyDenied(_))
    ));

    let queries = manager(RawPolicy::Queries);
    queries.connect("sim://dmm", None).await.unwrap();
    assert!(queries
        .raw("sim-dmm", "*IDN?")
        .await
        .unwrap()
        .unwrap()
        .contains("SIM-DMM"));
    assert!(matches!(
        queries.raw("sim-dmm", "*RST").await,
        Err(Error::PolicyDenied(_))
    ));
    // A write must not ride along with a query.
    assert!(matches!(
        queries.raw("sim-dmm", "*RST;*IDN?").await,
        Err(Error::PolicyDenied(_))
    ));

    let all = manager(RawPolicy::All);
    all.connect("sim://dmm", None).await.unwrap();
    assert_eq!(all.raw("sim-dmm", "*RST").await.unwrap(), None);
}

#[tokio::test]
async fn instrument_errors_are_reported() {
    let m = manager(RawPolicy::All);
    m.connect("sim://dmm", None).await.unwrap();
    // Rejected write: the error queue entry becomes the tool error.
    match m.raw("sim-dmm", "BOGUS:COMMAND 1").await {
        Err(Error::Instrument(errors)) => assert_eq!(errors[0].code, -113),
        other => panic!("expected instrument error, got {other:?}"),
    }
    // Rejected query: silence is explained by the error queue, not reported as a bare timeout.
    assert!(matches!(
        m.raw("sim-dmm", "BOGUS:QUERY?").await,
        Err(Error::Instrument(_))
    ));
    // The session is still usable afterwards.
    assert!(m.measure("sim-dmm", "voltage_dc").await.is_ok());
}

#[tokio::test]
async fn unknown_instrument_gets_generic_driver() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (stream, _) = listener.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line == "*IDN?" {
                w.write_all(b"ACME Instruments,X-1000,42,1.0\r\n").await.unwrap();
            }
        }
    });

    let m = manager(RawPolicy::Deny);
    let info = m
        .connect(&format!("tcp://127.0.0.1:{port}"), Some("mystery"))
        .await
        .unwrap();
    assert_eq!(info.driver, "generic.scpi");
    assert_eq!(info.identity.firmware, "1.0");
    assert!(matches!(
        m.measure("mystery", "voltage_dc").await,
        Err(Error::Unsupported(_))
    ));
}

#[tokio::test]
async fn the_virtual_bench_reads_marked_values_without_filling_the_event_feed() {
    let m = manager(RawPolicy::Deny);
    m.connect("sim://psu", Some("psu")).await.unwrap();
    m.connect("sim://scope", Some("scope")).await.unwrap();
    let offered = m.dashboard("psu").await.unwrap();
    assert!(offered
        .iter()
        .any(|v| v.id == "measure:voltage_dc" && v.label == "Output voltage"));
    let events_before = m.subscribe().0.len();

    let voltage = m.watch("psu", "measure:voltage_dc", None).await.unwrap();
    assert_eq!((voltage.unit.as_str(), voltage.overload), ("V", false));
    assert!(voltage.value.is_number(), "{:?}", voltage.value);
    // A setpoint reads back as a plain number with its unit, a switch as a boolean.
    let setpoint = m.watch("psu", "command:output.voltage", None).await.unwrap();
    assert!(setpoint.value.is_number() && setpoint.unit == "V", "{setpoint:?}");
    let enabled = m.watch("psu", "command:output.enabled", None).await.unwrap();
    assert_eq!(enabled.value, serde_json::json!(false));
    let frequency = m.watch("scope", "measure:frequency", Some(1)).await.unwrap();
    assert_eq!(
        (frequency.value.as_f64(), frequency.unit.as_str()),
        (Some(1000.0), "Hz")
    );

    // What the driver did not mark cannot be read this way, whatever it is.
    for refused in [
        "command:protection.over_voltage",
        "measure:nope",
        "command:output.voltage; DROP",
    ] {
        assert!(
            matches!(m.watch("psu", refused, None).await, Err(Error::Unsupported(_))),
            "{refused}"
        );
    }
    assert!(matches!(
        m.watch("gone", "measure:voltage_dc", None).await,
        Err(Error::NotFound(_))
    ));
    // A display that reads every second would bury what the clients do.
    assert_eq!(m.subscribe().0.len(), events_before);
    m.measure("psu", "voltage_dc").await.unwrap();
    assert_eq!(m.subscribe().0.len(), events_before + 1);
}
