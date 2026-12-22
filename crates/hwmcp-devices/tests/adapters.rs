//! What holds for every adapter, the ones not written yet included.

use std::collections::BTreeSet;
use std::time::Duration;

use hwmcp_devices::{at, models, parse_address, speaking, OnDisconnect, ADAPTERS};
use hwmcp_driver::{Protocol, Registry};

fn all_different<'a>(what: &str, names: impl IntoIterator<Item = &'a str>) {
    let mut seen = BTreeSet::new();
    for name in names {
        assert!(seen.insert(name), "two adapters share the {what} {name:?}");
    }
}

#[test]
fn every_device_folder_is_an_adapter() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/src/devices");
    let folders = std::fs::read_dir(folder)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(ADAPTERS.len(), folders, "a folder without a mod.rs is not built");
}

#[test]
fn no_two_adapters_claim_the_same_thing() {
    let schemes = ADAPTERS.iter().map(|a| a.scheme());
    all_different("scheme", schemes.chain(hwmcp_transport::SCHEMES.iter().copied()));
    let protocols = ADAPTERS.iter().map(|a| a.protocol());
    all_different("protocol", protocols.chain(["scpi", "modbus", "shell"]));
    all_different("model", models());
    let ids: Vec<String> = ADAPTERS
        .iter()
        .flat_map(|a| a.usb())
        .map(|d| format!("{:04x}:{:04x}", d.vendor, d.product))
        .collect();
    all_different("USB id", ids.iter().map(String::as_str));
}

#[test]
fn every_adapter_is_described_and_has_a_simulator_and_a_descriptor() {
    let registry = Registry::builtin().unwrap();
    for adapter in ADAPTERS {
        let (name, scheme) = (adapter.name(), adapter.scheme());
        assert!(!name.is_empty() && !adapter.models().is_empty(), "{scheme}");
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        assert!(scheme.chars().all(plain), "{scheme}: a-z, 0-9 and - only");
        let help = adapter.address_help();
        assert!(
            help.starts_with(&format!("`{scheme}://")) && help.ends_with('.'),
            "{name}: {help:?} starts with the address in backquotes and ends with a period"
        );
        assert!(
            !registry.speaking(Protocol::Device(adapter.protocol())).is_empty(),
            "{name}: no descriptor in drivers/ has protocol = {:?}",
            adapter.protocol()
        );
        assert!(speaking(adapter.protocol()).is_some());
        for nonsense in ["", "BOGUS", "BOGUS?", "BOGUS 1"] {
            assert!(adapter.check(nonsense).is_err(), "{name} takes {nonsense:?}");
        }
        if let OnDisconnect::MakeSafe { warning } = adapter.on_disconnect() {
            assert!(!warning.is_empty(), "{name}: say what may still be on");
        }
    }
}

#[test]
fn addresses_the_adapters_offer_are_ones_they_accept() {
    for adapter in ADAPTERS {
        for device in adapter.usb() {
            if let Some(suggestion) = adapter.serial_port(device.vendor, device.product, "COM7") {
                parse_address(&suggestion.address).unwrap();
            }
            for serial in [None, device.by_serial.then_some("ABC123")] {
                let own = at(&parse_address(&adapter.usb_address(serial)).unwrap()).unwrap();
                assert_eq!(own.scheme(), adapter.scheme());
            }
        }
        // The canonical spelling is a fixed point.
        for rest in ["", "COM7", "/dev/ttyACM0", "ABC123"] {
            if let Ok(address) = parse_address(&format!("{}://{rest}", adapter.scheme())) {
                let text = address.to_string();
                assert_eq!(parse_address(&text).unwrap(), address, "{text}");
            }
        }
    }
}

#[tokio::test]
async fn every_model_opens_and_shuts_down() {
    for adapter in ADAPTERS {
        for model in adapter.models() {
            let mut device = adapter.simulate(model, Duration::from_secs(1)).await.unwrap();
            device
                .shut_down()
                .await
                .unwrap_or_else(|e| panic!("{model}: {e}"));
        }
    }
}

#[test]
fn an_unknown_scheme_is_answered_with_every_known_one() {
    let refused = parse_address("usb://1ab1:04ce").unwrap_err().to_string();
    for scheme in ["tcp", "sim"]
        .into_iter()
        .chain(ADAPTERS.iter().map(|a| a.scheme()))
    {
        assert!(refused.contains(scheme), "{scheme}: {refused}");
    }
    assert_eq!(
        parse_address("DPS150://com3/").unwrap().to_string(),
        "dps150://COM3",
        "the case of a scheme does not matter"
    );
}

/// ADR 0001: the core knows adapters, not devices.
#[test]
fn the_core_names_no_device() {
    fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() != "hwmcp-devices" && path.join("src").is_dir() {
            sources(&path.join("src"), &mut files);
        }
    }
    assert!(files.len() > 20);
    let devices: Vec<String> = std::fs::read_dir(crates.join("hwmcp-devices/src/devices"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for device in &devices {
            assert!(
                !text.contains(&format!("hwmcp_devices::{device}")),
                "{} uses {device} directly; go through the Adapter trait",
                file.display()
            );
        }
    }
}
