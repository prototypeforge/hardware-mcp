//! The EMEET PIXY through a whole session. The simulated camera panics on a
//! report it does not know, and on being moved or started in privacy mode.

mod common;
use common::*;

async fn call(manager: &SessionManager, id: &str, given: Value) -> Result<Value, Error> {
    let done = manager.invoke("cam", id, &args(given)).await?;
    Ok(done.value.unwrap_or(Value::Null))
}

async fn json_of(manager: &SessionManager, id: &str, given: Value) -> Value {
    let text = call(manager, id, given).await.unwrap();
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    assert_eq!(parse_address("pixy://").unwrap().to_string(), "pixy://");
    assert_eq!(
        parse_address("PIXY://ABC123").unwrap().to_string(),
        "pixy://ABC123"
    );
    assert!(parse_address("pixy://a b").is_err());
}

#[tokio::test]
async fn takes_a_picture_and_leaves_the_video_as_it_was() {
    let manager = manager();
    let info = manager.connect("sim://pixy", Some("cam")).await.unwrap();
    assert_eq!(info.driver, "emeet.pixy");
    assert_eq!(
        (info.identity.model.as_str(), info.identity.firmware.as_str()),
        ("PIXY", "20.04")
    );
    assert!(info.can_screenshot);
    assert_eq!(
        call(&manager, "video.enabled", json!({})).await.unwrap(),
        json!(false)
    );
    let picture = manager.screenshot("cam").await.unwrap();
    assert!(picture.starts_with(&[0xFF, 0xD8, 0xFF]) && picture.ends_with(&[0xFF, 0xD9]));
    assert_eq!(
        call(&manager, "video.enabled", json!({})).await.unwrap(),
        json!(false)
    );
    call(&manager, "video.enabled", json!({"state": true}))
        .await
        .unwrap();
    manager.screenshot("cam").await.unwrap();
    assert_eq!(
        call(&manager, "video.enabled", json!({})).await.unwrap(),
        json!(true)
    );
    call(&manager, "video.size", json!({"size": "3840x2160"}))
        .await
        .unwrap();
    let status = json_of(&manager, "status.all", json!({})).await;
    assert_eq!(
        (&status["video"], &status["mode"]),
        (&json!("3840x2160"), &json!("standard"))
    );
    assert!(manager.raw("cam", "MODE?").await.is_err(), "no raw access");
    manager.disconnect("cam").await.unwrap();
}

#[tokio::test]
async fn aims_and_remembers_places() {
    let manager = manager();
    manager.connect("sim://pixy", Some("cam")).await.unwrap();
    call(&manager, "aim.pan", json!({"degrees": -35})).await.unwrap();
    call(&manager, "aim.tilt", json!({"degrees": 20})).await.unwrap();
    call(&manager, "aim.zoom", json!({"percent": 150})).await.unwrap();
    call(&manager, "preset.save", json!({"slot": 2})).await.unwrap();
    call(&manager, "aim.home", json!({})).await.unwrap();
    let aim = json_of(&manager, "status.all", json!({})).await["aim"].clone();
    assert_eq!((&aim["pan"]["target"], &aim["zoom"]), (&json!(0.0), &json!(100)));
    call(&manager, "preset.go", json!({"slot": 2})).await.unwrap();
    assert_eq!(call(&manager, "aim.pan", json!({})).await.unwrap(), json!(-35));
    assert_eq!(call(&manager, "aim.tilt", json!({})).await.unwrap(), json!(20));
    let place = json_of(&manager, "preset.place", json!({"slot": 2})).await;
    assert_eq!(place, json!({"saved": true, "pan": -35.0, "tilt": 20.0}));
    call(&manager, "preset.erase", json!({"slot": 2})).await.unwrap();
    let empty = call(&manager, "preset.go", json!({"slot": 2})).await;
    assert!(instrument_error(empty).contains("preset 2 is empty"));
    for (id, bad) in [
        ("aim.pan", json!({"degrees": 151})),
        ("aim.tilt", json!({"degrees": -53})),
        ("aim.zoom", json!({"percent": 200})),
        ("preset.go", json!({"slot": 4})),
    ] {
        assert!(call(&manager, id, bad).await.is_err(), "{id}");
    }
}

