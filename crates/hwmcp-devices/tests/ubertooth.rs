//! The Ubertooth through a whole session.

mod common;
use common::*;

#[test]
fn addresses() {
    use hwmcp_devices::parse_address;
    for text in ["ubertooth://", "ubertooth://0A1b"] {
        let address = parse_address(text).unwrap();
        assert_eq!(address.to_string(), text);
        assert!(address.host().is_none() && address.port_path().is_none());
    }
    assert!(parse_address("ubertooth://a/b").is_err());
}

#[tokio::test]
async fn an_ubertooth_scans_the_band_over_usb_requests() {
    let manager = manager();
    let info = manager.connect("sim://ubertooth", None).await.unwrap();
    assert_eq!(
        (info.driver.as_str(), info.identity.model.as_str()),
        ("sim.ubertooth", "board 83")
    );
    assert_eq!(info.identity.firmware, hwmcp_devices::ubertooth::sim::FIRMWARE);
    assert_eq!(info.identity.serial, "53494d0000000001deadbeef0000002a");
    assert!(info.can_scan_spectrum && !info.can_sweep);
    let alias = info.alias;

    // Nine passes: the advertiser is heard on three of them.
    let spectrum = manager.spectrum(&alias, 2.4e9, 2.483e9, Some(9)).await.unwrap();
    assert_eq!(spectrum.frequencies.len(), 84);
    assert_eq!(
        (spectrum.frequencies[0], spectrum.frequencies[83]),
        (2.4e9, 2.483e9)
    );
    let level = |trace: usize, mhz: usize| spectrum.traces[trace].dbm[mhz - 2400];
    assert_eq!(spectrum.traces[0].name, "peak");
    assert_eq!(spectrum.traces[1].name, "average");
    // The steady network reads the same in both traces: raw -4, minus the offset of 54.
    assert_eq!((level(0, 2437), level(1, 2437)), (-58.0, -58.0));
    // The advertiser: raw -16 on a third of the passes, the floor on the rest.
    assert_eq!(level(0, 2402), -70.0);
    assert!(
        level(1, 2402) < -80.0 && level(1, 2402) > -95.0,
        "{}",
        level(1, 2402)
    );
    assert!(level(0, 2460) <= -93.0);
    let peaks = spectrum.peaks(8, 6.0);
    assert_eq!(peaks[0].hz, 2.437e9);
    let found: Vec<f64> = peaks.iter().map(|p| p.hz).collect();
    // The advertiser stands out where it is alone; at 2426 MHz it sits on the
    // network's skirt, which is stronger, so no peak is claimed there.
    assert_eq!(found, [2.437e9, 2.402e9, 2.48e9]);

    // Settings work, and a scan resets them as the firmware does.
    let mut args = Map::new();
    args.insert("mhz".into(), json!(2402));
    manager.invoke(&alias, "radio.channel", &args).await.unwrap();
    let read = manager
        .invoke(&alias, "radio.channel", &Map::new())
        .await
        .unwrap();
    assert_eq!(read.value, Some(json!(2402)));
    manager.spectrum(&alias, 2.4e9, 2.41e9, Some(1)).await.unwrap();
    let read = manager
        .invoke(&alias, "radio.channel", &Map::new())
        .await
        .unwrap();
    assert_eq!(read.value, Some(json!(2441)));
    // The amplifier pin the firmware raises for a scan is down again afterwards.
    let amplifier = manager
        .invoke(&alias, "radio.amplifier_enabled", &Map::new())
        .await
        .unwrap();
    assert_eq!(amplifier.value, Some(json!(0)));

    // There is no way to reach a transmitting request, raw access included.
    for message in ["TXTEST", "JAM 1", "REPEATER", "PALEVEL 7", "PAEN 1", "RESET"] {
        let refused = instrument_error(manager.raw(&alias, message).await);
        assert!(
            refused.contains("-113") || refused.contains("-102"),
            "{message}: {refused}"
        );
    }
}

