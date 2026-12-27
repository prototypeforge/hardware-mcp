//! Inexpensive 8-channel logic analyzers with a Cypress FX2LP, on USB, through a whole session.

mod common;
use common::*;
use hwmcp_devices::parse_address;

#[test]
fn addresses() {
    for url in ["fx2logic://", "fx2logic://ABC123"] {
        assert_eq!(parse_address(url).unwrap().to_string(), url);
    }
    assert!(parse_address("fx2logic://a/b").is_err());
}

#[tokio::test]
async fn fx2logic_captures_triggers_and_decodes() {
    let manager = manager();
    let info = manager.connect("sim://fx2logic", Some("la")).await.unwrap();
    assert_eq!(info.driver, "cypress.fx2_logic8");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("la", command, &args(arguments)).await }
    };
    let parsed = |reply| -> Value { serde_json::from_str(&text(reply)).unwrap() };

    let none = instrument_error(call("edges.stats", json!({"channel": 0})).await);
    assert!(none.contains("no capture yet"), "{none}");
    assert!((manager.measure("la", "frequency").await.unwrap().value.unwrap() - 1000.0).abs() < 0.1);
    assert!((manager.measure("la", "duty_cycle").await.unwrap().value.unwrap() - 25.0).abs() < 0.1);
    let levels = parsed(call("inputs.read", json!({})).await);
    assert_eq!(levels[0], "moving");

    call("rate.digital", json!({"rate": "24MHz"})).await.unwrap();
    let capture = parsed(call("capture.timed", json!({"seconds": "10ms"})).await);
    assert_eq!(capture["samples"], 240_000);
    let first = parsed(call("edges.stats", json!({"channel": 0})).await);
    assert_eq!(first["shortest_high_s"], 0.00025);

    let page = |mut lines: Value| {
        lines["from"] = json!(0);
        lines["count"] = json!(100);
        lines
    };
    let column = |table: &Value, n: usize| -> Vec<Value> {
        table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[n].clone())
            .collect()
    };
    let serial = page(json!({"channel": 1, "baud": 115200, "bits": 8, "parity": "NONE", "inverted": false}));
    let table = parsed(call("decode.serial", serial).await);
    assert_eq!(column(&table, 1), [json!("0x48"), json!("0x69")]);
    assert_eq!(column(&table, 2), [Value::Null, Value::Null]);
    let table = parsed(call("decode.i2c", page(json!({"sda": 2, "scl": 3}))).await);
    let kinds: Vec<Value> = ["start", "address", "data", "data", "stop"]
        .map(|k| json!(k))
        .to_vec();
    assert_eq!(column(&table, 1), kinds);
    assert_eq!(
        column(&table, 2)[1..4],
        [json!("0x50"), json!("0x10"), json!("0x42")]
    );
    assert_eq!(column(&table, 4)[1..4], [json!(true), json!(true), json!(false)]);
    let spi = page(json!({"clock": 4, "mosi": 5, "miso": 6, "enable": 7, "mode": 0, "bits": 8}));
    let table = parsed(call("decode.spi", spi).await);
    assert_eq!(column(&table, 2)[1..3], [json!("0x9F"), json!("0x00")]);
    assert_eq!(column(&table, 3)[1..3], [json!("0x00"), json!("0xEF")]);

    let shared = instrument_error(call("decode.i2c", page(json!({"sda": 2, "scl": 2}))).await);
    assert!(shared.contains("its own channel"), "{shared}");

    // Chip select falls 5 ms into the frame.
    let edge = json!({"edge": "FALLING", "channel": 7, "before": "1ms", "after": "1ms", "wait": "1s"});
    let capture = parsed(call("capture.on_edge", edge).await);
    assert_eq!(
        (&capture["from_s"], &capture["to_s"]),
        (&json!(-0.001), &json!(0.001))
    );
    let list = parsed(call("edges.list", json!({"channel": 7, "from": 0, "count": 1})).await);
    assert_eq!(list["time_s_and_level"][0], json!([0.0, 0]));
    let pulse = json!({"level": "HIGH", "channel": 0, "min": "1ms", "max": "2ms", "before": 0, "after": "1ms", "wait": "20ms"});
    let never = instrument_error(call("capture.on_pulse", pulse).await);
    assert!(never.contains("did not come"), "{never}");
    manager.disconnect("la").await.unwrap();
}
