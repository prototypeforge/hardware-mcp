//! USBTMC framing against a simulated device that behaves like instrument
//! firmware: it parses host transfers, checks them, and answers in transfers
//! and packets of configurable size.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::block;
use hwmcp_transport::usbtmc::{BulkPipe, UsbtmcTransport};
use hwmcp_transport::Transport;

const T: Duration = Duration::from_secs(1);

#[derive(Default)]
struct State {
    /// Messages the host sent (payloads of DEV_DEP_MSG_OUT).
    received: Vec<Vec<u8>>,
    /// Tags seen, in order, for both message kinds.
    tags: Vec<u8>,
    /// Complete responses waiting to be requested.
    responses: VecDeque<Vec<u8>>,
    /// Remainder of the response currently being sent.
    current: Option<Vec<u8>>,
    /// IN packets ready to be read.
    packets: VecDeque<Vec<u8>>,
    /// Faults to inject.
    corrupt_tag: bool,
    protocol_violations: Vec<String>,
    /// Like a Rigol DHO914: after a request without an answer, silent until cleared.
    stuck: bool,
    clears: usize,
}

struct Device {
    state: Arc<Mutex<State>>,
    /// Largest payload the device puts in one transfer.
    max_transfer: usize,
    /// Largest chunk returned by one read.
    max_read: usize,
}

fn device(max_transfer: usize, max_read: usize) -> (UsbtmcTransport<Device>, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State::default()));
    (
        UsbtmcTransport::new(Device {
            state: Arc::clone(&state),
            max_transfer,
            max_read,
        }),
        state,
    )
}

#[async_trait]
impl BulkPipe for Device {
    async fn write(&mut self, data: &[u8], _timeout: Duration) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        let mut violation = |why: &str| s.protocol_violations.push(why.to_string());
        if data.len() < 12 || !data.len().is_multiple_of(4) {
            violation("transfer is not header + 4-byte aligned data");
            return Ok(());
        }
        let (id, tag, inverse) = (data[0], data[1], data[2]);
        if tag == 0 || inverse != !tag {
            violation("bad tag");
        }
        let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        s.tags.push(tag);
        match id {
            1 => {
                if data[8] & 1 == 0 {
                    s.protocol_violations.push("message without EOM".into());
                }
                if 12 + size > data.len() || data[12 + size..].iter().any(|&b| b != 0) {
                    s.protocol_violations.push("bad size or non-zero padding".into());
                }
                let payload = data[12..12 + size.min(data.len() - 12)].to_vec();
                s.received.push(payload);
            }
            2 => {
                if s.current.is_none() {
                    s.current = s.responses.pop_front();
                }
                if s.stuck {
                    return Ok(());
                }
                // Nothing to say: a real device would stall or stay silent.
                let Some(mut rest) = s.current.take() else {
                    s.stuck = true;
                    return Ok(());
                };
                let take = rest.len().min(self.max_transfer).min(size);
                let chunk: Vec<u8> = rest.drain(..take).collect();
                let end = rest.is_empty();
                if !end {
                    s.current = Some(rest);
                }
                let reply_tag = if s.corrupt_tag { tag.wrapping_add(1) } else { tag };
                let mut transfer = vec![2, reply_tag, !reply_tag, 0];
                transfer.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                transfer.extend_from_slice(&[u8::from(end), 0, 0, 0]);
                transfer.extend_from_slice(&chunk);
                transfer.resize(transfer.len().next_multiple_of(4), 0);
                for packet in transfer.chunks(self.max_read) {
                    s.packets.push_back(packet.to_vec());
                }
            }
            other => s.protocol_violations.push(format!("unknown message id {other}")),
        }
        Ok(())
    }

    async fn read(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .packets
            .pop_front()
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn clear(&mut self) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        s.stuck = false;
        s.current = None;
        s.packets.clear();
        s.clears += 1;
        Ok(())
    }
}

fn respond(state: &Arc<Mutex<State>>, response: &[u8]) {
    state.lock().unwrap().responses.push_back(response.to_vec());
}

fn assert_clean(state: &Arc<Mutex<State>>) {
    let s = state.lock().unwrap();
    assert!(s.protocol_violations.is_empty(), "{:?}", s.protocol_violations);
}

