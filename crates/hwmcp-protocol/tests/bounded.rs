//! A device that never stops sending must not keep an adapter draining for ever.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_protocol::modbus::{Framing, ModbusClient};
use tokio::io::AsyncWriteExt;

/// The far end of a line that sends a few bytes every 5 ms, whatever it is asked.
fn chatty_line() -> tokio::io::DuplexStream {
    let (ours, mut theirs) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        while theirs.write_all(b"noise").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    ours
}

#[tokio::test]
async fn modbus_gives_up_on_a_line_that_is_never_quiet() {
    let mut client =
        ModbusClient::new(Box::new(chatty_line()), Framing::Rtu, 1).with_timeout(Duration::from_millis(200));
    // The first exchange reads noise as a broken frame, which leaves stale bytes to clear.
    assert!(client.read(false, 0, 1).await.is_err());
    let second = tokio::time::timeout(Duration::from_secs(3), client.read(false, 0, 1))
        .await
        .expect("the request ends instead of draining for ever");
    assert!(
        matches!(&second, Err(Error::Protocol(why)) if why.contains("not quiet")),
        "{second:?}"
    );
}
