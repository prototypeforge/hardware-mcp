//! Network discovery against a fake mDNS responder on localhost, and the local
//! enumerations on whatever machine runs the tests.

use std::time::Duration;

use hwmcp_discovery::mdns::testing::{response, Record};
use hwmcp_discovery::{discover, discover_network, Source};
use tokio::net::UdpSocket;

/// Answers every packet it receives with the given responses.
async fn responder(responses: Vec<Vec<u8>>) -> std::net::SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buffer = [0u8; 1500];
        while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
            // A real query: four PTR questions.
            assert_eq!(&buffer[4..6], [0, 4]);
            assert!(length > 12);
            for response in &responses {
                socket.send_to(response, from).await.unwrap();
            }
        }
    });
    address
}

#[tokio::test]
async fn instruments_announced_on_the_network_become_addresses() {
    let scope = "Rigol DS1054Z #DS1ZA1";
    let target = responder(vec![
        response(&[
            Record::Ptr("_scpi-raw._tcp.local", &format!("{scope}._scpi-raw._tcp.local")),
            Record::Srv(&format!("{scope}._scpi-raw._tcp.local"), 5555, "ds1054z.local"),
            Record::Txt(
                &format!("{scope}._scpi-raw._tcp.local"),
                &["Model=DS1054Z", "SerialNumber=DS1ZA1"],
            ),
            Record::A("ds1054z.local", [192, 168, 1, 50]),
        ]),
        response(&[
            Record::Ptr("_hislip._tcp.local", "Keysight 34465A._hislip._tcp.local"),
            Record::Srv("Keysight 34465A._hislip._tcp.local", 4880, "k-34465a.local"),
            Record::A("k-34465a.local", [192, 168, 1, 60]),
            Record::Ptr("_vxi-11._tcp.local", "Keysight 34465A._vxi-11._tcp.local"),
            Record::Srv("Keysight 34465A._vxi-11._tcp.local", 111, "k-34465a.local"),
            Record::Ptr("_lxi._tcp.local", "Keysight 34465A._lxi._tcp.local"),
            Record::Srv("Keysight 34465A._lxi._tcp.local", 80, "k-34465a.local"),
        ]),
        // The same announcement again, and some garbage: neither adds entries.
        response(&[
            Record::Ptr("_hislip._tcp.local", "Keysight 34465A._hislip._tcp.local"),
            Record::Srv("Keysight 34465A._hislip._tcp.local", 4880, "k-34465a.local"),
            Record::A("k-34465a.local", [192, 168, 1, 60]),
        ]),
        vec![0xFF; 40],
    ])
    .await;

    let found = discover_network(target, Duration::from_millis(300))
        .await
        .unwrap();
    assert!(found.iter().all(|f| f.source == Source::Mdns));
    let addresses: Vec<_> = found.iter().filter_map(|f| f.address.as_deref()).collect();
    assert_eq!(
        addresses,
        // The responder runs on this computer; the addresses it claims are not believed.
        [
            "hislip://127.0.0.1:4880",
            "vxi11://127.0.0.1",
            "tcp://127.0.0.1:5555"
        ]
    );
    let scope_entry = found.iter().find(|f| f.description.starts_with("Rigol")).unwrap();
    assert_eq!(scope_entry.description, "Rigol DS1054Z #DS1ZA1 (DS1054Z, DS1ZA1)");
    let web = found.iter().find(|f| f.address.is_none()).unwrap();
    assert!(web.note.contains("tcp://127.0.0.1:5025"), "{}", web.note);
    assert_eq!(web.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(found.len(), 4);
}

#[tokio::test]
async fn a_quiet_network_is_not_an_error() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let started = std::time::Instant::now();
    let found = discover_network(silent.local_addr().unwrap(), Duration::from_millis(150))
        .await
        .unwrap();
    assert!(found.is_empty());
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "it listens for the whole wait"
    );
}

#[tokio::test]
async fn a_full_search_completes_on_any_machine() {
    // No instruments are expected here; the search must finish and account for
    // every source either with results or with a stated problem.
    let report = discover(Duration::from_millis(100)).await;
    for found in &report.found {
        assert!(!found.description.is_empty());
    }
    for problem in &report.problems {
        assert!(
            problem.contains("failed") || problem.contains("support"),
            "{problem}"
        );
    }
}

#[test]
fn usb_devices_get_the_address_of_the_adapter_that_can_talk_to_them() {
    use hwmcp_discovery::usb_address;
    // An Ubertooth has no test-and-measurement interface; it is known by its ids.
    assert_eq!(
        usb_address(0x1d50, 0x6002, false, Some("0123abcd")),
        Some(("ubertooth://0123abcd".to_string(), "Ubertooth One"))
    );
    assert_eq!(
        usb_address(0x1d50, 0x6000, false, None),
        Some(("ubertooth://".to_string(), "Ubertooth Zero"))
    );
    // A serial number that would not survive in an address is left out, not mangled.
    assert_eq!(
        usb_address(0x1d50, 0x6002, false, Some("a/b")).unwrap().0,
        "ubertooth://"
    );
    assert_eq!(
        usb_address(0x1ab1, 0x04ce, true, Some("DS1ZA1")).unwrap().0,
        "usbtmc://1ab1:04ce/DS1ZA1"
    );
    assert_eq!(
        usb_address(0x1ab1, 0x04ce, true, Some("")).unwrap().0,
        "usbtmc://1ab1:04ce"
    );
    // A keyboard, and the same vendor's other products, are not instruments.
    assert_eq!(usb_address(0x046d, 0xc31c, false, None), None);
    assert_eq!(usb_address(0x1d50, 0x6089, false, None), None);
    // Every address offered must be one `connect` accepts.
    for (address, _) in [
        usb_address(0x1d50, 0x6002, false, Some("0123abcd")).unwrap(),
        usb_address(0x1d50, 0x6002, false, None).unwrap(),
        usb_address(0x1ab1, 0x04ce, true, Some("DS1ZA1")).unwrap(),
    ] {
        hwmcp_transport::Address::parse(&address).unwrap_or_else(|e| panic!("{address}: {e}"));
    }
}
