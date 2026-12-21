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

/// The head of an over-long line must not be handed out as a response: the
/// tail would then be read as the next one.
#[tokio::test]
async fn an_endless_message_is_an_error_not_a_truncated_response() {
    let (mut transport, mut peer) = pair().await;
    tokio::spawn(async move {
        let chunk = vec![b'x'; 64 * 1024];
        // No terminator, ever. Stop once the reader hangs up.
        while peer.write_all(&chunk).await.is_ok() {}
    });
    match transport.read_message(LONG).await {
        Err(Error::Protocol(why)) => assert!(why.contains("no line end"), "{why}"),
        other => panic!("expected a protocol error, got {:?}", other.map(|m| m.len())),
    }
    // And a peer that never stops cannot be brought back in step.
    match transport.discard_input().await {
        Err(Error::Protocol(why)) => assert!(why.contains("keeps sending"), "{why}"),
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

/// After a failed read, what arrives late is thrown away, however it is split
/// up, so that the next response read answers the next request.
#[tokio::test]
async fn discarding_input_drops_late_data_and_leaves_what_comes_after() {
    let (mut transport, mut peer) = pair().await;
    assert!(
        transport.unframed(),
        "a bare stream cannot match replies to requests"
    );
    assert!(matches!(
        transport.read_message(SHORT).await,
        Err(Error::Timeout(_))
    ));
    tokio::spawn(async move {
        peer.write_all(b"late ans").await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        peer.write_all(b"wer\nand another\n").await.unwrap();
        // The request this answers is sent after the line went quiet.
        let mut request = [0u8; 5];
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"NEXT\n");
        peer.write_all(b"fresh\n").await.unwrap();
        // Keep the connection open until the reader is done.
        tokio::time::sleep(LONG).await;
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    transport.discard_input().await.unwrap();
    transport.write_message(b"NEXT").await.unwrap();
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"fresh");
}

/// Text where a block was expected is reported by its start; a peer that
/// never ends the line cannot make the reader buffer without limit.
#[tokio::test]
async fn endless_text_instead_of_a_block_is_refused_after_a_short_look() {
    let (mut transport, mut peer) = pair().await;
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&sent);
    tokio::spawn(async move {
        let chunk = vec![b'a'; 64 * 1024];
        while peer.write_all(&chunk).await.is_ok() {
            counter.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
        }
    });
    match transport.read_block(LONG).await {
        Err(Error::Protocol(why)) => assert!(why.contains("aaaa"), "{why}"),
        other => panic!("expected a protocol error, got {:?}", other.map(|m| m.len())),
    }
    // The reader stopped after a few hundred bytes; the sender is held back by the
    // socket buffers, far below what an unbounded read would have taken in.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sent = sent.load(std::sync::atomic::Ordering::Relaxed);
    assert!(sent < 32 << 20, "the peer was able to send {sent} bytes");
}

#[tokio::test]
async fn reads_binary_blocks_and_stays_in_sync() {
    let (mut transport, mut peer) = pair().await;
    // A block full of terminator bytes, its trailing newline, then a text reply.
    peer.write_all(b"#16\n\r\n\n\r\n\n+1.5\n#12ok\n").await.unwrap();
    assert_eq!(transport.read_block(LONG).await.unwrap(), b"\n\r\n\n\r\n");
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"+1.5");
    assert_eq!(transport.read_block(LONG).await.unwrap(), b"ok");
}

#[tokio::test]
async fn block_terminator_may_arrive_late_or_never() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"#13abc").await.unwrap();
    assert_eq!(transport.read_block(LONG).await.unwrap(), b"abc");
    // The terminator and the next reply arrive only now.
    peer.write_all(b"\r\nnext\n").await.unwrap();
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"next");
    // An instrument that sends no terminator after a block still works.
    peer.write_all(b"#11xafter\n").await.unwrap();
    assert_eq!(transport.read_block(LONG).await.unwrap(), b"x");
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"after");
}

#[tokio::test]
async fn large_block_arriving_in_pieces() {
    let (mut transport, mut peer) = pair().await;
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();
    tokio::spawn(async move {
        peer.write_all(format!("#9{:09}", payload.len()).as_bytes())
            .await
            .unwrap();
        for chunk in payload.chunks(7919) {
            peer.write_all(chunk).await.unwrap();
        }
        peer.write_all(b"\n").await.unwrap();
        tokio::time::sleep(LONG).await;
    });
    assert_eq!(transport.read_block(LONG).await.unwrap(), expected);
}

#[tokio::test]
async fn text_where_a_block_was_expected() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"-222,\"Data out of range\"\n+2\n").await.unwrap();
    let error = transport.read_block(LONG).await.unwrap_err();
    assert!(matches!(error, Error::Protocol(_)), "{error}");
    // The stream is still aligned with the next response.
    assert_eq!(transport.read_message(LONG).await.unwrap(), b"+2");
}

#[tokio::test]
async fn block_read_times_out_when_data_stops() {
    let (mut transport, mut peer) = pair().await;
    peer.write_all(b"#210abc").await.unwrap();
    assert!(matches!(
        transport.read_block(SHORT).await,
        Err(Error::Timeout(_))
    ));
}
