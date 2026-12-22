//! The Bus Pirate 5 through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for path in ["COM12", "/dev/ttyACM1", "/dev/cu.usbmodem123"] {
        let url = format!("bpio2://{path}");
        let address = parse_address(&url).unwrap();
        assert_eq!(address.to_string(), url);
        assert_eq!(address.port_path(), Some(path));
    }
    for bad in [
        "",
        "COM0",
        "COM1?baud=0",
        "host:123",
        "/dev/../etc",
        "/dev/",
        "COM2#x",
    ] {
        assert!(parse_address(&format!("bpio2://{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn bp5_serializes_queries_and_refuses_raw_even_with_open_policy() {
    let manager = manager();
    let (a, b) = tokio::join!(
        manager.connect("sim://bp5", Some("one")),
        manager.connect("sim://bp5", Some("two"))
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let info = a.or(b).unwrap();
    assert_eq!(info.driver, "buspirate.5");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let alias = &info.alias;
    for command in ["DEVICE?", "CONFIG", "*RST", "DATA?"] {
        assert!(matches!(
            manager.raw(alias, command).await,
            Err(Error::PolicyDenied(_))
        ));
    }
    let empty = Map::new();
    assert!(manager.invoke(alias, "power.voltage", &empty).await.is_err());
    assert!(manager
        .invoke(alias, "status.power", &args(json!({"enable":true})))
        .await
        .is_err());
    let (pins, power) = tokio::join!(
        manager.invoke(alias, "status.pins", &empty),
        manager.invoke(alias, "status.power", &empty)
    );
    assert!(pins.unwrap().value.unwrap().as_str().unwrap().contains("adc_mv"));
    assert!(power
        .unwrap()
        .value
        .unwrap()
        .as_str()
        .unwrap()
        .contains("measured_mv"));
    manager.disconnect(alias).await.unwrap();
    manager.connect("sim://bp5", Some("again")).await.unwrap();
}

#[tokio::test]
async fn bp5_simulated_status_replays() {
    let dir = scratch("bp5");
    let manager = manager().with_recording(&dir);
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    manager.invoke("bp", "status.device", &Map::new()).await.unwrap();
    manager.disconnect("bp").await.unwrap();
    let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("SIMULATED"));
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!(report.operations, 1);
    assert!(report.differences.is_empty(), "{report:?}");
}

#[tokio::test]
async fn bp5_scans_and_reads_the_simulated_vl53l0x() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let empty = Map::new();
    // Not in I2C mode yet: refused by the adapter before any bus traffic.
    assert!(matches!(
        manager.invoke("bp", "i2c.scan", &empty).await,
        Err(Error::Instrument(_))
    ));
    manager
        .invoke("bp", "i2c.begin", &args(json!({"speed": 100})))
        .await
        .unwrap();
    // Unpowered, nothing pulls the lines up: an error, not a bus full of devices.
    let unpowered = manager.invoke("bp", "i2c.scan", &empty).await;
    assert!(
        matches!(&unpowered, Err(Error::Instrument(e)) if e[0].message.contains("the supply is off")),
        "{unpowered:?}"
    );
    manager.invoke("bp", "power.enable", &empty).await.unwrap();
    assert_eq!(text(manager.invoke("bp", "i2c.scan", &empty).await), "[41]");
    let id: Value = serde_json::from_str(&text(
        manager
            .invoke(
                "bp",
                "i2c.read",
                &args(json!({"address": 41, "register": 192, "count": 3})),
            )
            .await,
    ))
    .unwrap();
    assert_eq!(id["hex"], "EEAA10");
    assert_eq!(id["data"], json!([238, 170, 16]));
    // A missing device is the instrument's error; the link survives it.
    let missing = manager
        .invoke(
            "bp",
            "i2c.read",
            &args(json!({"address": 48, "register": 0, "count": 1})),
        )
        .await;
    assert!(
        matches!(&missing, Err(Error::Instrument(e)) if e[0].message.contains("0x30")),
        "{missing:?}"
    );
    for bad in [
        json!({"address": 7, "register": 0, "count": 1}),
        json!({"address": 41, "register": 0, "count": 513}),
    ] {
        assert!(manager.invoke("bp", "i2c.read", &args(bad)).await.is_err());
    }
    assert!(manager
        .invoke("bp", "i2c.begin", &args(json!({"speed": 1001})))
        .await
        .is_err());
    // Ranging needs the start sequence first.
    assert!(matches!(
        manager.invoke("bp", "ranging.distance", &empty).await,
        Err(Error::Instrument(_))
    ));
    manager.invoke("bp", "ranging.start", &empty).await.unwrap();
    for _ in 0..3 {
        let sample: Value =
            serde_json::from_str(&text(manager.invoke("bp", "ranging.distance", &empty).await)).unwrap();
        assert_eq!(sample["distance_mm"], hwmcp_devices::buspirate5::sim::DISTANCE_MM);
        assert_eq!(sample["valid"], true);
    }
    manager.invoke("bp", "ranging.stop", &empty).await.unwrap();
    manager
        .invoke("bp", "pullups.set", &args(json!({"state": true})))
        .await
        .unwrap();
    manager.invoke("bp", "system.safe_state", &empty).await.unwrap();
    let status: Value =
        serde_json::from_str(&text(manager.invoke("bp", "status.device", &empty).await)).unwrap();
    assert_eq!(status["mode"], "HiZ");
    assert_eq!(status["power"]["enabled"], false);
    assert_eq!(status["pins"]["pullups"], false);
}

#[tokio::test]
async fn bp5_offers_its_supply_and_pins_to_the_virtual_bench() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let offered: Vec<String> = manager
        .dashboard("bp")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    let mut expected: Vec<String> = [
        "measure:voltage_dc",
        "measure:current_dc",
        "command:power.enabled",
    ]
    .map(String::from)
    .to_vec();
    expected.extend((0..8).map(|n| format!("command:pins.io{n}_voltage")));
    assert_eq!(offered, expected);
    let watch = |id: &'static str| {
        let manager = &manager;
        async move { manager.watch("bp", id, None).await.unwrap() }
    };
    assert_eq!(watch("command:power.enabled").await.value, json!(false));
    for (command, arguments) in [
        ("power.set", json!({"voltage": 1.8, "current": 0.02})),
        ("pins.output", json!({"pin": 2, "high": true})),
        ("pins.output", json!({"pin": 3, "high": false})),
    ] {
        manager.invoke("bp", command, &args(arguments)).await.unwrap();
    }
    assert_eq!(watch("command:power.enabled").await.value, json!(true));
    for (id, value, unit) in [
        ("measure:voltage_dc", 1.8, "V"),
        ("measure:current_dc", 0.005, "A"),
        ("command:pins.io2_voltage", 1.8, "V"),
        ("command:pins.io3_voltage", 0.0, "V"),
    ] {
        let seen = watch(id).await;
        assert_eq!(
            (seen.value.as_f64(), seen.unit.as_str()),
            (Some(value), unit),
            "{id}"
        );
    }
}