#[tokio::test]
async fn tracking_brings_its_own_video_and_takes_it_away() {
    let manager = manager();
    manager.connect("sim://pixy", Some("cam")).await.unwrap();
    call(&manager, "tracking.enabled", json!({"state": true}))
        .await
        .unwrap();
    assert_eq!(
        call(&manager, "status.mode", json!({})).await.unwrap(),
        json!("tracking")
    );
    let aimed = call(&manager, "aim.pan", json!({"degrees": 5})).await;
    assert!(instrument_error(aimed).contains("switch tracking off"));
    // A new size restarts the video, which would end the tracking.
    call(&manager, "video.size", json!({"size": "1280x720"}))
        .await
        .unwrap();
    assert_eq!(
        call(&manager, "tracking.enabled", json!({})).await.unwrap(),
        json!(true)
    );
    manager.screenshot("cam").await.unwrap();
    call(&manager, "tracking.enabled", json!({"state": false}))
        .await
        .unwrap();
    assert_eq!(
        call(&manager, "status.mode", json!({})).await.unwrap(),
        json!("standby")
    );
    // Video the user switched on stays.
    call(&manager, "video.enabled", json!({"state": true}))
        .await
        .unwrap();
    call(&manager, "tracking.enabled", json!({"state": true}))
        .await
        .unwrap();
    call(&manager, "tracking.enabled", json!({"state": false}))
        .await
        .unwrap();
    assert_eq!(
        call(&manager, "status.mode", json!({})).await.unwrap(),
        json!("standard")
    );
}

#[tokio::test]
async fn privacy_is_easy_to_begin_and_not_the_models_to_end() {
    let careful = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    careful.connect("sim://pixy", Some("cam")).await.unwrap();
    call(&careful, "video.enabled", json!({"state": true}))
        .await
        .unwrap();
    call(&careful, "privacy.begin", json!({})).await.unwrap();
    assert_eq!(
        call(&careful, "video.enabled", json!({})).await.unwrap(),
        json!(false)
    );
    assert_eq!(
        call(&careful, "status.mode", json!({})).await.unwrap(),
        json!("privacy")
    );
    let refused = careful.screenshot("cam").await.unwrap_err().to_string();
    assert!(refused.contains("privacy mode"), "{refused}");
    for (id, given) in [
        ("video.enabled", json!({"state": true})),
        ("tracking.enabled", json!({"state": true})),
        ("tracking.enabled", json!({"state": false})),
        ("aim.pan", json!({"degrees": 10})),
        ("aim.zoom", json!({"percent": 120})),
        ("aim.home", json!({})),
        ("preset.save", json!({"slot": 1})),
    ] {
        let refused = call(&careful, id, given).await;
        assert!(instrument_error(refused).contains("privacy mode"), "{id}");
    }
    let ended = call(&careful, "privacy.end", json!({})).await;
    assert!(matches!(ended, Err(Error::PolicyDenied(_))), "{ended:?}");
    assert_eq!(
        call(&careful, "status.mode", json!({})).await.unwrap(),
        json!("privacy")
    );

    let manager = manager();
    manager.connect("sim://pixy", Some("cam")).await.unwrap();
    call(&manager, "privacy.begin", json!({})).await.unwrap();
    call(&manager, "privacy.end", json!({})).await.unwrap();
    manager.screenshot("cam").await.unwrap();
}

#[tokio::test]
async fn every_setting_reads_back_as_written() {
    let manager = manager();
    manager.connect("sim://pixy", Some("cam")).await.unwrap();
    for (id, name, value) in [
        ("aim.pan_speed", "speed", json!(120)),
        ("aim.tilt_speed", "speed", json!(30)),
        ("tracking.framing", "what", json!("upper_body")),
        ("privacy.after", "seconds", json!(300)),
        ("focus.auto", "state", json!(false)),
        ("focus.value", "value", json!(700)),
        ("focus.subject", "what", json!("face")),
        ("exposure.value", "value", json!(-9)),
        ("white_balance.value", "kelvin", json!(3200)),
        ("picture.brightness", "value", json!(100)),
        ("picture.backlight_compensation", "value", json!(2)),
        ("orientation.mirror", "state", json!(true)),
        ("orientation.flip", "state", json!(true)),
        ("orientation.auto_rotate", "state", json!(true)),
        ("system.gestures", "state", json!(false)),
        ("system.microphone", "mode", json!("original")),
    ] {
        call(&manager, id, json!({ name: value })).await.unwrap();
        assert_eq!(call(&manager, id, json!({})).await.unwrap(), value, "{id}");
    }
    // A value set by hand switches the automatic off, and the reset switches it on.
    assert_eq!(
        call(&manager, "exposure.auto", json!({})).await.unwrap(),
        json!(false)
    );
    call(&manager, "picture.reset", json!({})).await.unwrap();
    assert_eq!(
        call(&manager, "exposure.auto", json!({})).await.unwrap(),
        json!(true)
    );
    assert_eq!(
        call(&manager, "picture.brightness", json!({})).await.unwrap(),
        json!(128)
    );
    call(&manager, "focus.point", json!({"x": 25, "y": 75}))
        .await
        .unwrap();
    assert_eq!(
        call(&manager, "focus.subject", json!({})).await.unwrap(),
        json!("point")
    );
}
