//! DVB-T sticks with an RTL2832U and an R820T tuner, as receivers, on USB, through a whole session.

mod common;
use common::*;
use hwmcp_devices::parse_address;

#[test]
fn addresses() {
    for url in ["rtlsdr://", "rtlsdr://00000001"] {
        assert_eq!(parse_address(url).unwrap().to_string(), url);
    }
    assert!(parse_address("rtlsdr://a/b").is_err());
}

#[tokio::test]
async fn rtlsdr_scans_and_measures_and_refuses_raw() {
    let manager = manager();
    let info = manager.connect("sim://rtlsdr", Some("sdr")).await.unwrap();
    assert_eq!(info.driver, "realtek.rtlsdr_r820t");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let scan = manager.spectrum("sdr", 98e6, 104e6, Some(2)).await.unwrap();
    assert_eq!(scan.frequencies.len(), 601);
    let average = &scan.traces[1].dbm;
    let strongest = (0..601)
        .max_by(|a, b| average[*a].total_cmp(&average[*b]))
        .unwrap();
    assert_eq!(scan.frequencies[strongest], 100e6);
    manager
        .invoke(
            "sdr",
            "tuner.frequency",
            &args(json!({"frequency": "433.92 MHz"})),
        )
        .await
        .unwrap();
    let level = manager
        .measure("sdr", "signal_level")
        .await
        .unwrap()
        .value
        .unwrap();
    assert!((level + 20.0).abs() < 0.5, "{level}");
    let refused = manager
        .invoke("sdr", "tuner.sample_rate", &args(json!({"rate": 500000})))
        .await;
    assert!(refused.is_err());
    manager.disconnect("sdr").await.unwrap();
}
