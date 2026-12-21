//! A reply that comes late must never be taken for the answer to a later
//! query. Each test here returned shifted or stale data before its fix.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_protocol::nanovna2::V2Facade;
use hwmcp_protocol::scpi::{parse_f64, ScpiClient};
use hwmcp_protocol::shell::{ShellFacade, ShellSettings};
use hwmcp_transport::TcpTransport;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const TIMEOUT: Duration = Duration::from_millis(150);
const IDN: &str = "ACME,X1,SN1,1.0";

type Log = Arc<Mutex<Vec<String>>>;

/// A SCPI instrument on TCP that takes `slow` to answer `SLOW?`, handling one
/// command at a time like a real one. It logs what it receives.
async fn instrument(slow: Duration) -> (ScpiClient, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Log::default();
    let received = Arc::clone(&log);
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            received.lock().unwrap().push(line.clone());
            let reply: Option<Vec<u8>> = match line.as_str() {
                "*IDN?" => Some(format!("{IDN}\n").into_bytes()),
                "SYSTem:ERRor?" => Some(b"+0,\"No error\"\n".to_vec()),
                "SLOW?" => {
                    tokio::time::sleep(slow).await;
                    Some(b"+1.23400000E+01\n".to_vec())
                }
                "FAST?" => Some(b"FAST-ANSWER\n".to_vec()),
                "TWICE?" => Some(b"one\ntwo\n".to_vec()),
                "EMPTYBLOCK?" => Some(b"#0\x01\x02\x03\x04\n".to_vec()),
                "TEXT?" => Some(b"this is not a block\n".to_vec()),
                // An instrument that does not know a query says nothing.
                _ => None,
            };
            if let Some(reply) = reply {
                if write.write_all(&reply).await.is_err() {
                    break;
                }
            }
        }
    });
    let transport = TcpTransport::connect("127.0.0.1", port).await.unwrap();
    let mut client = ScpiClient::new(Box::new(transport)).with_timeout(TIMEOUT);
    client.identify().await.unwrap();
    (client, log)
}

#[tokio::test]
async fn a_reply_that_arrives_after_the_timeout_is_not_the_next_answer() {
    let (mut client, _log) = instrument(Duration::from_millis(400)).await;
    assert!(matches!(client.query("SLOW?").await, Err(Error::Timeout(_))));
    assert!(client.is_out_of_step());
    // The late answer is in by now; it must be thrown away, not handed to FAST?.
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..3 {
        assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
    }
    assert!(!client.is_out_of_step());
    assert_eq!(client.query("*IDN?").await.unwrap(), IDN);
}

#[tokio::test]
async fn while_the_instrument_is_still_busy_nothing_new_is_sent_or_answered() {
    let (mut client, log) = instrument(Duration::from_millis(700)).await;
    assert!(matches!(client.query("SLOW?").await, Err(Error::Timeout(_))));
    // Asked at once: the instrument is still working on SLOW?.
    let error = client.query("FAST?").await.unwrap_err();
    assert!(
        matches!(&error, Error::Protocol(why) if why.contains("may still be busy")),
        "{error}"
    );
    assert!(client.is_out_of_step());
    assert!(
        !log.lock().unwrap().iter().any(|line| line == "FAST?"),
        "the query was held back until replies can be told apart again"
    );
    // Once it has caught up, the late answers are passed over and work resumes.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
    assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
}

/// The ordinary reason for a timeout: the instrument rejected the query and
/// said nothing. The error queue must still be readable right afterwards.
#[tokio::test]
async fn a_silently_rejected_query_leaves_the_session_usable_at_once() {
    let (mut client, log) = instrument(Duration::ZERO).await;
    assert!(matches!(client.query("BOGUS?").await, Err(Error::Timeout(_))));
    assert_eq!(client.drain_errors().await.unwrap(), []);
    assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
    // One identification was spent on making sure the replies line up again.
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent, ["*IDN?", "BOGUS?", "*IDN?", "SYSTem:ERRor?", "FAST?"]);
}

#[tokio::test]
async fn a_failed_block_read_does_not_leave_its_bytes_for_the_next_query() {
    let (mut client, _log) = instrument(Duration::ZERO).await;
    for (query, expected) in [("EMPTYBLOCK?", "indefinite"), ("TEXT?", "this is not a block")] {
        let error = client.query_block(query, TIMEOUT).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{query}: {error}");
        assert_eq!(
            client.query("FAST?").await.unwrap(),
            "FAST-ANSWER",
            "after {query}"
        );
    }
}

/// An instrument that says more than it was asked: the surplus line is waiting
/// when the next query is about to be sent, and is not taken for its answer.
#[tokio::test]
async fn a_surplus_line_is_not_the_answer_to_the_next_query() {
    let (mut client, log) = instrument(Duration::ZERO).await;
    assert_eq!(client.query("TWICE?").await.unwrap(), "one");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
    assert_eq!(client.query("FAST?").await.unwrap(), "FAST-ANSWER");
    // The stream was checked once, when the surplus was found; not on every query.
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent, ["*IDN?", "TWICE?", "*IDN?", "FAST?", "FAST?"]);
}

#[test]
fn an_error_queue_entry_is_not_a_reading_of_zero() {
    assert!(parse_f64("+0,\"No error\"").is_err());
    assert!(parse_f64("-113,\"Undefined header\"").is_err());
    // Several numbers in one response are still read by their first.
    assert_eq!(parse_f64("1.5,2.5").unwrap(), 1.5);
    assert_eq!(parse_f64("+1.23400000E+01").unwrap(), 12.34);
    assert_eq!(parse_f64("3.3V").unwrap(), 3.3);
}

/// A serial shell that answers its first command late.
#[tokio::test]
async fn late_shell_output_is_not_queued_as_the_next_response() {
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(theirs);
        let mut read = BufReader::new(read);
        let mut commands = 0;
        loop {
            let mut line = Vec::new();
            if read.read_until(b'\r', &mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let command = String::from_utf8_lossy(&line).trim().to_string();
            if command.is_empty() {
                write.write_all(b"\r\nch> ").await.unwrap();
                continue;
            }
            commands += 1;
            if commands == 1 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let output = format!("{command}\r\nresult-of-{command}\r\nch> ");
            if write.write_all(output.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let settings = ShellSettings {
        prompt: "ch> ".into(),
        terminator: "\r".into(),
        echo: true,
        error_suffix: "?".into(),
    };
    let shell = ShellFacade::connect(Box::new(ours), settings, Duration::from_secs(1))
        .await
        .unwrap();
    let mut client = ScpiClient::new(Box::new(shell)).with_timeout(Duration::from_millis(100));
    assert!(matches!(client.query("version?").await, Err(Error::Timeout(_))));
    for command in ["freq", "power", "temp"] {
        assert_eq!(
            client.query(&format!("{command}?")).await.unwrap(),
            format!("result-of-{command}")
        );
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
