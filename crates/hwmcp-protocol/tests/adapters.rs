//! Adapters do not take a device's word for more than it can say: a Modbus
//! reply must be the reply to what was sent, and a shell that floods its
//! output does not take the session down with it.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_protocol::modbus::{Framing, ModbusClient};
use hwmcp_protocol::scpi::ScpiClient;
use hwmcp_protocol::shell::{ShellFacade, ShellSettings};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

/// A Modbus TCP device that answers each request with what `answer` makes of
/// it: the request's seven-byte header and its PDU go in, a whole frame comes out.
fn modbus_tcp(answer: impl Fn(&[u8], &[u8]) -> Vec<u8> + Send + 'static) -> (ModbusClient, DuplexStream) {
    let (ours, mut theirs) = tokio::io::duplex(1 << 16);
    let (log, seen) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let mut log = log;
        loop {
            let mut header = [0u8; 7];
            if theirs.read_exact(&mut header).await.is_err() {
                break;
            }
            let length = usize::from(u16::from_be_bytes([header[4], header[5]])) - 1;
            let mut pdu = vec![0u8; length];
            theirs.read_exact(&mut pdu).await.unwrap();
            let _ = log.write_all(&pdu).await;
            theirs.write_all(&answer(&header, &pdu)).await.unwrap();
        }
    });
    let client = ModbusClient::new(Box::new(ours), Framing::Tcp, 1).with_timeout(Duration::from_millis(300));
    (client, seen)
}

/// A well-formed frame for `pdu`, answering the request with `header`.
fn framed(header: &[u8], pdu: &[u8]) -> Vec<u8> {
    let mut frame = header[..4].to_vec();
    frame.extend_from_slice(&(pdu.len() as u16 + 1).to_be_bytes());
    frame.push(header[6]);
    frame.extend_from_slice(pdu);
    frame
}

fn protocol_error(outcome: impl std::fmt::Debug, expected: &str) {
    let said = format!("{outcome:?}");
    assert!(said.contains("Protocol") && said.contains(expected), "{said}");
}

#[tokio::test]
async fn a_write_the_device_confirms_differently_is_an_error() {
    // Honest device: echoes the request.
    let (mut honest, _) = modbus_tcp(|header, pdu| framed(header, &pdu[..5]));
    honest.write(8, &[1200]).await.unwrap().unwrap();
    honest.write(8, &[1, 2, 3]).await.unwrap().unwrap();

    // Confirms another value than the one sent.
    let (mut other_value, _) = modbus_tcp(|header, pdu| {
        let mut echo = pdu[..5].to_vec();
        echo[4] ^= 0xFF;
        framed(header, &echo)
    });
    protocol_error(other_value.write(8, &[1200]).await, "confirmed a different write");

    // Confirms another register.
    let (mut other_register, _) = modbus_tcp(|header, pdu| {
        let mut echo = pdu[..5].to_vec();
        echo[2] = echo[2].wrapping_add(1);
        framed(header, &echo)
    });
    protocol_error(
        other_register.write(8, &[1, 2]).await,
        "confirmed a different write",
    );
}

#[tokio::test]
async fn a_tcp_reply_must_be_modbus_and_as_long_as_it_says() {
    // Not Modbus: the protocol identifier is not zero.
    let (mut foreign, _) = modbus_tcp(|header, pdu| {
        let mut frame = framed(header, &pdu[..5]);
        frame[2..4].copy_from_slice(&[0x48, 0x54]);
        frame
    });
    protocol_error(foreign.write(8, &[1]).await, "not Modbus");

    // The header promises more than the function code allows.
    let (mut long, _) = modbus_tcp(|header, pdu| {
        let mut frame = framed(header, &pdu[..5]);
        frame[4..6].copy_from_slice(&200u16.to_be_bytes());
        frame
    });
    protocol_error(long.write(8, &[1]).await, "announces 200 bytes");
}

#[tokio::test]
async fn a_read_must_return_whole_registers_and_the_number_asked_for() {
    let (mut good, _) = modbus_tcp(|header, _| framed(header, &[3, 4, 0x12, 0x34, 0x56, 0x78]));
    assert_eq!(good.read(false, 0, 2).await.unwrap().unwrap(), [0x1234, 0x5678]);

    // Three data bytes: one register and a half.
    let (mut odd, _) = modbus_tcp(|header, _| framed(header, &[3, 3, 0x12, 0x34, 0x56]));
    protocol_error(odd.read(false, 0, 1).await, "not a whole number of registers");

    // Fewer registers than asked for.
    let (mut short, _) = modbus_tcp(|header, _| framed(header, &[3, 2, 0x12, 0x34]));
    protocol_error(short.read(false, 0, 2).await, "asked for 2");
}

