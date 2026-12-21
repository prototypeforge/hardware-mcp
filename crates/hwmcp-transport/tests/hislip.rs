//! HiSLIP details that need a server misbehaving on purpose.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_transport::hislip::{encode, message, Header, FIRST_MESSAGE_ID, HEADER_LEN};
use hwmcp_transport::{HislipTransport, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn read(stream: &mut TcpStream) -> (Header, Vec<u8>) {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).await.unwrap();
    let header = Header::decode(&header).unwrap();
    let mut payload = vec![0; header.length as usize];
    stream.read_exact(&mut payload).await.unwrap();
    (header, payload)
}

/// Accept the two channels of one session and complete the handshake.
async fn handshake(listener: &TcpListener, max_message: u64) -> (TcpStream, TcpStream) {
    let (mut sync, _) = listener.accept().await.unwrap();
    let (init, sub_address) = read(&mut sync).await;
    assert_eq!(init.kind, message::INITIALIZE);
    assert_eq!(init.parameter >> 16, 0x0100, "protocol version 1.0");
    assert_eq!(sub_address, b"hislip0");
    sync.write_all(&encode(message::INITIALIZE_RESPONSE, 0, (0x0100 << 16) | 42, &[]))
        .await
        .unwrap();

    let (mut control, _) = listener.accept().await.unwrap();
    let (init, _) = read(&mut control).await;
    assert_eq!(init.kind, message::ASYNC_INITIALIZE);
    assert_eq!(init.parameter, 42, "the session id from the first channel");
    control
        .write_all(&encode(message::ASYNC_INITIALIZE_RESPONSE, 0, 0, &[]))
        .await
        .unwrap();
    let (size, payload) = read(&mut control).await;
    assert_eq!(size.kind, message::ASYNC_MAXIMUM_MESSAGE_SIZE);
    assert_eq!(payload.len(), 8);
    control
        .write_all(&encode(
            message::ASYNC_MAXIMUM_MESSAGE_SIZE_RESPONSE,
            0,
            0,
            &max_message.to_be_bytes(),
        ))
        .await
        .unwrap();
    (sync, control)
}

async fn serve() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

#[tokio::test]
async fn message_ids_count_up_by_two_per_message_sent() {
    let (listener, port) = serve().await;
    let server = tokio::spawn(async move {
        let (mut sync, _control) = handshake(&listener, 100).await;
        let mut seen = Vec::new();
        // One short message, then one split in three because of the 100-byte limit.
        for _ in 0..4 {
            let (header, payload) = read(&mut sync).await;
            seen.push((header.kind, header.parameter, payload.len(), header.control));
        }
        seen
    });
    let mut transport = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .unwrap();
    transport.write_message(b"*RST").await.unwrap();
    transport.write_message(&[b'x'; 250]).await.unwrap();
    assert_eq!(
        server.await.unwrap(),
        [
            (message::DATA_END, FIRST_MESSAGE_ID, 4, 0),
            (message::DATA, FIRST_MESSAGE_ID + 2, 100, 0),
            (message::DATA, FIRST_MESSAGE_ID + 4, 100, 0),
            (message::DATA_END, FIRST_MESSAGE_ID + 6, 50, 0),
        ]
    );
}

#[tokio::test]
async fn a_late_answer_to_an_abandoned_query_is_discarded() {
    let (listener, port) = serve().await;
    tokio::spawn(async move {
        let (mut sync, _control) = handshake(&listener, 1 << 20).await;
        let (first, _) = read(&mut sync).await;
        let (second, _) = read(&mut sync).await;
        // Both answers arrive only now; the first is stale.
        let mut out = encode(message::DATA_END, 0, first.parameter, b"stale\n");
        out.extend(encode(message::DATA, 0, 0xffff_ffff, b"fre"));
        out.extend(encode(message::DATA_END, 0, second.parameter, b"sh\n"));
        sync.write_all(&out).await.unwrap();
        // Keep the session open until the client is done.
        let _ = read(&mut sync).await;
    });
    let mut transport = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .unwrap();
    transport.write_message(b"SLOW?").await.unwrap();
    let timed_out = transport.read_message(Duration::from_millis(60)).await;
    assert!(matches!(timed_out, Err(Error::Timeout(60))), "{timed_out:?}");
    transport.write_message(b"FAST?").await.unwrap();
    let answer = transport.read_message(Duration::from_secs(2)).await.unwrap();
    assert_eq!(answer, b"fresh");
}

