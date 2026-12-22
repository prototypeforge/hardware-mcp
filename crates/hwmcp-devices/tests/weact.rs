//! WeAct Studio Power Monitor Mini V1, on its USB serial port, through a whole session.

mod common;
use common::*;
use hwmcp_devices::{parse_address, weact, Adapter};

#[test]
fn addresses() {
    let address = parse_address("weact://COM15").unwrap();
    assert_eq!(address.to_string(), "weact://COM15");
    let address = parse_address("weact:///dev/ttyACM0").unwrap();
    assert_eq!(address.port_path(), Some("/dev/ttyACM0"));
    assert!(parse_address("weact://COM15?baud=9600").is_err());
    let suggestion = weact::ADAPTER.serial_port(0x1a86, 0xfe0c, "COM15").unwrap();
    assert_eq!(suggestion.address, "weact://COM15");
    assert!(suggestion.note.contains("WeAct"));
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
