//! The NanoVNA V2 / LiteVNA adapter on the wire: the exact bytes it sends,
//! and what it makes of devices that are silent, wrong or incomplete.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_devices::nanovna_v2::facade::{V2Facade, RECORD_BYTES};
use hwmcp_protocol::scpi::ScpiClient;
use hwmcp_transport::Transport;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

const QUICK: Duration = Duration::from_millis(300);

async fn simulated() -> ScpiClient {
    let facade = V2Facade::connect(hwmcp_devices::nanovna_v2::sim::connect(), QUICK)
        .await
        .unwrap();
    ScpiClient::new(Box::new(facade)).with_timeout(QUICK)
}

/// One record: reference 1000, reflected `s11` times that, nothing through.
fn record(index: u16, s11: i32) -> Vec<u8> {
    let mut bytes = vec![0u8; RECORD_BYTES];
    bytes[0..4].copy_from_slice(&1000i32.to_le_bytes());
    bytes[8..12].copy_from_slice(&(1000 * s11).to_le_bytes());
    bytes[24..26].copy_from_slice(&index.to_le_bytes());
    bytes
}

/// A scripted device. It answers the handshake, then for every FIFO read
/// sends the next entry of `batches` (cut or padded to the size asked for is
/// the test's business, not the device's). Everything the host sent after
/// the handshake is reported on the channel, one message per opcode.
fn scripted(batches: Vec<Vec<u8>>) -> (DuplexStream, mpsc::UnboundedReceiver<Vec<u8>>) {
    let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
    let (sent, received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut batches = batches.into_iter();
        let mut greeted = false;
        loop {
            let Ok(opcode) = theirs.read_u8().await else {
                return;
            };
            let length = match opcode {
                0x0D => 0,
                0x10..=0x12 => 1,
                0x18 => 2,
                0x20 => 2,
                0x21 => 3,
                0x22 => 5,
                0x23 => 9,
                _ => continue,
            };
            let mut message = vec![opcode; 1 + length];
            if theirs.read_exact(&mut message[1..]).await.is_err() {
                return;
            }
            match opcode {
                0x0D => {
                    greeted = true;
                    let _ = theirs.write_all(b"2").await;
                    continue;
                }
                0x10 => {
                    let _ = theirs.write_all(&[7]).await;
                }
                0x18 => {
                    if let Some(batch) = batches.next() {
                        let _ = theirs.write_all(&batch).await;
                    }
                }
                _ => {}
            }
            if greeted {
                let _ = sent.send(message);
            }
        }
    });
    (ours, received)
}

/// Send a query that must be refused; returns the error the adapter queued.
async fn complaint(client: &mut ScpiClient, message: &str) -> (i32, String) {
    let failed = client.query(message).await.unwrap_err();
    assert!(matches!(failed, Error::Timeout(_)), "{message}: {failed:?}");
    let errors = client.drain_errors().await.unwrap();
    assert_eq!(errors.len(), 1, "{message}: {errors:?}");
    (errors[0].code, errors[0].message.clone())
}

fn drain(received: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut messages = Vec::new();
    while let Ok(message) = received.try_recv() {
        messages.push(message);
    }
    messages
}

#[tokio::test]
async fn the_handshake_resynchronizes_then_asks_who_is_there() {
    let (ours, mut theirs) = tokio::io::duplex(1024);
    let host = tokio::spawn(async move { V2Facade::connect(Box::new(ours), QUICK).await.map(|_| ()) });
    let mut sent = [0u8; 9];
    theirs.read_exact(&mut sent).await.unwrap();
    // Eight no-ops, then INDICATE.
    assert_eq!(sent, [0, 0, 0, 0, 0, 0, 0, 0, 0x0D]);
    theirs.write_all(b"2").await.unwrap();
    host.await.unwrap().unwrap();
}

