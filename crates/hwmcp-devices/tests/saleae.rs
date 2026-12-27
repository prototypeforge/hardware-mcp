//! Saleae logic analyzers through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for (text, usual_port) in [
        ("saleae://", true),
        ("saleae://F4241", true),
        ("saleae://F4241?port=10500", false),
        ("saleae://?port=10500", false),
    ] {
        let address = parse_address(text).unwrap();
        assert_eq!(address.to_string(), text);
        // Another port than Logic 2's needs the operator's word.
        assert_eq!(address.host().is_none(), usual_port, "{text}");
    }
    assert_eq!(
        parse_address("saleae://F4241?port=10430").unwrap().to_string(),
        "saleae://F4241"
    );
    for bad in ["a-b", "x?port=0", "x?host=1.2.3.4", "10.0.0.5"] {
        assert!(parse_address(&format!("saleae://{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn every_saleae_model_is_recognized_with_its_own_limits() {
    for (model, name, last_digital, last_analog) in [
        ("logic8", "Logic 8", 7, 7),
        ("logicpro8", "Logic Pro 8", 7, 7),
        ("logicpro16", "Logic Pro 16", 15, 15),
        ("logicmso", "Logic MSO", 19, 3),
    ] {
        let manager = manager();
        let info = manager
            .connect(&format!("sim://{model}"), Some("la"))
            .await
            .unwrap();
        assert_eq!(info.identity.model, name);
        for (kind, last) in [("digital", last_digital), ("analog", last_analog)] {
            let id = format!("channels.{kind}");
            ask(&manager, &id, json!({ "channels": format!("0,{last}") })).await;
            let why = refused(&manager, &id, json!({ "channels": format!("{}", last + 1) })).await;
            assert!(why.contains(&format!("0 to {last}")), "{why}");
        }
        let threshold = manager
            .invoke("la", "threshold", &args(json!({ "volts": 1.8 })))
            .await;
        assert_eq!(threshold.is_ok(), model != "logic8", "{model}");
        assert!(manager.raw("la", "STATUS?").await.is_err());
    }
}

#[tokio::test]
async fn a_saleae_capture_is_made_read_and_decoded() {
    for model in ["logicpro16", "logicmso"] {
        let manager = manager();
        manager
            .connect(&format!("sim://{model}"), Some("la"))
            .await
            .unwrap();
        assert!(refused(&manager, "edges.stats", json!({ "channel": 0 }))
            .await
            .contains("no capture yet"));
        ask(&manager, "channels.analog", json!({ "channels": "0" })).await;
        let made = ask(&manager, "capture.timed", json!({ "seconds": "10ms" })).await;
        assert_eq!(made["running"], false);

        let stats = ask(&manager, "edges.stats", json!({ "channel": 1 })).await;
        assert!(
            (stats["frequency_hz"].as_f64().unwrap() - 2000.0).abs() < 1e-3,
            "{stats}"
        );
        assert!(
            (stats["duty_percent"].as_f64().unwrap() - 25.0).abs() < 1e-6,
            "{stats}"
        );
        assert_eq!(stats["rising_edges"], 20);
        let list = ask(
            &manager,
            "edges.list",
            json!({ "channel": 1, "from": 1, "count": 2 }),
        )
        .await;
        assert_eq!(list["total_edges"], 40);
        let edges = list["time_s_and_level"].as_array().unwrap();
        // The second edge falls, the third rises.
        assert_eq!(
            (edges.len(), &edges[0][1], &edges[1][1]),
            (2, &json!(0), &json!(1))
        );

        let data = json!({ "channel": 0, "start": 0, "stop": "5ms", "points": 100 });
        let wave = ask(&manager, "wave.data", data).await;
        let points = wave["time_s_and_volts"].as_array().unwrap();
        assert!((50..=100).contains(&points.len()), "{}", points.len());
        assert!((points[0][1].as_f64().unwrap() - 1.65).abs() < 1e-3);
        let stats = ask(&manager, "wave.stats", json!({ "channel": 0 })).await;
        assert!((stats["max_v"].as_f64().unwrap() - 2.65).abs() < 1e-2, "{stats}");

        let i2c = json!({ "sda": 0, "scl": 1, "from": 1, "count": 1 });
        let table = ask(&manager, "decode.i2c", i2c).await;
        assert_eq!(
            (&table["total_rows"], table["rows"].as_array().unwrap().len()),
            (&json!(3), 1)
        );
        assert_eq!(table["rows"][0][4], "0x19");
        let same = json!({ "sda": 1, "scl": 1, "from": 0, "count": 1 });
        assert!(refused(&manager, "decode.i2c", same)
            .await
            .contains("own channel"));

        // Measurements come from captures of their own, and leave this one.
        let hz = manager.measure("la", "frequency").await.unwrap().value.unwrap();
        assert!((hz - 1000.0).abs() < 1e-3, "{hz}");
        let volts = manager.measure("la", "voltage_dc").await.unwrap().value.unwrap();
        assert!((volts - 1.65).abs() < 1e-3, "{volts}");
        assert_eq!(
            ask(&manager, "edges.stats", json!({ "channel": 1 })).await["rising_edges"],
            20
        );

        // Started and stopped by hand: nothing is read or measured in between.
        ask(&manager, "capture.start", json!({})).await;
        assert!(refused(&manager, "edges.stats", json!({ "channel": 1 }))
            .await
            .contains("still running"));
        assert!(manager.measure("la", "frequency").await.is_err());
        assert!(refused(&manager, "capture.timed", json!({ "seconds": 1 }))
            .await
            .contains("is running"));
        ask(&manager, "capture.stop", json!({})).await;
        assert_eq!(
            ask(&manager, "edges.stats", json!({ "channel": 0 })).await["rising_edges"],
            500
        );
        manager.disconnect("la").await.unwrap();
    }
}

#[tokio::test]
async fn saleae_triggers_that_do_not_come_are_given_up_and_refusals_are_explained() {
    let manager = manager();
    manager.connect("sim://logicpro16", Some("la")).await.unwrap();
    let edge = |channel: u32| json!({ "edge": "rising", "channel": channel, "before": "1ms", "after": "10ms", "wait": "50ms" });
    ask(&manager, "capture.on_edge", edge(0)).await;
    assert!(refused(&manager, "capture.on_edge", edge(9))
        .await
        .contains("not recorded"));
    ask(&manager, "channels.digital", json!({ "channels": "0,9" })).await;
    let late = refused(&manager, "capture.on_edge", edge(9)).await;
    assert!(late.contains("did not come within 0.05 s"), "{late}");
    // The capture made before is still there.
    assert!(
        ask(&manager, "edges.stats", json!({ "channel": 0 })).await["rising_edges"]
            .as_u64()
            .unwrap()
            > 0
    );

    // The server's own words, valid values included, and longer than an error queue allows.
    ask(&manager, "rate.digital", json!({ "rate": 1234 })).await;
    let why = refused(&manager, "capture.timed", json!({ "seconds": 1 })).await;
    assert!(
        why.contains("1234 is not supported") && why.contains("25000000"),
        "{why}"
    );
}
