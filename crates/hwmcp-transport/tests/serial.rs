//! The serial transport over a pseudo-terminal pair, standing in for a real port.
#![cfg(unix)]

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_transport::{SerialTransport, StreamTransport, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::SerialStream;

const LONG: Duration = Duration::from_secs(5);

fn pair() -> (SerialTransport, SerialStream) {
    let (ours, theirs) = SerialStream::pair().unwrap();
    (StreamTransport::new(ours), theirs)
}

#[tokio::test]
async fn query_and_response() {
    let (mut transport, mut device) = pair();
    transport.write_message(b"*IDN?").await.unwrap();
    let mut received = [0u8; 6];
    device.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"*IDN?\n");

    device.write_all(b"ACME,X1,1,1.0\r\n").await.unwrap();
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"ACME,X1,1,1.0");
}

#[tokio::test]
async fn binary_block_survives_the_line() {
    let (mut transport, mut device) = pair();
    // Every byte value, including the ones a terminal driver would mangle.
    let payload: Vec<u8> = (0..=255).collect();
    let mut frame = b"#3256".to_vec();
    frame.extend_from_slice(&payload);
    frame.push(b'\n');
    device.write_all(&frame).await.unwrap();
    assert_eq!(transport.read_block(LONG).await.unwrap(), payload);
}

#[tokio::test]
async fn silence_times_out() {
    let (mut transport, _device) = pair();
    let result = transport.read_message(Duration::from_millis(100)).await;
    assert!(matches!(result, Err(Error::Timeout(100))));
}

#[test]
fn missing_port_is_reported() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    match SerialTransport::open("/dev/hwmcp-no-such-port", 9600) {
        Err(Error::Transport(message)) => assert!(message.contains("hwmcp-no-such-port"), "{message}"),
        Err(other) => panic!("expected a transport error, got {other:?}"),
        Ok(_) => panic!("opening a missing port succeeded"),
    }
}
