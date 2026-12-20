//! The Modbus and shell adapters on the wire: framing, damaged and late
//! responses, and devices that are not what they were taken for.

use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_protocol::modbus::{crc16, encode_frame, Framing, ModbusClient, ModbusFacade};
use hwmcp_protocol::scpi::ScpiClient;
use hwmcp_protocol::shell::{ShellFacade, ShellSettings};
use hwmcp_transport::Transport;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const QUICK: Duration = Duration::from_millis(200);

fn psu() -> ScpiClient {
    let modbus = ModbusClient::new(hwmcp_sim::psu::connect(), Framing::Rtu, hwmcp_sim::psu::UNIT);
    ScpiClient::new(Box::new(ModbusFacade::new(modbus))).with_timeout(QUICK)
}

/// A Modbus RTU device that answers each eight-byte request with the next canned reply.
fn canned(replies: Vec<Vec<u8>>, framing: Framing, unit: u8) -> ModbusClient {
    let (ours, mut theirs): (DuplexStream, DuplexStream) = tokio::io::duplex(1024);
    tokio::spawn(async move {
        let request_length = if framing == Framing::Rtu { 8 } else { 12 };
        for reply in replies {
            let mut request = vec![0u8; request_length];
            if theirs.read_exact(&mut request).await.is_err() {
                return;
            }
            let _ = theirs.write_all(&reply).await;
        }
        // Keep the line open and silent.
        let mut rest = Vec::new();
        let _ = theirs.read_to_end(&mut rest).await;
    });
    ModbusClient::new(Box::new(ours), framing, unit).with_timeout(QUICK)
}

fn rtu(body: &[u8]) -> Vec<u8> {
    let mut frame = body.to_vec();
    frame.extend_from_slice(&crc16(body).to_le_bytes());
    frame
}

#[tokio::test]
async fn registers_read_and_write_through_real_rtu_frames() {
    let mut psu = psu();
    assert_eq!(psu.query("REG? 0").await.unwrap(), "4242");
    assert_eq!(psu.query("REG? 1 u32").await.unwrap(), "1001");
    assert_eq!(psu.query("REG? 8 x100").await.unwrap(), "5");
    psu.write("REG 8 x100 7.25").await.unwrap();
    assert_eq!(psu.query("REG? 8 x100").await.unwrap(), "7.25");
    assert!(psu.drain_errors().await.unwrap().is_empty());

    // A refused write is queued as an error; a refused read also leaves no response.
    psu.write("REG 8 x100 99").await.unwrap();
    let errors = psu.drain_errors().await.unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, 3);
    assert!(matches!(psu.query("REG? 500").await, Err(Error::Timeout(_))));
    assert_eq!(psu.drain_errors().await.unwrap()[0].code, 2);
    // Input registers are a function the simulated supply does not have.
    assert!(matches!(psu.query("IREG? 0").await, Err(Error::Timeout(_))));
    assert_eq!(psu.drain_errors().await.unwrap()[0].code, 1);
    assert_eq!(psu.query("REG? 8 x100").await.unwrap(), "7.25", "still in step");
}

#[tokio::test]
async fn a_two_register_value_is_written_with_one_request() {
    // The request for "REG 82 u32 ..." is function 0x10 with two registers.
    let (ours, mut theirs) = tokio::io::duplex(256);
    let seen = tokio::spawn(async move {
        let mut request = vec![0u8; 13];
        theirs.read_exact(&mut request).await.unwrap();
        theirs.write_all(&rtu(&[1, 0x10, 0, 82, 0, 2])).await.unwrap();
        request
    });
    let mut client = ModbusClient::new(Box::new(ours), Framing::Rtu, 1).with_timeout(QUICK);
    assert_eq!(client.write(82, &[1, 4464]).await.unwrap(), Ok(()));
    assert_eq!(
        seen.await.unwrap(),
        rtu(&[1, 0x10, 0, 82, 0, 2, 4, 0, 1, 0x11, 0x70])
    );
}