#[tokio::test]
async fn bytes_left_on_the_line_are_not_taken_for_the_handshake_answer() {
    let (ours, mut theirs) = tokio::io::duplex(1024);
    // Something an earlier program never read; it even looks like the right answer.
    theirs.write_all(b"2222").await.unwrap();
    let host = tokio::spawn(async move { V2Facade::connect(Box::new(ours), QUICK).await.map(|_| ()) });
    let mut sent = [0u8; 9];
    theirs.read_exact(&mut sent).await.unwrap();
    theirs.write_all(b"x").await.unwrap();
    let refused = host.await.unwrap().unwrap_err();
    assert!(matches!(refused, Error::Protocol(_)), "{refused:?}");
}

#[tokio::test]
async fn a_classic_nanovna_or_a_silent_port_is_told_apart_from_a_v2() {
    // A text shell answers the carriage return in the handshake with its prompt.
    let refused = V2Facade::connect(hwmcp_sim::vna::connect(), QUICK)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Protocol(why) if why.contains("shell://")),
        "{refused:?}"
    );

    let (ours, _theirs) = tokio::io::duplex(1024);
    let refused = V2Facade::connect(Box::new(ours), QUICK)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Protocol(why) if why.contains("no answer")),
        "{refused:?}"
    );

    let (ours, theirs) = tokio::io::duplex(1024);
    drop(theirs);
    let refused = V2Facade::connect(Box::new(ours), QUICK)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(refused, Error::Transport(_)), "{refused:?}");
}

#[tokio::test]
async fn registers_are_read_and_written_with_the_right_opcodes() {
    let (stream, mut received) = scripted(Vec::new());
    let mut facade = V2Facade::connect(Box::new(stream), QUICK).await.unwrap();
    facade.write_message(b"REG? 0xF2").await.unwrap();
    assert_eq!(facade.read_message(QUICK).await.unwrap(), b"7");
    facade.write_message(b"REG 0x26 2").await.unwrap();
    facade.write_message(b"REG 0x20 u16 513").await.unwrap();
    facade.write_message(b"REG 0x40 u32 16909060").await.unwrap();
    facade.write_message(b"REG 0x00 u64 6300000000").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        drain(&mut received),
        [
            vec![0x10, 0xF2],
            vec![0x20, 0x26, 2],
            vec![0x21, 0x20, 0x01, 0x02],
            vec![0x22, 0x40, 4, 3, 2, 1],
            // 6.3 GHz does not fit 32 bits: 0x1_7782_5F00, little-endian.
            vec![0x23, 0x00, 0x00, 0x5F, 0x82, 0x77, 0x01, 0, 0, 0],
        ]
    );
    // Writes are not answered, so there is nothing to read.
    assert!(matches!(facade.read_message(QUICK).await, Err(Error::Timeout(_))));
}

#[tokio::test]
async fn a_sweep_configures_clears_reads_and_hands_the_screen_back() {
    // Three points, arriving mid-sweep: 2, 0, 1.
    let batch = [record(2, 30), record(0, 10), record(1, 20)].concat();
    let (stream, mut received) = scripted(vec![batch]);
    let mut facade = V2Facade::connect(Box::new(stream), QUICK).await.unwrap();
    facade.write_message(b"SWEEP? 1000000 3000000 3").await.unwrap();
    let text = String::from_utf8(facade.read_message(QUICK).await.unwrap()).unwrap();
    // Sorted by frequency whatever order the records came in.
    assert_eq!(text, "1000000 10 0 0 0\n2000000 20 0 0 0\n3000000 30 0 0 0");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        drain(&mut received),
        [
            vec![0x23, 0x00, 0x40, 0x42, 0x0F, 0, 0, 0, 0, 0], // start 1 MHz
            vec![0x23, 0x10, 0x40, 0x42, 0x0F, 0, 0, 0, 0, 0], // step 1 MHz
            vec![0x21, 0x20, 3, 0],                            // 3 points
            vec![0x21, 0x22, 1, 0],                            // one value per frequency
            vec![0x20, 0x30, 0],                               // clear the FIFO
            vec![0x18, 0x30, 3],                               // read three records
            vec![0x20, 0x26, 2],                               // hand the screen back
        ]
    );
}

