//! The FNIRSI FNB58 through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for text in ["fnb58://", "fnb58://0C9D66AD3C64", "fnb58://COM13"] {
        assert_eq!(parse_address(text).unwrap().to_string(), text);
    }
    assert!(parse_address("fnb58://a&b").is_err());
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