#[tokio::test]
async fn bp5_general_commands_reach_any_register_and_pin() {
    let manager = manager();
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("bp", command, &args(arguments)).await }
    };
    let status =
        || async { serde_json::from_str::<Value>(&text(call("status.device", json!({})).await)).unwrap() };
    call("power.set", json!({"voltage": "2.8V", "current": "100mA"}))
        .await
        .unwrap();
    call("pins.output", json!({"pin": 2, "high": true}))
        .await
        .unwrap();
    call("pins.output", json!({"pin": 3, "high": false}))
        .await
        .unwrap();
    let now = status().await;
    assert_eq!(now["power"]["set_mv"], 2800);
    assert_eq!(now["power"]["set_ma"], 100);
    assert_eq!(now["pins"]["direction_mask"], 0b1100);
    assert_eq!(now["pins"]["value_mask"], 0b0100);
    assert_eq!(now["pins"]["adc_mv"][3], 0);

    // I2C mode is refused while one of its pins is an output, and then owns them.
    call("pins.output", json!({"pin": 0, "high": true}))
        .await
        .unwrap();
    assert!(call("i2c.begin", json!({"speed": 400})).await.is_err());
    call("pins.input", json!({"pin": 0})).await.unwrap();
    call("i2c.begin", json!({"speed": 400})).await.unwrap();
    assert!(call("pins.output", json!({"pin": 1, "high": true}))
        .await
        .is_err());
    call("pins.input", json!({"pin": 2})).await.unwrap();

    // Write two registers, then read them back in each of the three ways.
    call("i2c.write", json!({"address": 41, "data": "40 12 34"}))
        .await
        .unwrap();
    let read = |reply: String| serde_json::from_str::<Value>(&reply).unwrap()["hex"].clone();
    let register = json!({"address": 41, "register": 0x40, "count": 2});
    assert_eq!(read(text(call("i2c.read", register).await)), "1234");
    let transfer = json!({"address": 41, "write": "40", "count": 1});
    assert_eq!(read(text(call("i2c.transfer", transfer).await)), "12");
    let receive = json!({"address": 41, "count": 1});
    assert_eq!(read(text(call("i2c.receive", receive).await)), "34");
    let missing = call("i2c.write", json!({"address": 48, "data": "00 01"})).await;
    assert!(
        matches!(&missing, Err(Error::Instrument(e)) if e[0].message.contains("0x30")),
        "{missing:?}"
    );

    for (command, bad) in [
        ("power.set", json!({"voltage": 5.1, "current": 0.1})),
        ("power.set", json!({"voltage": 3.3, "current": 0})),
        ("pins.output", json!({"pin": 8, "high": true})),
        ("i2c.write", json!({"address": 41, "data": "4"})),
        ("i2c.write", json!({"address": 41, "data": "00".repeat(512)})),
    ] {
        assert!(call(command, bad).await.is_err(), "{command}");
    }
    call("power.off", json!({})).await.unwrap();
    assert_eq!(status().await["power"]["enabled"], false);
    call("system.safe_state", json!({})).await.unwrap();
    assert_eq!(status().await["pins"]["direction_mask"], 0);
}

