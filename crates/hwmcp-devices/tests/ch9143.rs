//! WCH CH9143 bridge between USB, a UART and Bluetooth Low Energy, on its USB serial port, through a whole session.

mod common;
use common::*;
use hwmcp_devices::{ch9143, parse_address, Adapter};

#[test]
fn addresses() {
    assert_eq!(
        parse_address("ch9143://COM21").unwrap().to_string(),
        "ch9143://COM21?baud=115200"
    );
    let slow = parse_address("ch9143:///dev/ttyACM0?baud=9600").unwrap();
    assert_eq!(slow.to_string(), "ch9143:///dev/ttyACM0?baud=9600");
    assert_eq!(slow.port_path(), Some("/dev/ttyACM0"));
    let suggestion = ch9143::ADAPTER.serial_port(0x1a86, 0x55d6, "COM21").unwrap();
    assert_eq!(suggestion.address, "ch9143://COM21");
    assert!(suggestion.note.contains("BLE"));
}

#[tokio::test]
async fn ch9143_carries_data_and_takes_settings() {
    let manager = manager();
    let info = manager.connect("sim://ch9143", Some("ble")).await.unwrap();
    assert_eq!(info.driver, "wch.ch9143");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("ble", command, &args(arguments)).await }
    };
    call("data.write", json!({"data": "68 69"})).await.unwrap();
    assert!(text(call("data.read", json!({"count": 2, "wait_ms": 500})).await).contains("\"hi\""));
    let early = instrument_error(call("at.info", json!({})).await);
    assert!(early.contains("at.test"), "{early}");
    assert_eq!(text(call("at.test", json!({})).await), "on");
    call("at.set_power", json!({"dbm": "-14"})).await.unwrap();
    assert!(text(call("at.info", json!({})).await).contains("\"power_dbm\":-14"));
    manager.disconnect("ble").await.unwrap();
}
