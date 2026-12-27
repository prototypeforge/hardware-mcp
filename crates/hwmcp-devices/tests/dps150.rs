//! The FNIRSI DPS-150 through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for path in ["COM12", "/dev/ttyACM0"] {
        let url = format!("dps150://{path}");
        let address = parse_address(&url).unwrap();
        assert_eq!(address.to_string(), url);
        assert_eq!(address.port_path(), Some(path));
    }
    for bad in ["", "COM0", "COM3?baud=9600", "host:1"] {
        assert!(parse_address(&format!("dps150://{bad}")).is_err(), "{bad}");
    }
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
