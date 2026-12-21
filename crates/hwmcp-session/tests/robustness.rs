//! How sessions behave when instruments misbehave, and under concurrent use.

use std::sync::Arc;
use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_driver::Registry;
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// The fake instruments in these tests listen on this computer.
fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

const DMM_IDN: &str = "hardware-mcp,SIM-DMM,SIM0001,0.1";

fn manager() -> SessionManager {
    SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    )
    .with_timeout(Duration::from_millis(200))
}

async fn connect_scripted(manager: &SessionManager, instrument: Scripted) {
    manager
        .connect_transport(
            "test://scripted",
            Box::new(SimTransport::new(Box::new(instrument))),
            Some("dut"),
        )
        .await
        .unwrap();
}

/// A TCP instrument that identifies as the simulated DMM and then runs `behave`
/// for every further line. Returning `None` closes the connection.
async fn tcp_instrument(behave: fn(&str) -> Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let reply = if line == "*IDN?" {
                Some(DMM_IDN)
            } else {
                behave(&line)
            };
            match reply {
                Some("") => {}
                Some(text) => write.write_all(format!("{text}\n").as_bytes()).await.unwrap(),
                None => return,
            }
        }
    });
    format!("tcp://127.0.0.1:{port}")
}

#[tokio::test]
async fn overload_is_reported_without_a_value() {
    let m = manager();
    connect_scripted(
        &m,
        Scripted::new(DMM_IDN).reply("MEASure:VOLTage:DC?", "+9.90000000E+37"),
    )
    .await;
    let reading = m.measure("dut", "voltage_dc").await.unwrap();
    assert!(reading.overload);
    assert_eq!(reading.value, None);
    assert_eq!(reading.unit, "V");
}

#[tokio::test]
async fn non_numeric_reading_is_a_protocol_error() {
    let m = manager();
    connect_scripted(&m, Scripted::new(DMM_IDN).reply("MEASure:VOLTage:DC?", "OVLD")).await;
    assert!(matches!(
        m.measure("dut", "voltage_dc").await,
        Err(Error::Protocol(_))
    ));
}

#[tokio::test]
async fn instrument_rejecting_a_measurement_explains_itself() {
    let m = manager();
    // No reply scripted: the instrument stays silent and queues -113.
    connect_scripted(&m, Scripted::new(DMM_IDN)).await;
    match m.measure("dut", "voltage_dc").await {
        Err(Error::Instrument(errors)) => assert_eq!(errors[0].code, -113),
        other => panic!("expected an instrument error, got {other:?}"),
    }
}

#[tokio::test]
async fn silent_instrument_times_out() {
    // Answers the error queue but never the measurement.
    let address = tcp_instrument(|line| {
        if line.contains("ERR") {
            Some("+0,\"No error\"")
        } else {
            Some("")
        }
    })
    .await;
    let m = manager();
    m.connect(&address, Some("dut")).await.unwrap();
    assert!(matches!(
        m.measure("dut", "voltage_dc").await,
        Err(Error::Timeout(200))
    ));
}

#[tokio::test]
async fn instrument_hanging_up_is_a_transport_error() {
    let address = tcp_instrument(|_| None).await;
    let m = manager();
    m.connect(&address, Some("dut")).await.unwrap();
    assert!(matches!(
        m.measure("dut", "voltage_dc").await,
        Err(Error::Transport(_))
    ));
    // The dead session can be removed cleanly.
    m.disconnect("dut").await.unwrap();
}

#[tokio::test]
async fn connect_to_something_that_is_not_an_instrument() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _held = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let error = manager()
        .connect(&format!("tcp://127.0.0.1:{port}"), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not answer *IDN?"), "{error}");
}

