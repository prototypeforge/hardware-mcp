//! The HANMATEK CO601 through a whole session, on the simulated meter.

mod common;
use common::*;

async fn call(manager: &SessionManager, id: &str, given: Value) -> Result<Value, Error> {
    let done = manager.invoke("clamp", id, &args(given)).await?;
    Ok(done.value.unwrap_or(Value::Null))
}

async fn status(manager: &SessionManager) -> Value {
    let text = call(manager, "status.all", json!({})).await.unwrap();
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

async fn connected() -> SessionManager {
    let manager = manager();
    let info = manager
        .connect("sim://hanmatek-co601", Some("clamp"))
        .await
        .unwrap();
    assert_eq!(info.driver, "hanmatek.co601");
    assert_eq!(info.identity.firmware, "1.4.0");
    manager
}

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    let spelled = |text| parse_address(text).map(|a| a.to_string());
    assert_eq!(spelled("hanmatek-co601://").unwrap(), "hanmatek-co601://");
    assert_eq!(
        spelled("HANMATEK-CO601://a1-b2-c3-d4-e5-f6").unwrap(),
        "hanmatek-co601://A1:B2:C3:D4:E5:F6"
    );
    assert!(spelled("hanmatek-co601://COM3").is_err());
}

#[tokio::test]
async fn measures_what_it_is_set_to_and_nothing_else() {
    let manager = connected().await;
    let reading = manager.measure("clamp", "voltage_dc").await.unwrap();
    assert_eq!((reading.value, reading.unit.as_str()), (Some(1.2345), "V"));
    let other = manager.measure("clamp", "current_ac").await;
    let why = instrument_error(other);
    assert!(why.contains("set to voltage_dc, not to current_ac"), "{why}");
    for (function, quantity, value) in [
        ("voltage_ac", "voltage_ac", 230.12),
        ("current_dc", "current_dc", 1.5),
        ("current_ac", "current_ac", 8.2),
        ("capacitance", "capacitance", 47.12e-9),
        ("frequency", "frequency", 50.01),
        // On the second display.
        ("frequency", "duty_cycle", 50.0),
        ("duty_cycle", "duty_cycle", 50.0),
        ("diode", "diode", 0.573),
        ("continuity", "continuity", 0.3),
        ("resistance", "resistance", 1002.1),
    ] {
        call(&manager, "function.select", json!({ "function": function }))
            .await
            .unwrap();
        let reading = manager.measure("clamp", quantity).await.unwrap();
        assert_eq!(reading.value, Some(value), "{quantity}");
    }
}

#[tokio::test]
async fn a_frozen_display_is_not_a_measurement() {
    let manager = connected().await;
    call(&manager, "hold.enabled", json!({"state": true}))
        .await
        .unwrap();
    // Again changes nothing, though the key would.
    call(&manager, "hold.enabled", json!({"state": true}))
        .await
        .unwrap();
    assert!(instrument_error(manager.measure("clamp", "voltage_dc").await).contains("frozen"));
    assert_eq!(status(&manager).await["hold"], json!(true));
    let select = call(&manager, "function.select", json!({"function": "diode"})).await;
    assert!(instrument_error(select).contains("frozen"));
    call(&manager, "hold.enabled", json!({"state": false}))
        .await
        .unwrap();
    manager.measure("clamp", "voltage_dc").await.unwrap();
}

#[tokio::test]
async fn ranges_by_hand_and_back() {
    let manager = connected().await;
    call(&manager, "range.next", json!({})).await.unwrap();
    let now = status(&manager).await;
    assert_eq!(
        (&now["automatic_range"], &now["reading"]["display"]),
        (&json!(false), &json!("1.234 V"))
    );
    call(&manager, "range.auto", json!({"state": true}))
        .await
        .unwrap();
    assert_eq!(status(&manager).await["reading"]["display"], json!("1.2345 V"));
    call(&manager, "function.select", json!({"function": "diode"}))
        .await
        .unwrap();
    let single = call(&manager, "range.next", json!({})).await;
    assert!(instrument_error(single).contains("single range"));
}