#[tokio::test]
async fn query_round_trip() {
    let (mut transport, state) = device(1024, 512);
    respond(&state, b"RIGOL TECHNOLOGIES,DS1054Z,DS1ZA1,00.04.04\n");
    transport.write_message(b"*IDN?").await.unwrap();
    assert_eq!(
        transport.read_message(T).await.unwrap(),
        b"RIGOL TECHNOLOGIES,DS1054Z,DS1ZA1,00.04.04"
    );
    assert_eq!(state.lock().unwrap().received, [b"*IDN?\n".to_vec()]);
    assert_clean(&state);
}

#[tokio::test]
async fn every_message_length_is_framed_correctly() {
    let (mut transport, state) = device(1024, 512);
    for length in 1..=9 {
        transport.write_message(&vec![b'A'; length]).await.unwrap();
    }
    assert_clean(&state);
    assert_eq!(state.lock().unwrap().received.len(), 9);
}

#[tokio::test]
async fn long_response_spans_transfers_and_packets() {
    // 10 kB response; the device sends 1000 bytes per transfer, 64 per packet.
    let (mut transport, state) = device(1000, 64);
    let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 253) as u8).collect();
    let mut response = block::encode(&payload);
    response.push(b'\n');
    respond(&state, &response);

    transport.write_message(b":WAV:DATA?").await.unwrap();
    assert_eq!(transport.read_block(T).await.unwrap(), payload);
    assert_clean(&state);
    // One tag for the query plus one per transfer round.
    let rounds = response.len().div_ceil(1000);
    assert_eq!(state.lock().unwrap().tags.len(), 1 + rounds);
}

#[tokio::test]
async fn transfer_size_that_is_an_exact_multiple_of_the_packet_size() {
    // 52 payload bytes + 12 header bytes fill one 64-byte packet exactly.
    let (mut transport, state) = device(1024, 64);
    let text = vec![b'7'; 51];
    let mut response = text.clone();
    response.push(b'\n');
    respond(&state, &response);
    assert_eq!(transport.read_message(T).await.unwrap(), text);
    assert_clean(&state);
}

#[tokio::test]
async fn tags_increase_and_wrap_past_zero() {
    let (mut transport, state) = device(1024, 512);
    for _ in 0..300 {
        transport.write_message(b"*CLS").await.unwrap();
    }
    let tags = state.lock().unwrap().tags.clone();
    assert_eq!(&tags[..3], &[1, 2, 3]);
    assert_eq!(&tags[253..257], &[254, 255, 1, 2], "zero is skipped");
    assert_clean(&state);
}

#[tokio::test]
async fn consecutive_queries_keep_responses_apart() {
    let (mut transport, state) = device(8, 64);
    for i in 0..20 {
        respond(&state, format!("+{i}.000000E+00\n").as_bytes());
        transport.write_message(b"READ?").await.unwrap();
        assert_eq!(
            transport.read_message(T).await.unwrap(),
            format!("+{i}.000000E+00").as_bytes()
        );
    }
    assert_clean(&state);
}

#[tokio::test]
async fn mismatched_tag_is_rejected() {
    let (mut transport, state) = device(1024, 512);
    state.lock().unwrap().corrupt_tag = true;
    respond(&state, b"1\n");
    assert!(matches!(transport.read_message(T).await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn silent_device_times_out() {
    let (mut transport, _state) = device(1024, 512);
    transport.write_message(b"BOGUS?").await.unwrap();
    assert!(matches!(
        transport.read_message(T).await,
        Err(Error::Timeout(1000))
    ));
}

#[tokio::test]
async fn an_unanswered_query_does_not_block_the_next_one() {
    let (mut transport, state) = device(1024, 512);
    transport.write_message(b"BOGUS?").await.unwrap();
    assert!(transport.read_message(T).await.is_err());
    respond(&state, b"0.05\n");
    transport.write_message(b":CHAN1:SCAL?").await.unwrap();
    assert_eq!(transport.read_message(T).await.unwrap(), b"0.05");
    assert_eq!(state.lock().unwrap().clears, 1);
    assert_clean(&state);
}

#[tokio::test]
async fn text_where_a_block_was_expected() {
    let (mut transport, state) = device(1024, 512);
    respond(&state, b"+1.0\n");
    assert!(matches!(transport.read_block(T).await, Err(Error::Protocol(_))));
}
