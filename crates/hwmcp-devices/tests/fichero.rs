//! The Fichero D11s through a whole session.

mod common;
use common::*;

use hwmcp_session::Label;

fn label(text: &str, qr: Option<&str>) -> Label {
    Label {
        text: text.into(),
        qr: qr.map(String::from),
    }
}

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for path in ["COM7", "/dev/rfcomm0", "/dev/cu.FICHERO_5836"] {
        let url = format!("fichero://{path}");
        let address = parse_address(&url).unwrap();
        assert_eq!(address.to_string(), url);
        assert_eq!(address.port_path(), Some(path));
    }
    for bad in ["", "COM0", "COM3?baud=9600", "AA:BB:CC:DD:EE:FF"] {
        assert!(parse_address(&format!("fichero://{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn fichero_identifies_reports_and_takes_its_settings() {
    let manager = manager();
    let info = manager.connect("sim://d11s", Some("labels")).await.unwrap();
    assert_eq!(info.driver, "fichero.d11s");
    assert_eq!(
        (info.identity.manufacturer.as_str(), info.identity.model.as_str()),
        ("Fichero", "D11s")
    );
    assert_eq!(info.identity.firmware, "2.4.6");
    assert!(info.can_print_labels && !info.can_screenshot);
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("labels", command, &args(arguments)).await }
    };
    assert_eq!(text(call("status.state", json!({})).await), "ready");
    let battery = call("status.battery", json!({})).await.unwrap().value;
    assert_eq!(battery, Some(json!(86)));
    assert_eq!(text(call("print.density", json!({})).await), "medium");
    call("print.density", json!({"level": "dark"})).await.unwrap();
    assert_eq!(text(call("print.density", json!({})).await), "dark");
    call("print.paper", json!({"kind": "cont"})).await.unwrap();
    assert_eq!(text(call("print.paper", json!({})).await), "cont");
    call("system.shutdown_time", json!({"minutes": 45}))
        .await
        .unwrap();
    let minutes = call("system.shutdown_time", json!({})).await.unwrap().value;
    assert_eq!(minutes, Some(json!(45)));
    for (command, bad) in [
        ("system.shutdown_time", json!({"minutes": 0})),
        ("print.density", json!({"level": "black"})),
        ("label.print_rows", json!({"rows": "00"})),
    ] {
        assert!(call(command, bad.clone()).await.is_err(), "{command} {bad}");
    }
    // Rows that are not whole are refused by the adapter before anything is sent.
    let ragged = call("label.print_rows", json!({"rows": "00".repeat(13)})).await;
    assert!(ragged.unwrap_err().to_string().contains("rows of 12 bytes"));
    assert!(manager.raw("labels", "MODEL?").await.is_err());
    manager.disconnect("labels").await.unwrap();
}

#[tokio::test]
async fn fichero_prints_labels_drawn_to_its_tape() {
    let manager = manager();
    manager.connect("sim://d11s", Some("labels")).await.unwrap();
    let both = label("PSU-07\n5 V 3 A", Some("https://example.com/i/7"));
    // A preview is 30 mm of 12 mm tape at 8 dots a millimetre, and sends nothing.
    let preview = manager.draw_label("labels", &both, None).await.unwrap();
    assert_eq!((preview.image.width(), preview.image.height()), (240, 96));
    assert_eq!((preview.length_mm, preview.width_mm, preview.copies), (30, 12, 0));
    let printed = manager
        .print_label("labels", &both, None, Some(2), None)
        .await
        .unwrap();
    assert_eq!(printed.copies, 2);
    assert_eq!(
        printed.image, preview.image,
        "what is printed is what was previewed"
    );
    let long = manager
        .print_label("labels", &label("Rack 3 patch panel", None), Some(60), None, None)
        .await
        .unwrap();
    assert_eq!((long.image.width(), long.copies), (480, 1));
    for (what, length, copies, expected) in [
        (label("", None), None, None, "needs text"),
        (label("x", None), Some(9), None, "10 to 100 mm"),
        (label("x", None), Some(101), None, "10 to 100 mm"),
        (label("x", None), None, Some(0), "1 to 10 copies"),
        (label("x", None), None, Some(11), "1 to 10 copies"),
        (
            label("much too much text for a label this small", None),
            Some(20),
            None,
            "does not fit",
        ),
    ] {
        let refused = manager.print_label("labels", &what, length, copies, None).await;
        let why = refused.unwrap_err().to_string();
        assert!(why.contains(expected), "{why}");
    }
}

#[tokio::test]
async fn printing_is_held_back_by_the_policy_and_a_preview_is_not() {
    let closed = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    closed.connect("sim://d11s", Some("labels")).await.unwrap();
    let what = label("Fragile", None);
    closed.draw_label("labels", &what, None).await.unwrap();
    let denied = closed.print_label("labels", &what, None, None, None).await;
    let why = denied.unwrap_err().to_string();
    assert!(why.contains("printing uses up labels"), "{why}");
    assert!(why.contains("--allow-actuate=confirm"), "{why}");
    // The same holds for the commands behind it, and reading stays possible.
    for command in ["label.feed", "label.print_rows"] {
        let arguments = if command == "label.feed" {
            json!({})
        } else {
            json!({"rows": "00".repeat(12)})
        };
        let denied = closed.invoke("labels", command, &args(arguments)).await;
        assert!(matches!(denied, Err(Error::PolicyDenied(_))), "{command}");
    }
    assert_eq!(
        text(closed.invoke("labels", "status.state", &args(json!({}))).await),
        "ready"
    );
    // Where the policy asks, a client that cannot ask gets nothing printed.
    let asking = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::Deny, ActuatePolicy::Confirm)),
    );
    asking.connect("sim://d11s", Some("labels")).await.unwrap();
    let unasked = asking.print_label("labels", &what, None, None, None).await;
    assert!(unasked.unwrap_err().to_string().contains("confirmation"));
    // A device that is not a printer says so.
    let other = manager();
    other.connect("sim://dmm", Some("dmm")).await.unwrap();
    let refused = other.draw_label("dmm", &what, None).await.unwrap_err();
    assert!(refused.to_string().contains("cannot print labels"), "{refused}");
}