/// Notes whether it was shut down, like an adapter that switches a supply off.
struct Supply {
    inner: Box<dyn hwmcp_transport::Transport>,
    off: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl hwmcp_transport::Transport for Supply {
    async fn write_message(&mut self, message: &[u8]) -> hwmcp_core::Result<()> {
        self.inner.write_message(message).await
    }
    async fn read_message(&mut self, timeout: std::time::Duration) -> hwmcp_core::Result<Vec<u8>> {
        self.inner.read_message(timeout).await
    }
    async fn read_block(&mut self, timeout: std::time::Duration) -> hwmcp_core::Result<Vec<u8>> {
        self.inner.read_block(timeout).await
    }
    async fn shut_down(&mut self) -> hwmcp_core::Result<()> {
        self.off.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.shut_down().await?;
        Err(Error::Transport("its supply may still be on".into()))
    }
}

#[tokio::test]
async fn bp5_is_shut_down_on_disconnect_even_when_recorded() {
    let off = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let manager = manager().with_recording(&scratch("bp5-off"));
    for alias in ["one", "two"] {
        let link = hwmcp_devices::buspirate5::facade::Link::from(hwmcp_devices::buspirate5::sim::connect());
        let facade =
            hwmcp_devices::buspirate5::facade::Facade::connect(link, std::time::Duration::from_secs(1))
                .await
                .unwrap();
        let supply = Supply {
            inner: Box::new(facade),
            off: off.clone(),
        };
        manager
            .connect_transport_as(
                &format!("bpio2://{alias}"),
                Box::new(supply),
                Some(alias),
                "buspirate.5",
            )
            .await
            .unwrap();
        manager.invoke(alias, "power.enable", &Map::new()).await.unwrap();
    }
    // The failure is reported, and the session is gone all the same.
    let failed = manager.disconnect("one").await.unwrap_err().to_string();
    assert!(failed.contains("may still be on"), "{failed}");
    assert_eq!(off.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(manager.devices().await.len(), 1);
    let failed = manager.disconnect_all().await;
    assert_eq!(failed.len(), 1);
    assert_eq!(off.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(manager.devices().await.is_empty());
}

#[tokio::test]
async fn bp5_bus_and_power_commands_need_the_actuate_policy() {
    let manager = SessionManager::new(
        Registry::builtin().unwrap(),
        lab(Policy::new(RawPolicy::All, ActuatePolicy::Deny)),
    );
    manager.connect("sim://bp5", Some("bp")).await.unwrap();
    let empty = Map::new();
    for (command, arguments) in [
        ("power.enable", json!({})),
        ("power.set", json!({"voltage": 1.8, "current": 0.1})),
        ("power.off", json!({})),
        ("pins.output", json!({"pin": 2, "high": true})),
        ("pins.input", json!({"pin": 2})),
        ("i2c.write", json!({"address": 41, "data": "00"})),
        ("i2c.transfer", json!({"address": 41, "write": "00", "count": 1})),
        ("i2c.receive", json!({"address": 41, "count": 1})),
        ("pullups.set", json!({"state": true})),
        ("i2c.begin", json!({"speed": 100})),
        ("i2c.scan", json!({})),
        ("i2c.read", json!({"address": 41, "register": 192, "count": 1})),
        ("ranging.start", json!({})),
        ("ranging.distance", json!({})),
        ("ranging.stop", json!({})),
        ("system.safe_state", json!({})),
    ] {
        assert!(
            matches!(
                manager.invoke("bp", command, &args(arguments)).await,
                Err(Error::PolicyDenied(_))
            ),
            "{command}"
        );
    }
    assert!(manager.invoke("bp", "status.device", &empty).await.is_ok());
}