#[tokio::test]
async fn the_delivered_flag_reports_that_the_last_response_was_read() {
    let (listener, port) = serve().await;
    let server = tokio::spawn(async move {
        let (mut sync, _control) = handshake(&listener, 1 << 20).await;
        let (first, _) = read(&mut sync).await;
        sync.write_all(&encode(message::DATA_END, 0, first.parameter, b"1\n"))
            .await
            .unwrap();
        let (second, _) = read(&mut sync).await;
        let (third, _) = read(&mut sync).await;
        (first.control, second.control, third.control)
    });
    let mut transport = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .unwrap();
    transport.write_message(b"*OPC?").await.unwrap();
    transport.read_message(Duration::from_secs(2)).await.unwrap();
    transport.write_message(b"*CLS").await.unwrap();
    transport.write_message(b"*CLS").await.unwrap();
    assert_eq!(server.await.unwrap(), (0, 1, 0));
}

#[tokio::test]
async fn instrument_errors_and_non_hislip_peers_are_reported() {
    // A fatal error in place of the initialization response.
    let (listener, port) = serve().await;
    tokio::spawn(async move {
        let (mut sync, _) = listener.accept().await.unwrap();
        read(&mut sync).await;
        sync.write_all(&encode(message::FATAL_ERROR, 3, 0, b"Invalid Init Sequence"))
            .await
            .unwrap();
    });
    let refused = HislipTransport::connect("127.0.0.1", port, "nope")
        .await
        .err()
        .unwrap();
    assert!(refused.to_string().contains("Invalid Init Sequence"), "{refused}");

    // Something that is not HiSLIP at all.
    let (listener, port) = serve().await;
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        // Take the client's opening message first: closing a socket with unread data resets the
        // connection on Windows, and the reply would be lost with it.
        let mut opening = [0u8; 64];
        let _ = stream.read(&mut opening).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await
            .unwrap();
    });
    let wrong = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .err()
        .unwrap();
    assert!(wrong.to_string().contains("not a HiSLIP message"), "{wrong}");

    // A peer that hangs up mid-session.
    let (listener, port) = serve().await;
    tokio::spawn(async move {
        let _channels = handshake(&listener, 1 << 20).await;
    });
    let mut transport = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .unwrap();
    let _ = transport.write_message(b"*IDN?").await;
    let closed = transport.read_message(Duration::from_secs(2)).await;
    assert!(matches!(closed, Err(Error::Transport(_))), "{closed:?}");
}

/// The timeout can fall between the parts of one response. Reading again must
/// give the whole response, not its tail as if that were all of it.
#[tokio::test]
async fn a_response_cut_by_the_timeout_is_completed_not_truncated() {
    let (listener, port) = serve().await;
    tokio::spawn(async move {
        let (mut sync, _control) = handshake(&listener, 1 << 20).await;
        let (query, _) = read(&mut sync).await;
        sync.write_all(&encode(message::DATA, 0, query.parameter, b"12345."))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        sync.write_all(&encode(message::DATA_END, 0, query.parameter, b"678\n"))
            .await
            .unwrap();
        let _ = read(&mut sync).await;
    });
    let mut transport = HislipTransport::connect("127.0.0.1", port, "hislip0")
        .await
        .unwrap();
    transport.write_message(b"MEAS?").await.unwrap();
    let cut = transport.read_message(Duration::from_millis(100)).await;
    assert!(matches!(cut, Err(Error::Timeout(100))), "{cut:?}");
    let whole = transport.read_message(Duration::from_secs(2)).await.unwrap();
    assert_eq!(whole, b"12345.678");
}