#[tokio::test]
async fn requests_larger_than_the_protocol_allows_are_not_sent() {
    let (mut client, mut seen) = modbus_tcp(|header, pdu| framed(header, &pdu[..5]));
    for count in [0u16, 126, 2000] {
        let refused = client.read(false, 0, count).await.unwrap_err();
        assert!(
            matches!(&refused, Error::Unsupported(why) if why.contains("1 to 125")),
            "{refused}"
        );
    }
    for count in [0usize, 124, 128, 300] {
        let refused = client.write(0, &vec![7u16; count]).await.unwrap_err();
        assert!(
            matches!(&refused, Error::Unsupported(why) if why.contains("1 to 123")),
            "{refused}"
        );
    }
    // The largest allowed write goes out whole, with a byte count that fits its field.
    client.write(0, &[7u16; 123]).await.unwrap().unwrap();
    let mut sent = vec![0u8; 6 + 246];
    seen.read_exact(&mut sent).await.unwrap();
    assert_eq!(sent[..6], [0x10, 0, 0, 0, 123, 246]);
    // Nothing else reached the device.
    assert!(tokio::time::timeout(Duration::from_millis(50), seen.read_u8())
        .await
        .is_err());
}

/// A shell whose `flood` command prints far more than any command should, without a
/// prompt in it, and whose other commands answer normally.
fn flooding_shell() -> DuplexStream {
    let (ours, theirs) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(theirs);
        let mut read = BufReader::new(read);
        loop {
            let mut line = Vec::new();
            if read.read_until(b'\r', &mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let command = String::from_utf8_lossy(&line).trim().to_string();
            let output = match command.as_str() {
                "" => "\r\nch> ".to_string(),
                "flood" => {
                    let chunk = vec![b'x'; 1 << 16];
                    for _ in 0..80 {
                        if write.write_all(&chunk).await.is_err() {
                            return;
                        }
                    }
                    "\r\nch> ".to_string()
                }
                other => format!("{other}\r\nresult-of-{other}\r\nch> "),
            };
            if write.write_all(output.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    ours
}

#[tokio::test]
async fn a_shell_that_floods_its_output_fails_one_command_not_all_that_follow() {
    let settings = ShellSettings {
        prompt: "ch> ".into(),
        terminator: "\r".into(),
        echo: true,
        error_suffix: "?".into(),
    };
    let shell = ShellFacade::connect(Box::new(flooding_shell()), settings, Duration::from_secs(1))
        .await
        .unwrap();
    let mut client = ScpiClient::new(Box::new(shell)).with_timeout(Duration::from_secs(5));
    assert_eq!(client.query("freq?").await.unwrap(), "result-of-freq");
    let flooded = client.query("flood?").await.unwrap_err();
    assert!(
        matches!(&flooded, Error::Protocol(why) if why.contains("size limit")),
        "{flooded}"
    );
    // The session recovers: the flood's tail is discarded, not kept as a full buffer.
    for command in ["power", "temp"] {
        let answer = tokio::time::timeout(Duration::from_secs(10), client.query(&format!("{command}?")))
            .await
            .expect("the next command ends");
        assert_eq!(answer.unwrap(), format!("result-of-{command}"), "{command}");
    }
}

#[tokio::test]
async fn a_prompt_that_arrives_in_two_pieces_is_still_found() {
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(theirs);
        let mut read = BufReader::new(read);
        loop {
            let mut line = Vec::new();
            if read.read_until(b'\r', &mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let command = String::from_utf8_lossy(&line).trim().to_string();
            let output = if command.is_empty() {
                String::new()
            } else {
                format!("{command}\r\nresult-of-{command}")
            };
            // The prompt is cut at every possible place across two writes.
            for cut in 1..4 {
                if command.ends_with(&cut.to_string()) || (command.is_empty() && cut == 2) {
                    let prompt = "\r\nch> ";
                    let at = 2 + cut;
                    write
                        .write_all(format!("{output}{}", &prompt[..at]).as_bytes())
                        .await
                        .unwrap();
                    write.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    write.write_all(&prompt.as_bytes()[at..]).await.unwrap();
                }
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
    let mut client = ScpiClient::new(Box::new(shell)).with_timeout(Duration::from_secs(1));
    for command in ["a1", "b2", "c3"] {
        assert_eq!(
            client.query(&format!("{command}?")).await.unwrap(),
            format!("result-of-{command}")
        );
    }
}
