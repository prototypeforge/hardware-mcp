//! `ScpiClient` against a scripted transport.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::scpi::ScpiClient;
use hwmcp_transport::Transport;

#[derive(Default)]
struct Mock {
    sent: Arc<Mutex<Vec<String>>>,
    replies: VecDeque<Vec<u8>>,
    /// Reply to every read with this once `replies` is exhausted.
    forever: Option<Vec<u8>>,
}

#[async_trait]
impl Transport for Mock {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        self.sent
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(message).into_owned());
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.replies
            .pop_front()
            .or_else(|| self.forever.clone())
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        hwmcp_transport::block::parse(&self.read_message(timeout).await?)
    }
}

fn client(replies: &[&[u8]]) -> (ScpiClient, Arc<Mutex<Vec<String>>>) {
    let mock = Mock {
        replies: replies.iter().map(|r| r.to_vec()).collect(),
        ..Mock::default()
    };
    let sent = Arc::clone(&mock.sent);
    (ScpiClient::new(Box::new(mock)), sent)
}

#[tokio::test]
async fn query_sends_the_command_and_trims_the_response() {
    let (mut scpi, sent) = client(&[b"  +1.5E+00 \r"]);
    assert_eq!(scpi.query(" MEAS:VOLT:DC? ").await.unwrap(), "+1.5E+00");
    assert_eq!(*sent.lock().unwrap(), ["MEAS:VOLT:DC?"]);
}

#[tokio::test]
async fn identify_parses_idn() {
    let (mut scpi, sent) = client(&[b"RIGOL TECHNOLOGIES,DS1054Z,DS1ZA1,00.04.04"]);
    let identity = scpi.identify().await.unwrap();
    assert_eq!(identity.model, "DS1054Z");
    assert_eq!(*sent.lock().unwrap(), ["*IDN?"]);
}

#[tokio::test]
async fn query_f64_rejects_text() {
    let (mut scpi, _) = client(&[b"ON"]);
    assert!(matches!(scpi.query_f64("OUTP?").await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn binary_garbage_is_a_protocol_error() {
    let (mut scpi, _) = client(&[&[0xff, 0xfe, 0x00]]);
    assert!(matches!(scpi.query("*IDN?").await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn timeout_passes_through() {
    let (mut scpi, _) = client(&[]);
    assert!(matches!(scpi.query("*IDN?").await, Err(Error::Timeout(_))));
}

#[tokio::test]
async fn invalid_commands_never_reach_the_wire() {
    let (mut scpi, sent) = client(&[]);
    assert!(scpi.write("*RST\nOUTP ON").await.is_err());
    assert!(scpi.write("").await.is_err());
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn drains_the_error_queue_in_order() {
    let (mut scpi, sent) = client(&[
        b"-113,\"Undefined header\"",
        b"-222,\"Data out of range\"",
        b"+0,\"No error\"",
    ]);
    let errors = scpi.drain_errors().await.unwrap();
    assert_eq!(errors.iter().map(|e| e.code).collect::<Vec<_>>(), [-113, -222]);
    assert_eq!(errors[1].message, "Data out of range");
    assert_eq!(sent.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn draining_stops_on_an_instrument_that_always_reports_errors() {
    let mock = Mock {
        forever: Some(b"-350,\"Queue overflow\"".to_vec()),
        ..Mock::default()
    };
    let sent = Arc::clone(&mock.sent);
    let mut scpi = ScpiClient::new(Box::new(mock));
    let errors = scpi.drain_errors().await.unwrap();
    assert_eq!(errors.len(), 32);
    assert_eq!(sent.lock().unwrap().len(), 32);
}

#[tokio::test]
async fn query_block_returns_the_payload() {
    let (mut scpi, sent) = client(&[b"#15\x00\x01\n\xff#\n"]);
    let payload = scpi
        .query_block(":WAV:DATA?", Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(payload, [0, 1, b'\n', 0xff, b'#']);
    assert_eq!(*sent.lock().unwrap(), [":WAV:DATA?"]);
}