#[tokio::test]
async fn a_long_sweep_is_read_in_batches_and_gaps_are_asked_for_again() {
    // 300 points: the first read may carry 255 at most. Its last record is
    // unusable (no reference wave) and the second read repeats a point, so
    // one point is still missing afterwards and is asked for a third time.
    let mut first: Vec<u8> = (0..254u16).flat_map(|i| record(i, 1)).collect();
    first.extend_from_slice(&[0u8; RECORD_BYTES]);
    let mut second: Vec<u8> = (255..300u16).flat_map(|i| record(i, 1)).collect();
    second.extend_from_slice(&record(7, 1));
    let third = record(254, 1);
    let (stream, mut received) = scripted(vec![first, second, third]);
    let mut facade = V2Facade::connect(Box::new(stream), QUICK).await.unwrap();
    facade.write_message(b"SWEEP? 1000 300000 300").await.unwrap();
    let text = String::from_utf8(facade.read_message(QUICK).await.unwrap()).unwrap();
    assert_eq!(text.lines().count(), 300);
    assert!(text.lines().nth(254).unwrap().starts_with("255000 1 "), "{text}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let reads: Vec<_> = drain(&mut received)
        .into_iter()
        .filter(|m| m[0] == 0x18)
        .collect();
    assert_eq!(
        reads,
        [vec![0x18, 0x30, 255], vec![0x18, 0x30, 46], vec![0x18, 0x30, 1]]
    );
}

#[tokio::test]
async fn a_device_that_never_delivers_the_whole_sweep_is_an_error_not_a_partial_result() {
    // It keeps sending point 0 only: three records, then two each time it is asked for the rest.
    let batches = [3, 2, 2, 2].map(|n| vec![record(0, 1); n].concat()).to_vec();
    let (stream, mut received) = scripted(batches);
    let facade = V2Facade::connect(Box::new(stream), QUICK).await.unwrap();
    let mut client = ScpiClient::new(Box::new(facade)).with_timeout(QUICK);
    let (code, message) = complaint(&mut client, "SWEEP? 1000 3000 3").await;
    assert_eq!(code, -230);
    assert!(
        message.contains("9 records but only 1 of 3 sweep points"),
        "{message}"
    );
    // The screen is handed back all the same.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(drain(&mut received).last().unwrap(), &vec![0x20, 0x26, 2]);

    // And one that goes quiet mid-sweep is a timeout.
    let (stream, _received) = scripted(vec![record(0, 1)]);
    let mut facade = V2Facade::connect(Box::new(stream), QUICK).await.unwrap();
    let failed = facade.write_message(b"SWEEP? 1000 3000 3").await.unwrap_err();
    assert!(matches!(failed, Error::Timeout(_)), "{failed:?}");
}

#[tokio::test]
async fn mistakes_become_entries_in_the_error_queue() {
    let mut client = simulated().await;
    for (message, code) in [
        ("scan? 1 2 3 7", -113),
        ("REG? 0x100", -102),
        ("SWEEP? 5 1 3", -102),
    ] {
        let (found, why) = complaint(&mut client, message).await;
        assert_eq!(found, code, "{message}: {why}");
    }
    // The line is still in step afterwards.
    assert_eq!(client.query("FW?").await.unwrap(), "0.1");
}

#[tokio::test]
async fn the_simulated_analyzer_answers_like_the_family() {
    let mut client = simulated().await;
    assert_eq!(client.query("MODEL?").await.unwrap(), "variant 83 rev 1");
    assert_eq!(client.query("FW?").await.unwrap(), "0.1");
    assert_eq!(client.query("REG? 0x5C u16").await.unwrap(), "4100");
    // A 64-bit register is read as two halves.
    client.write("REG 0x00 u64 6300000000").await.unwrap();
    assert_eq!(client.query("REG? 0x00 u64").await.unwrap(), "6300000000");

    // The filter passes 100 MHz. The raw reference wave is not 1, so this
    // only comes out right if the waves are divided by it.
    let text = client.query("SWEEP? 90000000 110000000 5").await.unwrap();
    let rows: Vec<Vec<f64>> = text
        .lines()
        .map(|line| line.split(' ').map(|n| n.parse().unwrap()).collect())
        .collect();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows.iter().map(|r| r[0]).collect::<Vec<_>>(),
        [90e6, 95e6, 100e6, 105e6, 110e6]
    );
    let magnitude = |re: f64, im: f64| (re * re + im * im).sqrt();
    assert!(
        magnitude(rows[2][1], rows[2][2]) < 1e-6,
        "S11 at the center: {:?}",
        rows[2]
    );
    assert!(
        (magnitude(rows[2][3], rows[2][4]) - 1.0).abs() < 1e-6,
        "S21 at the center"
    );
    assert!(magnitude(rows[0][3], rows[0][4]) < 0.5, "S21 off the center");
    // The device was left showing its own screen, with the sweep it was asked for.
    assert_eq!(client.query("REG? 0x26").await.unwrap(), "2");
    assert_eq!(client.query("REG? 0x10 u64").await.unwrap(), "5000000");
    assert_eq!(client.query("REG? 0x20 u16").await.unwrap(), "5");
}

