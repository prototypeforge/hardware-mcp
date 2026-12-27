//! Robotell USB-CAN adapter, on its USB serial port, through a whole session.

mod common;
use common::*;
use hwmcp_devices::parse_address;

#[test]
fn addresses() {
    let address = parse_address("robotell://COM20").unwrap();
    assert_eq!(address.to_string(), "robotell://COM20?baud=115200");
    assert_eq!(address.port_path(), Some("COM20"));
}

#[tokio::test]
async fn robotell_sends_and_receives_frames() {
    let manager = manager();
    let info = manager.connect("sim://robotell", Some("can")).await.unwrap();
    assert_eq!(info.driver, "robotell.usb_can");
    assert_eq!(info.identity.serial, hwmcp_devices::robotell::sim::SERIAL);
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("can", command, &args(arguments)).await }
    };
    call(
        "filter.set",
        json!({"filter": 0, "format": "std", "id": 2024, "mask": 2047}),
    )
    .await
    .unwrap();
    call("can.clear", json!({})).await.unwrap();
    call(
        "can.send",
        json!({"format": "std", "id": 2016, "data": "02 01 0C"}),
    )
    .await
    .unwrap();
    let got: Value = serde_json::from_str(&text(
        call("can.receive", json!({"count": 1, "wait_ms": 1000})).await,
    ))
    .unwrap();
    assert_eq!(
        (&got["frames"][0]["id"], &got["frames"][0]["data"]),
        (&json!(2024), &json!("02010C"))
    );
    call("filter.all", json!({})).await.unwrap();
    call("can.set_bitrate", json!({"bitrate": "250000"}))
        .await
        .unwrap();
    assert!(text(call("status.adapter", json!({})).await).contains("250000"));
    manager.disconnect("can").await.unwrap();
}
