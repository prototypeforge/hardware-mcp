//! TI CC Debugger, for the 8051 radio chips, on USB, through a whole session.

mod common;
use common::*;
use hwmcp_devices::parse_address;

#[test]
fn addresses() {
    for url in ["ccdebugger://", "ccdebugger://0100"] {
        assert_eq!(parse_address(url).unwrap().to_string(), url);
    }
    assert!(parse_address("ccdebugger://a/b").is_err());
}

#[tokio::test]
async fn ccdebugger_reads_a_chip_and_guards_its_flash() {
    let manager = manager();
    let info = manager.connect("sim://ccdebugger", Some("cc")).await.unwrap();
    assert_eq!(info.driver, "ti.cc_debugger");
    assert_eq!(info.policy.raw, RawPolicy::Deny);
    let call = |command: &'static str, arguments: Value| {
        let manager = &manager;
        async move { manager.invoke("cc", command, &args(arguments)).await }
    };
    call("target.connect", json!({})).await.unwrap();
    assert!(text(call("target.info", json!({})).await).contains("CC2531"));
    let write = json!({"offset": 4096, "data": "01 02 03 04"});
    let refused = instrument_error(call("flash.write", write.clone()).await);
    assert!(refused.contains("nothing was written"), "{refused}");
    call("flash.erase_page", json!({"page": 2})).await.unwrap();
    call("flash.write", write).await.unwrap();
    assert!(text(call("flash.read", json!({"offset": 4096, "count": 4})).await).contains("01020304"));
    manager.disconnect("cc").await.unwrap();
}