#[tokio::test]
async fn damaged_and_misdirected_responses_are_rejected() {
    // A flipped bit: the checksum no longer fits.
    let mut damaged = rtu(&[1, 3, 2, 0x01, 0xF4]);
    damaged[3] ^= 0x40;
    let mut client = canned(vec![damaged], Framing::Rtu, 1);
    let error = client.read(false, 8, 1).await.unwrap_err();
    assert!(error.to_string().contains("bad checksum"), "{error}");

    // An answer from another unit on the bus.
    let mut client = canned(vec![rtu(&[2, 3, 2, 0x01, 0xF4])], Framing::Rtu, 1);
    let error = client.read(false, 8, 1).await.unwrap_err();
    assert!(error.to_string().contains("unit 2"), "{error}");

    // An answer to a different function.
    let mut client = canned(vec![rtu(&[1, 6, 0, 8, 0, 1])], Framing::Rtu, 1);
    let error = client.read(false, 8, 1).await.unwrap_err();
    assert!(error.to_string().contains("function 6"), "{error}");

    // Fewer registers than asked for.
    let mut client = canned(vec![rtu(&[1, 3, 2, 0x01, 0xF4])], Framing::Rtu, 1);
    let error = client.read(false, 8, 2).await.unwrap_err();
    assert!(error.to_string().contains("asked for 2"), "{error}");

    // Silence, and a line that goes away.
    let mut client = canned(vec![], Framing::Rtu, 1);
    assert!(matches!(client.read(false, 8, 1).await, Err(Error::Timeout(_))));
    let (ours, theirs) = tokio::io::duplex(64);
    drop(theirs);
    let mut client = ModbusClient::new(Box::new(ours), Framing::Rtu, 1).with_timeout(QUICK);
    assert!(matches!(client.read(false, 8, 1).await, Err(Error::Transport(_))));
}

#[tokio::test]
async fn a_late_response_does_not_answer_the_next_request() {
    // The device answers the first request only after the client gave up.
    let (ours, mut theirs) = tokio::io::duplex(256);
    tokio::spawn(async move {
        let mut request = [0u8; 8];
        theirs.read_exact(&mut request).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        theirs.write_all(&rtu(&[1, 3, 2, 0x11, 0x11])).await.unwrap();
        theirs.read_exact(&mut request).await.unwrap();
        theirs.write_all(&rtu(&[1, 3, 2, 0x22, 0x22])).await.unwrap();
        let mut rest = Vec::new();
        let _ = theirs.read_to_end(&mut rest).await;
    });
    let mut client =
        ModbusClient::new(Box::new(ours), Framing::Rtu, 1).with_timeout(Duration::from_millis(60));
    assert!(matches!(client.read(false, 1, 1).await, Err(Error::Timeout(_))));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(client.read(false, 2, 1).await.unwrap(), Ok(vec![0x2222]));
}

#[tokio::test]
async fn tcp_responses_must_answer_the_request_that_was_sent() {
    let reply = |transaction: u16| encode_frame(Framing::Tcp, 1, transaction, &[3, 2, 0x01, 0xF4]);
    let mut client = canned(vec![reply(1), reply(7)], Framing::Tcp, 1);
    assert_eq!(client.read(false, 8, 1).await.unwrap(), Ok(vec![500]));
    let error = client.read(false, 8, 1).await.unwrap_err();
    assert!(error.to_string().contains("different request"), "{error}");

    // Exceptions arrive the same way as over a serial line.
    let refusal = encode_frame(Framing::Tcp, 1, 1, &[0x83, 2]);
    let mut client = canned(vec![refusal], Framing::Tcp, 1);
    let exception = client.read(false, 999, 1).await.unwrap().unwrap_err();
    assert_eq!((exception.0, exception.meaning()), (2, "illegal data address"));
}

fn nanovna_shell() -> ShellSettings {
    ShellSettings {
        prompt: "ch> ".into(),
        terminator: "\r".into(),
        echo: true,
        error_suffix: "?".into(),
    }
}

async fn vna() -> ScpiClient {
    let shell = ShellFacade::connect(hwmcp_sim::vna::connect(), nanovna_shell(), QUICK)
        .await
        .unwrap();
    ScpiClient::new(Box::new(shell)).with_timeout(QUICK)
}

