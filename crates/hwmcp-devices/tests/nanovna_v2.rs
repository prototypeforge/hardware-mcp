//! The NanoVNA V2 family through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    let address = parse_address("nanovna2:///dev/ttyACM0").unwrap();
    assert_eq!(address.to_string(), "nanovna2:///dev/ttyACM0?baud=115200");
    assert_eq!(address.port_path(), Some("/dev/ttyACM0"));
    let slower = parse_address("nanovna2://com3?baud=9600").unwrap();
    assert_eq!(slower.to_string(), "nanovna2://COM3?baud=9600");
    for bad in ["", "./ttyACM0", "COM3?unit=2", "COM3?baud=fast"] {
        assert!(parse_address(&format!("nanovna2://{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_v2_family_analyzer_sweeps_over_its_binary_protocol() {
    let manager = manager();
    let info = manager.connect("sim://vna2", None).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.identity.model.as_str()),
        ("sim.vna2", "variant 83 rev 1")
    );
    assert_eq!(info.identity.firmware, "0.1");
    assert!(info.can_sweep);
    let alias = info.alias;

    // More points than one FIFO read can carry.
    let sweep = manager.sweep(&alias, 50e6, 150e6, Some(401)).await.unwrap();
    assert_eq!(sweep.frequencies.len(), 401);
    assert_eq!((sweep.frequencies[0], sweep.frequencies[400]), (50e6, 150e6));
    assert!(sweep.frequencies.windows(2).all(|pair| pair[0] < pair[1]));
    let stats = sweep.stats();
    // The same band-pass filter as the shell analyzer measures.
    assert_eq!((stats[0].name.as_str(), stats[0].min_db_at_hz), ("S11", 100e6));
    assert!(stats[0].min_db < -60.0, "{stats:?}");
    assert_eq!((stats[1].name.as_str(), stats[1].max_db_at_hz), ("S21", 100e6));
    assert!(
        stats[1].max_db.abs() < 0.01 && stats[1].min_db < -15.0,
        "{stats:?}"
    );

    // The device was told what to sweep, and got its screen back afterwards.
    let get = |command: &'static str| {
        let (manager, alias) = (&manager, alias.clone());
        async move {
            manager
                .invoke(&alias, command, &Map::new())
                .await
                .unwrap()
                .value
                .unwrap()
        }
    };
    assert_eq!(get("sweep.start").await, json!(50_000_000));
    assert_eq!(get("sweep.step").await, json!(250_000));
    assert_eq!(get("sweep.points").await, json!(401));
    assert_eq!(get("display.mode").await, json!(2));
    assert_eq!(get("system.battery").await, json!(4100));
    assert_eq!(get("system.version").await, json!("0.1"));

    // Limits are checked before anything is sent.
    for (start, stop, points) in [(1e3, 2e6, None), (1e6, 7e9, None), (1e6, 2e6, Some(1025))] {
        let refused = manager.sweep(&alias, start, stop, points).await;
        assert!(
            matches!(refused, Err(Error::Unsupported(_))),
            "{start} {stop}: {refused:?}"
        );
    }
    // Raw access speaks the adapter's dialect, and its complaints are instrument errors.
    assert_eq!(
        manager.raw(&alias, "MODEL?").await.unwrap().unwrap(),
        "variant 83 rev 1"
    );
    let unknown = instrument_error(manager.raw(&alias, "scan? 1 2 3").await);
    assert!(unknown.contains("-113"), "{unknown}");
}

#[tokio::test]
async fn a_v2_session_is_recorded_and_replayed() {
    let dir = scratch("vna2");
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open())).with_recording(&dir);
    let alias = manager.connect("sim://vna2", None).await.unwrap().alias;
    manager.sweep(&alias, 90e6, 110e6, Some(5)).await.unwrap();
    manager
        .invoke(&alias, "display.release", &Map::new())
        .await
        .unwrap();
    manager.disconnect(&alias).await.unwrap();

    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# driver: sim.vna2\n"), "{text}");
    assert!(text.contains("> SWEEP? 90000000 110000000 5\n"), "{text}");
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!((report.driver.as_str(), report.operations), ("sim.vna2", 2));
    assert_eq!(report.differences, Vec::<String>::new(), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_real_v2_or_litevna_gets_the_v2_driver_and_a_classic_nanovna_does_not() {
    use hwmcp_core::Identity;
    let registry = Registry::builtin().unwrap();
    let claims = |driver: &str, model: &str| {
        registry.get(driver).unwrap().matches(&Identity {
            manufacturer: "NanoVNA".into(),
            model: model.into(),
            serial: String::new(),
            firmware: "2.2".into(),
        })
    };
    assert!(claims("nanovna.v2", "V2 rev 2"));
    assert!(claims("nanovna.v2", "V2 rev 4"));
    assert!(!claims("nanovna.v2", "NanoVNA"));
    assert!(!claims("nanovna.v2", "variant 83 rev 1"));
    assert!(!claims("nanovna.nanovna", "V2 rev 2"));
    assert!(claims("nanovna.nanovna", "NanoVNA"));
    assert_eq!(
        registry
            .speaking(hwmcp_driver::Protocol::Device("nanovna_v2"))
            .len(),
        2
    );
}
