//! One channel of an FTDI FT4232H, through FTDI's Windows driver, through a whole session.

mod common;
use common::*;
use hwmcp_devices::{ft4232h, parse_address, Adapter};

#[test]
fn addresses() {
    for url in ["ft4232h://A", "ft4232h://D?serial=FT4ABC12"] {
        assert_eq!(parse_address(url).unwrap().to_string(), url);
    }
    assert_eq!(parse_address("ft4232h://b").unwrap().to_string(), "ft4232h://B");
    for bad in ["", "E", "AB", "A?serial=", "A?serial=a&b", "COM16"] {
        assert!(parse_address(&format!("ft4232h://{bad}")).is_err(), "{bad}");
    }
    assert_eq!(ft4232h::ADAPTER.usb_address(None), "ft4232h://A");
    let address = ft4232h::ADAPTER.usb_address(Some("FT4ABC12"));
    assert_eq!(address, "ft4232h://A?serial=FT4ABC12");
}

#[tokio::test]
async fn ft4232h_talks_i2c_spi_and_jtag_and_needs_the_actuate_policy() {
    let manager = manager();
    let info = manager.connect("sim://ft4232h", Some("ft")).await.unwrap();
    assert_eq!(info.driver, "ftdi.ft4232h");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("ft", command, &args(arguments)).await }
    };
    // Before i2c.begin the reason is given, not a timeout.
    let early = instrument_error(call("i2c.scan", json!({})).await);
    assert!(early.contains("i2c.begin"), "{early}");
    call("i2c.begin", json!({"speed": 400})).await.unwrap();
    assert_eq!(text(call("i2c.scan", json!({})).await), "[80]");
    call("i2c.write", json!({"address": 80, "data": "10 AB"}))
        .await
        .unwrap();
    let read: Value = serde_json::from_str(&text(
        call("i2c.read", json!({"address": 80, "register": 16, "count": 2})).await,
    ))
    .unwrap();
    assert_eq!(read["hex"], "AB11");
    call("spi.begin", json!({"speed": 1000, "mode": "0"}))
        .await
        .unwrap();
    assert!(text(call("spi.transfer", json!({"data": "9F 00"})).await).contains("9F00"));
    call("jtag.begin", json!({"speed": 1000})).await.unwrap();
    assert!(text(call("jtag.scan", json!({})).await).contains("0x12345A5B"));
    manager.disconnect("ft").await.unwrap();

    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://ft4232h", Some("ft")).await.unwrap();
    manager.invoke("ft", "status.channel", &Map::new()).await.unwrap();
    assert!(matches!(
        manager
            .invoke("ft", "i2c.begin", &args(json!({"speed": 100})))
            .await,
        Err(Error::PolicyDenied(_))
    ));
}
