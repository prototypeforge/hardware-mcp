//! The HAGiBiS THB03 through a whole session, on the simulated stick.

mod common;
use common::*;

async fn call(manager: &SessionManager, id: &str, given: Value) -> Result<Value, Error> {
    let done = manager.invoke("hdmi", id, &args(given)).await?;
    Ok(done.value.unwrap_or(Value::Null))
}

async fn json_of(manager: &SessionManager, id: &str) -> Value {
    let text = call(manager, id, json!({})).await.unwrap();
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    assert_eq!(
        parse_address("hagibis-thb03://").unwrap().to_string(),
        "hagibis-thb03://"
    );
    assert_eq!(
        parse_address("HAGIBIS-THB03://ABC123").unwrap().to_string(),
        "hagibis-thb03://ABC123"
    );
    assert!(parse_address("hagibis-thb03://a b").is_err());
}

#[tokio::test]
async fn takes_a_picture_and_leaves_the_video_as_it_was() {
    let manager = manager();
    let info = manager
        .connect("sim://hagibis-thb03", Some("hdmi"))
        .await
        .unwrap();
    assert_eq!(info.driver, "hagibis.thb03");
    assert!(info.can_screenshot);
    for on in [false, true] {
        call(&manager, "video.enabled", json!({"state": on}))
            .await
            .unwrap();
        let picture = manager.screenshot("hdmi").await.unwrap();
        assert!(picture.starts_with(&[0xFF, 0xD8, 0xFF]) && picture.ends_with(&[0xFF, 0xD9]));
        assert_eq!(
            call(&manager, "video.enabled", json!({})).await.unwrap(),
            json!(on)
        );
    }
    // The running video takes the new size.
    call(&manager, "video.size", json!({"size": "2560x1440"}))
        .await
        .unwrap();
    let status = json_of(&manager, "status.all").await;
    assert_eq!(status["video"], json!("2560x1440"));
    assert!(manager.raw("hdmi", "SNAP?").await.is_err(), "no raw access");
    manager.disconnect("hdmi").await.unwrap();
}

#[tokio::test]
async fn keeps_and_resets_the_picture_settings() {
    let manager = manager();
    manager
        .connect("sim://hagibis-thb03", Some("hdmi"))
        .await
        .unwrap();
    let names = ["brightness", "contrast", "hue", "saturation"];
    for (at, name) in names.iter().enumerate() {
        let (id, value) = (format!("picture.{name}"), json!(10 + at));
        call(&manager, &id, json!({ "value": value })).await.unwrap();
        assert_eq!(call(&manager, &id, json!({})).await.unwrap(), value);
        assert!(call(&manager, &id, json!({"value": 101})).await.is_err());
    }
    call(&manager, "picture.reset", json!({})).await.unwrap();
    let ranges = json_of(&manager, "status.ranges").await;
    for name in names {
        assert_eq!(ranges[name]["value"], ranges[name]["default"], "{name}");
    }
}

#[tokio::test]
async fn offers_every_size_the_stick_has() {
    let manager = manager();
    manager
        .connect("sim://hagibis-thb03", Some("hdmi"))
        .await
        .unwrap();
    let formats = json_of(&manager, "status.formats").await;
    let sizes = formats["MJPG"].as_array().unwrap();
    assert_eq!(sizes.len(), 11);
    for size in sizes {
        call(&manager, "video.size", json!({"size": size["size"]}))
            .await
            .unwrap();
    }
}
