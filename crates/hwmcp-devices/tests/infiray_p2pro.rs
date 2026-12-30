//! The InfiRay P2 Pro through a whole session, on the simulated camera.

mod common;
use common::*;

async fn connected() -> SessionManager {
    let manager = manager();
    let info = manager.connect("sim://infiray-p2pro", Some("ir")).await.unwrap();
    assert_eq!(info.driver, "infiray.p2pro");
    assert!(info.can_screenshot);
    manager
}

async fn call(manager: &SessionManager, id: &str, given: Value) -> Result<Value, Error> {
    let done = manager.invoke("ir", id, &args(given)).await?;
    Ok(done.value.unwrap_or(Value::Null))
}

async fn json_of(manager: &SessionManager, id: &str, given: Value) -> Value {
    let text = call(manager, id, given).await.unwrap();
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

fn close(value: &Value, wanted: f64) {
    let value = value.as_f64().unwrap_or_else(|| panic!("{value} is no number"));
    assert!((value - wanted).abs() < 0.2, "{value} instead of {wanted}");
}

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    assert_eq!(
        parse_address("infiray-p2pro://").unwrap().to_string(),
        "infiray-p2pro://"
    );
    assert_eq!(
        parse_address("INFIRAY-P2PRO://ABC123").unwrap().to_string(),
        "infiray-p2pro://ABC123"
    );
    assert!(parse_address("infiray-p2pro://a b").is_err());
}

#[tokio::test]
async fn finds_the_hot_part() {
    let manager = connected().await;
    let all = json_of(&manager, "thermal.summary", json!({})).await;
    close(&all["max"], 71.5);
    assert_eq!(all["max_at"], json!({"x": 180, "y": 60}));
    assert_eq!(all["min_at"], json!({"x": 10, "y": 180}));
    close(&all["center"], 30.0);

    let spot = json!({"x": 180, "y": 60});
    let spot = call(&manager, "thermal.spot", spot).await.unwrap();
    close(&spot["value"], 71.4);
    assert_eq!(spot["unit"], json!("C"));
    let away = json!({"x": 0, "y": 0, "width": 40, "height": 24});
    let area = json_of(&manager, "thermal.area", away).await;
    close(&area["max"], 23.0);
    assert!(area.get("center").is_none(), "that is of the whole picture");

    let map = json_of(&manager, "thermal.map", json!({"size": "32x24"})).await;
    let rows = map["rows"].as_array().unwrap();
    assert_eq!((rows.len(), rows[0].as_array().unwrap().len()), (24, 32));
    assert!(rows[7][22].as_f64().unwrap() > 60.0);
    close(&rows[0][0], 23.0);

    for (quantity, wanted) in [
        ("temperature", 30.0),
        ("temperature_max", 71.5),
        ("temperature_min", 22.0),
    ] {
        let reading = manager.measure("ir", quantity).await.unwrap();
        close(&json!(reading.value), wanted);
    }
}

#[tokio::test]
async fn refuses_what_is_outside_the_picture() {
    let manager = connected().await;
    let outside = json!({"x": 200, "y": 0, "width": 57, "height": 1});
    let refused = instrument_error(call(&manager, "thermal.area", outside).await);
    assert!(refused.contains("ends outside"), "{refused}");
    assert!(call(&manager, "thermal.spot", json!({"x": 256, "y": 0}))
        .await
        .is_err());
    assert!(call(&manager, "thermal.summary", json!({})).await.is_ok());
}

#[tokio::test]
async fn draws_pictures_the_way_they_were_asked_for() {
    let manager = connected().await;
    let first = manager.screenshot("ir").await.unwrap();
    assert!(first.starts_with(b"\x89PNG\r\n\x1a\n"));
    let mut seen = vec![first];
    for (id, given) in [
        ("picture.palette", json!({"name": "white_hot"})),
        ("picture.range", json!({"low": 20, "high": 40.5})),
        ("picture.marks", json!({"state": false})),
    ] {
        call(&manager, id, given).await.unwrap();
        let picture = manager.screenshot("ir").await.unwrap();
        assert!(!seen.contains(&picture), "{id} changed nothing");
        seen.push(picture);
    }
    assert_eq!(
        call(&manager, "picture.range", json!({})).await.unwrap(),
        json!("20 40.5")
    );
    let backwards = call(&manager, "picture.range", json!({"low": 30, "high": 20})).await;
    assert!(instrument_error(backwards).contains("above low"));
    call(&manager, "picture.autorange", json!({})).await.unwrap();
    let status = json_of(&manager, "status.all", json!({})).await;
    assert_eq!(status["range"], json!("AUTO"));
    assert_eq!(status["palette"], json!("WHITE_HOT"));
}

#[tokio::test]
async fn leaves_the_video_as_it_was() {
    let manager = connected().await;
    for on in [false, true] {
        call(&manager, "video.enabled", json!({"state": on}))
            .await
            .unwrap();
        manager.screenshot("ir").await.unwrap();
        assert_eq!(
            call(&manager, "video.enabled", json!({})).await.unwrap(),
            json!(on)
        );
    }
    assert!(manager.raw("ir", "SNAP?").await.is_err(), "no raw access");
    manager.disconnect("ir").await.unwrap();
}