#[tokio::test]
async fn connect_to_a_device_with_a_malformed_identity() {
    let m = manager();
    let result = m
        .connect_transport(
            "test://x",
            Box::new(SimTransport::new(Box::new(Scripted::new("hello")))),
            None,
        )
        .await;
    assert!(matches!(result, Err(Error::Protocol(_))));
    assert!(m.devices().await.is_empty());
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_touching_hardware() {
    let m = manager();
    assert!(matches!(
        m.connect("192.168.1.5", None).await,
        Err(Error::InvalidAddress(_))
    ));
    assert!(matches!(
        m.connect("sim://dmm", Some("bad alias")).await,
        Err(Error::Unsupported(_))
    ));
    m.connect("sim://dmm", Some("a")).await.unwrap();
    assert!(matches!(m.raw("a", "*RST\n*IDN?").await, Err(Error::Protocol(_))));
    assert!(matches!(m.disconnect("b").await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_never_mix_up_responses() {
    // Two devices, many simultaneous callers. Each device must answer one
    // request at a time, so every caller gets the reading it asked for.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(hwmcp_sim::serve_tcp(listener, "dmm"));

    let m = Arc::new(SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::default()),
    ));
    m.connect("sim://dmm", Some("local")).await.unwrap();
    m.connect(&format!("tcp://127.0.0.1:{port}"), Some("remote"))
        .await
        .unwrap();

    let expected = [
        ("voltage_dc", 3.3),
        ("resistance", 9985.0),
        ("frequency", 1000.0),
        ("current_dc", 0.1234),
    ];
    let mut tasks = Vec::new();
    for i in 0..200 {
        let m = Arc::clone(&m);
        let device = if i % 2 == 0 { "local" } else { "remote" };
        let (quantity, nominal) = expected[i % expected.len()];
        tasks.push(tokio::spawn(async move {
            let reading = m.measure(device, quantity).await.unwrap();
            let value = reading.value.unwrap();
            assert!(
                (value - nominal).abs() / nominal < 0.01,
                "{device} {quantity}: got {value}"
            );
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

/// A multimeter that takes longer than the timeout to answer one measurement.
/// Before, every later reading was the answer to the query before it, and the
/// reading right after the timeout was an error queue entry read as 0.0.
#[tokio::test]
async fn a_slow_reading_does_not_shift_the_readings_after_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut measurements = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            let reply = if line == "*IDN?" {
                DMM_IDN.to_string()
            } else if line.contains("ERR") {
                "+0,\"No error\"".to_string()
            } else if line.starts_with("MEAS") {
                measurements += 1;
                if measurements == 1 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                // Each reading is recognisable: 1 V, 2 V, 3 V, ...
                format!("+{measurements}.0E+00")
            } else {
                continue;
            };
            if write.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
                return;
            }
        }
    });
    let m = manager();
    m.connect(&format!("tcp://127.0.0.1:{port}"), Some("dmm"))
        .await
        .unwrap();
    assert!(matches!(
        m.measure("dmm", "voltage_dc").await,
        Err(Error::Timeout(200))
    ));
    // Give the instrument time to finish the slow one and whatever was queued behind it.
    tokio::time::sleep(Duration::from_millis(700)).await;
    for expected in [2.0, 3.0, 4.0] {
        let reading = m.measure("dmm", "voltage_dc").await.unwrap();
        assert_eq!(
            reading.value,
            Some(expected),
            "the reading taken now, not an earlier one"
        );
    }
}

/// Closing a session whose instrument never answers must still let go of the
/// connection: the device task is stopped after a grace period.
#[tokio::test]
async fn disconnecting_a_session_stuck_in_an_exchange_frees_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (closed, connection_closed) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        // Identifies, then never answers anything again.
        while let Ok(Some(line)) = lines.next_line().await {
            if line == "*IDN?" {
                write.write_all(format!("{DMM_IDN}\n").as_bytes()).await.unwrap();
            }
        }
        let _ = closed.send(());
    });
    let m = Arc::new(
        SessionManager::new(
            Registry::builtin().unwrap(),
            lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
        )
        .with_timeout(Duration::from_secs(600)),
    );
    m.connect(&format!("tcp://127.0.0.1:{port}"), Some("stuck"))
        .await
        .unwrap();
    let waiting = {
        let m = Arc::clone(&m);
        tokio::spawn(async move { m.raw("stuck", "HANG?").await })
    };
    // Let the query reach the instrument, then stop the clock: from here only timers run.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::pause();
    m.disconnect("stuck").await.unwrap();
    tokio::time::timeout(Duration::from_secs(60), connection_closed)
        .await
        .expect("the connection is closed well before the query's own timeout")
        .unwrap();
    assert!(
        waiting.await.unwrap().is_err(),
        "the caller is told the session ended"
    );
}