/// The far end of a line that never stops sending, whatever it is asked.
fn chatty_line() -> tokio::io::DuplexStream {
    let (ours, mut theirs) = tokio::io::duplex(1 << 10);
    tokio::spawn(async move {
        // Without a pause: a sleep, however short, can last long enough on a busy computer
        // to pass for a line gone quiet. The full pipe holds the writer back.
        while theirs.write_all(b"noise").await.is_ok() {}
    });
    ours
}

#[tokio::test]
async fn nanovna_v2_connect_gives_up_on_a_device_that_never_stops_sending() {
    let connect = V2Facade::connect(Box::new(chatty_line()), Duration::from_millis(200));
    let outcome = tokio::time::timeout(Duration::from_secs(3), connect)
        .await
        .expect("the connect ends instead of draining for ever");
    match outcome {
        Err(Error::Protocol(why)) => assert!(why.contains("keeps sending"), "{why}"),
        Err(other) => panic!("expected a protocol error, got {other}"),
        Ok(_) => panic!("noise is not a NanoVNA"),
    }
}

/// A NanoVNA V2 that answers its first register read late. The protocol has no
/// framing: without a resynchronisation the four late bytes are read as the
/// next four one-byte answers.
#[tokio::test]
async fn late_nanovna_v2_bytes_are_not_read_as_later_answers() {
    let (ours, mut theirs) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let mut buffer = [0u8; 64];
        let mut wide_reads = 0;
        loop {
            let count = match theirs.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let mut at = 0;
            while at < count {
                match buffer[at] {
                    // INDICATE
                    0x0D => {
                        theirs.write_all(b"2").await.unwrap();
                        at += 1;
                    }
                    // READ4: the first one is answered late.
                    0x12 => {
                        wide_reads += 1;
                        if wide_reads == 1 {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        }
                        theirs.write_all(&[0xAA, 0xBB, 0xCC, 0xDD]).await.unwrap();
                        at += 2;
                    }
                    // READ: answers with the address asked for.
                    0x10 => {
                        theirs.write_all(&[buffer[at + 1]]).await.unwrap();
                        at += 2;
                    }
                    _ => at += 1,
                }
            }
        }
    });
    let patience = Duration::from_millis(100);
    let facade = V2Facade::connect(Box::new(ours), patience).await.unwrap();
    let mut client = ScpiClient::new(Box::new(facade)).with_timeout(patience);
    assert!(matches!(client.query("REG? 0 u32").await, Err(Error::Timeout(_))));
    tokio::time::sleep(Duration::from_millis(400)).await;
    for address in [0x11u8, 0x22, 0x33, 0x44, 0x55] {
        assert_eq!(
            client.query(&format!("REG? {address}")).await.unwrap(),
            address.to_string(),
            "register {address:#x}"
        );
    }
}
