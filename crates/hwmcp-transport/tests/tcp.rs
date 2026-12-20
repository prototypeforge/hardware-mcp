//! The TCP transport against a real socket: framing, timeouts, failures.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_transport::{TcpTransport, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SHORT: Duration = Duration::from_millis(100);
const LONG: Duration = Duration::from_secs(5);

/// Connect a transport to a local peer and hand back the peer's socket.
async fn pair() -> (TcpTransport, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (transport, accepted) = tokio::join!(TcpTransport::connect("127.0.0.1", port), listener.accept());
    (transport.unwrap(), accepted.unwrap().0)
}

#[tokio::test]
async fn write_appends_newline() {
    let (mut transport, mut peer) = pair().await;
    transport.write_message(b"*IDN?").await.unwrap();
    let mut buf = [0u8; 6];
    peer.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"*IDN?\n");
}

#[tokio::test]
async fn strips_lf_and_crlf() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"one\ntwo\r\n").await.unwrap();
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"one");
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"two");
}

#[tokio::test]
async fn reassembles_a_message_split_across_packets() {
    let (mut transport, mut peer) = pair().await;
    tokio::spawn(async move {
        for part in [&b"+3.29"[..], b"87E", b"+00\n"] {
            peer.write_all(part).await.unwrap();
            peer.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Keep the socket open until the reader is done.
        tokio::time::sleep(LONG).await;
    });
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"+3.2987E+00");
}

#[tokio::test]
async fn keeps_messages_that_arrive_together_separate() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"1\n2\n3\n").await.unwrap();
    for expected in [b"1", b"2", b"3"] {
        assert_eq!(transport.read_message(LONG).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn empty_response_is_an_empty_message() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"\n").await.unwrap();
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"");
}

#[tokio::test]
async fn times_out_when_the_instrument_is_silent() {
    let (mut transport, _peer) = pair().await;
    assert!(matches!(
        transport.read_message(SHORT).await,
        Err(Error::Timeout(100))
    ));
}

#[tokio::test]
async fn reports_a_closed_connection() {
    let (mut transport, peer) = pair().await;
    drop(peer);
    match transport.read_message(LONG).await {
        Err(Error::Transport(message)) => assert!(message.contains("closed"), "{message}"),
        other => panic!("expected a transport error, got {other:?}"),
    }
}

#[tokio::test]
async fn reports_a_refused_connection() {
    // Bind then drop to get a port that is very likely closed.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    match TcpTransport::connect("127.0.0.1", port).await {
        Err(Error::Transport(message)) => assert!(message.contains("cannot connect"), "{message}"),
        Err(other) => panic!("expected a transport error, got {other:?}"),
        Ok(_) => panic!("connection unexpectedly succeeded"),
    }
}

#[tokio::test]
async fn gives_up_on_an_endless_message() {
    let (mut transport, mut peer) = pair().await;
    tokio::spawn(async move {
        let chunk = vec![b'x'; 64 * 1024];
        // No terminator, ever. Stop once the reader hangs up.
        while peer.write_all(&chunk).await.is_ok() {}
    });
    let message = transport.read_message(LONG).await.unwrap();
    assert!(
        message.len() > 1 << 20 && message.len() < 2 << 20,
        "{}",
        message.len()
    );
}