#[tokio::test]
async fn shell_queries_return_output_without_echo_or_prompt() {
    let mut vna = vna().await;
    assert_eq!(vna.query("version?").await.unwrap(), "0.1");
    assert_eq!(vna.query("sweep?").await.unwrap(), "50000 900000000 101");
    // Arguments stay with the command; only the header loses its question mark.
    let scan = vna.query("scan? 90000000 110000000 3 7").await.unwrap();
    assert_eq!(scan.lines().count(), 3);
    assert!(scan.lines().all(|l| l.split_whitespace().count() == 5), "{scan}");
    assert!(vna.drain_errors().await.unwrap().is_empty());

    // Commands are silent on success...
    vna.write("sweep start 1000000").await.unwrap();
    assert!(vna.drain_errors().await.unwrap().is_empty());
    assert_eq!(vna.query("sweep?").await.unwrap(), "1000000 110000000 3");
    // ...and whatever they print otherwise is the error.
    vna.write("sweep sideways 1").await.unwrap();
    let errors = vna.drain_errors().await.unwrap();
    assert_eq!(errors[0].code, -100);
    assert!(errors[0].message.contains("usage: sweep"), "{errors:?}");
    // An unknown command answers "name?", for queries and commands alike.
    assert!(matches!(vna.query("teleport?").await, Err(Error::Timeout(_))));
    assert_eq!(vna.drain_errors().await.unwrap()[0].code, -113);
    vna.write("teleport").await.unwrap();
    assert_eq!(vna.drain_errors().await.unwrap()[0].code, -113);
    assert_eq!(vna.query("version?").await.unwrap(), "0.1", "still in step");
}

#[tokio::test]
async fn several_commands_in_a_row_stay_in_step() {
    let mut vna = vna().await;
    // No error check in between: each command's output is collected before the next is sent.
    vna.write("pause").await.unwrap();
    vna.write("sweep stop 2000000").await.unwrap();
    vna.write("bogus").await.unwrap();
    vna.write("resume").await.unwrap();
    assert_eq!(vna.query("sweep?").await.unwrap(), "50000 2000000 101");
    let errors = vna.drain_errors().await.unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("bogus?"));
}

#[tokio::test]
async fn something_that_is_not_the_expected_shell_is_recognized_as_such() {
    // A device that echoes but never shows the prompt.
    let (ours, mut theirs) = tokio::io::duplex(256);
    tokio::spawn(async move {
        let mut buffer = [0u8; 64];
        while let Ok(n) = theirs.read(&mut buffer).await {
            if n == 0 || theirs.write_all(b"\r\nlogin: ").await.is_err() {
                break;
            }
        }
    });
    let error = ShellFacade::connect(Box::new(ours), nanovna_shell(), QUICK)
        .await
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("does not look like the expected shell"),
        "{error}"
    );

    // Settings that cannot work are refused up front.
    let mut broken = nanovna_shell();
    broken.prompt.clear();
    assert!(ShellFacade::connect(hwmcp_sim::vna::connect(), broken, QUICK)
        .await
        .is_err());

    // A line that goes away mid-session is a transport error, not a timeout.
    let (ours, mut theirs) = tokio::io::duplex(256);
    tokio::spawn(async move {
        let mut byte = [0u8; 1];
        let _ = theirs.read_exact(&mut byte).await;
        let _ = theirs.write_all(b"\r\nch> ").await;
        let _ = theirs.read_exact(&mut byte).await;
        // Dropping the stream hangs up.
    });
    let mut shell = ShellFacade::connect(Box::new(ours), nanovna_shell(), QUICK)
        .await
        .unwrap();
    shell.write_message(b"version?").await.unwrap();
    assert!(matches!(
        shell.read_message(QUICK).await,
        Err(Error::Transport(_))
    ));
}

#[tokio::test]
async fn a_shell_without_echo_keeps_the_first_output_line() {
    // Some shells do not echo; then the first line is output, even if it equals the command.
    let (ours, mut theirs) = tokio::io::duplex(256);
    tokio::spawn(async move {
        let mut line = Vec::new();
        while let Ok(byte) = theirs.read_u8().await {
            if byte != b'\n' {
                line.push(byte);
                continue;
            }
            let text = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
            let output = if text.is_empty() {
                String::new()
            } else {
                format!("{text}\nsecond\n")
            };
            if theirs.write_all(format!("{output}> ").as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let settings = ShellSettings {
        prompt: "> ".into(),
        terminator: "\n".into(),
        echo: false,
        error_suffix: String::new(),
    };
    let mut shell = ShellFacade::connect(Box::new(ours), settings, QUICK)
        .await
        .unwrap();
    shell.write_message(b"status?").await.unwrap();
    assert_eq!(shell.read_message(QUICK).await.unwrap(), b"status\nsecond");
    assert!(matches!(
        shell.read_block(QUICK).await,
        Err(Error::Unsupported(_))
    ));
}
