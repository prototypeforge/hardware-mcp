//! The LAN instrument protocols, HiSLIP and VXI-11, end to end: the real
//! transports over real sockets against the simulated instruments. The
//! simulated servers use small message sizes, so longer exchanges are
//! fragmented in both directions.

use hwmcp_core::Error;
use hwmcp_driver::Registry;
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use serde_json::{json, Map};
use tokio::net::TcpListener;

/// The fake instruments in these tests listen on this computer.
fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

async fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn hislip(model: &'static str) -> String {
    let (listener, port) = listener().await;
    tokio::spawn(hwmcp_sim::serve_hislip(listener, model));
    format!("hislip://127.0.0.1:{port}")
}

async fn vxi11(model: &'static str) -> String {
    let (portmap, port) = listener().await;
    let (core, _) = listener().await;
    tokio::spawn(hwmcp_sim::serve_vxi11(portmap, core, model));
    format!("vxi11://127.0.0.1:{port}")
}

fn manager() -> SessionManager {
    SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    )
    .with_timeout(std::time::Duration::from_millis(400))
}

/// Everything a session does, over whichever protocol `address` names.
async fn exercise_scope(address: String) {
    let m = manager();
    let info = m.connect(&address, Some("scope")).await.unwrap();
    assert_eq!(info.driver, "sim.scope");
    assert!(
        info.address.starts_with(&address),
        "{} vs {address}",
        info.address
    );

    let frequency = m.measure_channel("scope", "frequency", Some(1)).await.unwrap();
    assert_eq!(frequency.value, Some(1000.0));
    let mut args = Map::new();
    args.insert("value".into(), json!("2ms"));
    m.invoke("scope", "timebase.scale", &args).await.unwrap();
    let scale = m.invoke("scope", "timebase.scale", &Map::new()).await.unwrap();
    assert_eq!(scale.value.unwrap()["value"], 0.002);

    // Binary blocks far larger than one protocol message.
    let waveform = m.capture("scope", 1).await.unwrap();
    assert_eq!(waveform.samples.len(), 1200);
    let stats = waveform.stats().unwrap();
    assert!((stats.peak_to_peak - 2.0).abs() < 0.05, "{}", stats.peak_to_peak);
    let image = m.screenshot("scope").await.unwrap();
    assert!(image.starts_with(b"\x89PNG") && image.len() > 1000);

    // A program message longer than the instrument accepts in one piece.
    let long = format!("*IDN?{}", " ".repeat(700));
    let identity = m.raw("scope", &long).await.unwrap().unwrap();
    assert!(identity.contains("SIM-SCOPE"), "{identity}");

    // A rejected query: silence, then the instrument's own explanation, and
    // the session keeps working afterwards.
    let rejected = m.raw("scope", "BOGUS:QUERY?").await.unwrap_err();
    assert!(matches!(rejected, Error::Instrument(_)), "{rejected}");
    assert_eq!(m.raw("scope", "*OPC?").await.unwrap().as_deref(), Some("1"));
    let again = m.measure_channel("scope", "frequency", Some(1)).await.unwrap();
    assert_eq!(again.value, Some(1000.0));

    m.disconnect("scope").await.unwrap();
}

#[tokio::test]
async fn a_session_over_hislip() {
    exercise_scope(hislip("scope").await).await;
}

#[tokio::test]
async fn a_session_over_vxi11() {
    exercise_scope(vxi11("scope").await).await;
}

#[tokio::test]
async fn every_lan_protocol_reaches_the_same_multimeter_reading() {
    let (tcp_listener, tcp_port) = listener().await;
    tokio::spawn(hwmcp_sim::serve_tcp(tcp_listener, "dmm"));
    let m = manager();
    for (alias, address) in [
        ("raw", format!("tcp://127.0.0.1:{tcp_port}")),
        ("hislip", hislip("dmm").await),
        ("vxi11", vxi11("dmm").await),
    ] {
        m.connect(&address, Some(alias)).await.unwrap();
        let reading = m.measure(alias, "voltage_dc").await.unwrap();
        assert_eq!(reading.unit, "V");
        assert!(
            (reading.value.unwrap() - 3.3).abs() < 0.01,
            "{alias}: {reading:?}"
        );
    }
    assert_eq!(m.devices().await.len(), 3);
}

#[tokio::test]
async fn unknown_logical_devices_are_refused_with_the_instruments_reason() {
    let m = manager();
    let address = format!("{}/hislip9", hislip("dmm").await);
    let refused = m.connect(&address, None).await.unwrap_err();
    assert!(refused.to_string().contains("HiSLIP error"), "{refused}");

    let address = format!("{}/inst9", vxi11("dmm").await);
    let refused = m.connect(&address, None).await.unwrap_err();
    assert!(refused.to_string().contains("device not accessible"), "{refused}");
    assert!(m.devices().await.is_empty());
}

#[tokio::test]
async fn hosts_without_the_protocol_fail_cleanly() {
    // A port nobody listens on.
    let (closed, port) = listener().await;
    drop(closed);
    let m = manager();
    for address in [
        format!("hislip://127.0.0.1:{port}"),
        format!("vxi11://127.0.0.1:{port}"),
    ] {
        let failed = m.connect(&address, None).await.unwrap_err();
        assert!(matches!(failed, Error::Transport(_)), "{address}: {failed}");
    }

    // A portmapper that has never heard of VXI-11.
    let (portmap, portmap_port) = listener().await;
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = portmap.accept().await.unwrap();
        let mut call = [0u8; 60];
        stream.read_exact(&mut call).await.unwrap();
        // Accepted reply to the same transaction: port 0, "not registered".
        let mut reply = vec![0x80, 0, 0, 28];
        reply.extend_from_slice(&call[4..8]);
        reply.extend_from_slice(&[
            0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        stream.write_all(&reply).await.unwrap();
    });
    let failed = m
        .connect(&format!("vxi11://127.0.0.1:{portmap_port}"), None)
        .await
        .unwrap_err();
    assert!(failed.to_string().contains("does not offer VXI-11"), "{failed}");
}
