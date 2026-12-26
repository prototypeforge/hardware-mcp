//! The DYMO LabelManager through a whole session.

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
    for rest in ["", "0123456789AB"] {
        let url = format!("dymo://{rest}");
        assert_eq!(parse_address(&url).unwrap().to_string(), url);
    }
    for bad in ["/dev/usb/lp0", "host:9100", "a b", "0922:1006"] {
        assert!(parse_address(&format!("dymo://{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn labelmanager_identifies_reports_and_takes_its_tape() {
    let manager = manager();
    let info = manager.connect("sim://lm280", Some("dymo")).await.unwrap();
    assert_eq!(info.driver, "dymo.labelmanager");
    assert_eq!(
        (info.identity.manufacturer.as_str(), info.identity.model.as_str()),
        ("DYMO", "LabelManager 280")
    );
    assert!(info.can_print_labels);
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("dymo", command, &args(arguments)).await }
    };
    assert_eq!(text(call("status.state", json!({})).await), "ready");
    assert_eq!(text(call("print.tape", json!({})).await), "black_on_white");
    call("print.tape", json!({"kind": "white_on_black"}))
        .await
        .unwrap();
    assert_eq!(text(call("print.tape", json!({})).await), "white_on_black");
    call("label.feed", json!({"rows": 57})).await.unwrap();
    for (command, bad) in [
        ("print.tape", json!({"kind": "pink_on_green"})),
        ("label.feed", json!({"rows": 0})),
        ("label.feed", json!({"rows": 201})),
        ("label.print_rows", json!({"rows": "00"})),
    ] {
        assert!(call(command, bad.clone()).await.is_err(), "{command} {bad}");
    }
    let ragged = call("label.print_rows", json!({"rows": "00".repeat(9)})).await;
    assert!(ragged.unwrap_err().to_string().contains("rows of 8 bytes"));
    assert!(manager.raw("dymo", "STATUS?").await.is_err());
}

#[tokio::test]
async fn labelmanager_prints_labels_drawn_to_its_head() {
    let manager = manager();
    manager.connect("sim://lm280", Some("dymo")).await.unwrap();
    let both = label("HDMI 2", Some("INV-0042"));
    // 30 mm at 7 dots a millimetre, and the 64 dots of the head.
    let preview = manager.draw_label("dymo", &both, None).await.unwrap();
    assert_eq!((preview.image.width(), preview.image.height()), (210, 64));
    assert_eq!((preview.length_mm, preview.width_mm, preview.copies), (30, 9, 0));
    let printed = manager
        .print_label("dymo", &both, None, Some(2), None)
        .await
        .unwrap();
    assert_eq!((printed.copies, &printed.image), (2, &preview.image));
    let long = manager
        .print_label("dymo", &label("Server room, rack 3", None), Some(150), None, None)
        .await
        .unwrap();
    assert_eq!(long.image.width(), 1050);
    for (length, copies, expected) in [
        (Some(9), None, "10 to 150 mm"),
        (Some(151), None, "10 to 150 mm"),
        (None, Some(6), "1 to 5 copies"),
    ] {
        let refused = manager
            .print_label("dymo", &label("x", None), length, copies, None)
            .await;
        let why = refused.unwrap_err().to_string();
        assert!(why.contains(expected), "{why}");
    }
}

#[tokio::test]
async fn printing_and_feeding_are_held_back_by_the_policy() {
    let closed = SessionManager::new(Registry::builtin().unwrap(), lab(Policy::default()));
    closed.connect("sim://lm280", Some("dymo")).await.unwrap();
    let what = label("Fragile", None);
    closed.draw_label("dymo", &what, None).await.unwrap();
    let denied = closed.print_label("dymo", &what, None, None, None).await;
    assert!(denied
        .unwrap_err()
        .to_string()
        .contains("printing uses up labels"));
    for (command, arguments) in [
        ("label.feed", json!({"rows": 10})),
        ("label.print_rows", json!({"rows": "00".repeat(8)})),
    ] {
        let denied = closed.invoke("dymo", command, &args(arguments)).await;
        assert!(matches!(denied, Err(Error::PolicyDenied(_))), "{command}");
    }
    // Saying what tape is loaded changes nothing outside the session.
    closed
        .invoke("dymo", "print.tape", &args(json!({"kind": "black_on_yellow"})))
        .await
        .unwrap();
}