#[tokio::test]
async fn an_ubertooth_is_only_ever_sent_receive_only_requests() {
    use hwmcp_devices::ubertooth::facade::{UbertoothFacade, REQUESTS};
    use hwmcp_protocol::scpi::ScpiClient;
    let (usb, log) = hwmcp_devices::ubertooth::sim::connect_logged();
    let facade = UbertoothFacade::connect(usb, std::time::Duration::from_millis(200))
        .await
        .unwrap();
    let mut client = ScpiClient::new(Box::new(facade));
    let driver = Registry::builtin().unwrap().get("sim.ubertooth").unwrap().clone();
    // Everything the driver can say, plus things it cannot.
    let mut messages: Vec<String> = driver.sample_messages().into_iter().map(|(_, m)| m).collect();
    messages.extend(["TXTEST", "RANGETEST", "JAM 2", "REG 0x05 0xFFFF", "PALEVEL 7"].map(String::from));
    for message in &messages {
        match message.split_whitespace().next().unwrap().ends_with('?') {
            true => drop(client.query(message).await),
            false => drop(client.write(message).await),
        }
    }
    let sent = log.lock().unwrap().clone();
    assert!(sent.len() > 20, "{sent:?}");
    assert!(sent.iter().all(|request| REQUESTS.contains(request)), "{sent:?}");
    for transmitting in [2u8, 17, 20, 29, 30, 31, 54, 58, 59, 60, 65, 68, 71] {
        assert!(!sent.contains(&transmitting));
    }
}

#[tokio::test]
async fn an_ubertooth_session_is_recorded_and_replayed() {
    let dir = scratch("ubertooth");
    let manager = SessionManager::new(Registry::builtin().unwrap(), lab(open())).with_recording(&dir);
    let alias = manager.connect("sim://ubertooth", None).await.unwrap().alias;
    manager.spectrum(&alias, 2.402e9, 2.48e9, Some(3)).await.unwrap();
    manager.invoke(&alias, "radio.stop", &Map::new()).await.unwrap();
    manager.disconnect(&alias).await.unwrap();

    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# driver: sim.ubertooth\n"), "{text}");
    assert!(text.contains("> SPECAN? 2402000000 2480000000 3\n"), "{text}");
    let report = replay(Registry::builtin().unwrap(), &Transcript::parse(&text).unwrap())
        .await
        .unwrap();
    assert_eq!((report.driver.as_str(), report.operations), ("sim.ubertooth", 2));
    assert_eq!(report.differences, Vec::<String>::new(), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_real_ubertooth_gets_the_real_driver_and_the_simulator_its_own() {
    use hwmcp_core::Identity;
    let registry = Registry::builtin().unwrap();
    let claims = |driver: &str, manufacturer: &str, model: &str| {
        registry.get(driver).unwrap().matches(&Identity {
            manufacturer: manufacturer.into(),
            model: model.into(),
            serial: "0123456789abcdef0123456789abcdef".into(),
            firmware: "2020-12-R1".into(),
        })
    };
    let real = "greatscott.ubertooth_one";
    assert!(claims(real, "Great Scott Gadgets", "Ubertooth One"));
    assert!(claims(real, "Great Scott Gadgets", "Ubertooth Zero"));
    // A conference badge with other hardware, and the simulator's made-up board.
    assert!(!claims(real, "Great Scott Gadgets", "ToorCon 13 Badge"));
    assert!(!claims(real, "Great Scott Gadgets", "board 83"));
    assert!(claims("sim.ubertooth", "hardware-mcp", "board 83"));
    assert!(!claims("sim.ubertooth", "hardware-mcp", "Ubertooth One"));
    assert_eq!(
        registry
            .speaking(hwmcp_driver::Protocol::Device("ubertooth"))
            .len(),
        2
    );
    let driver = registry.get(real).unwrap();
    assert_eq!(driver.status, hwmcp_driver::Status::Untested);
    // Nothing in the driver energizes or transmits.
    assert!(driver
        .commands
        .iter()
        .all(|c| c.safety <= hwmcp_core::SafetyClass::Configure));
}
