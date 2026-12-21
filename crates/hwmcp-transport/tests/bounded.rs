//! A peer that misbehaves must not be able to keep a read or a write going
//! for ever. Each of these ran until the test's own timeout before its fix.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_transport::usbtmc::{BulkPipe, UsbtmcTransport};
use hwmcp_transport::{write_all_within, Transport, Vxi11Transport, WRITE_TIMEOUT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// How long a test waits before calling it a hang.
const HANG: Duration = Duration::from_secs(3);

/// A VXI-11 server (portmapper and core channel) whose `device_read` answers
/// with `read_reply` (error, reason, then the data as an XDR opaque) after `read_delay`.
async fn vxi11_server(read_reply: &'static [u32], read_delay: Duration) -> (u16, Arc<AtomicUsize>) {
    let core = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_port = u32::from(core.local_addr().unwrap().port());
    let portmapper = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let portmapper_port = portmapper.local_addr().unwrap().port();
    let reads = Arc::new(AtomicUsize::new(0));
    for listener in [portmapper, core] {
        let reads = Arc::clone(&reads);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let reads = Arc::clone(&reads);
                tokio::spawn(async move {
                    while let Ok(mark) = socket.read_u32().await {
                        let mut call = vec![0u8; (mark & 0x7fff_ffff) as usize];
                        if socket.read_exact(&mut call).await.is_err() {
                            break;
                        }
                        let procedure = u32::from_be_bytes(call[20..24].try_into().unwrap());
                        let results: Vec<u32> = match procedure {
                            3 => vec![core_port],      // portmapper GETPORT
                            10 => vec![0, 1, 0, 1024], // create_link
                            11 => vec![0, 0],          // device_write
                            12 => {
                                reads.fetch_add(1, Ordering::Relaxed);
                                tokio::time::sleep(read_delay).await;
                                read_reply.to_vec()
                            }
                            _ => vec![0],
                        };
                        // xid, REPLY, MSG_ACCEPTED, no verifier (two words), SUCCESS.
                        let mut reply = call[0..4].to_vec();
                        for word in [1u32, 0, 0, 0, 0].into_iter().chain(results) {
                            reply.extend_from_slice(&word.to_be_bytes());
                        }
                        let mut record = (0x8000_0000u32 | reply.len() as u32).to_be_bytes().to_vec();
                        record.extend_from_slice(&reply);
                        if socket.write_all(&record).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
    }
    (portmapper_port, reads)
}

#[tokio::test]
async fn vxi11_read_that_brings_neither_data_nor_an_end_is_an_error() {
    let (port, reads) = vxi11_server(&[0, 0, 0], Duration::ZERO).await;
    let mut transport = Vxi11Transport::connect("127.0.0.1", port, "inst0").await.unwrap();
    transport.write_message(b"*IDN?").await.unwrap();
    let read = tokio::time::timeout(HANG, transport.read_message(Duration::from_millis(100)))
        .await
        .expect("the read ends");
    assert!(
        matches!(&read, Err(Error::Protocol(why)) if why.contains("no data")),
        "{read:?}"
    );
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "it was not asked again and again"
    );
    std::mem::forget(transport);
}

/// A response that trickles in must end at the caller's timeout, not at the
/// timeout times the number of rounds.
#[tokio::test]
async fn vxi11_read_has_one_deadline_for_all_its_rounds() {
    // One data byte per round ("x" as a 1-byte opaque, padded to a word), never the end flag.
    let one_byte = &[0, 0, 1, 0x7800_0000];
    let (port, reads) = vxi11_server(one_byte, Duration::from_millis(60)).await;
    let mut transport = Vxi11Transport::connect("127.0.0.1", port, "inst0").await.unwrap();
    transport.write_message(b"*IDN?").await.unwrap();
    let read = tokio::time::timeout(HANG, transport.read_message(Duration::from_millis(250)))
        .await
        .expect("the read ends");
    assert!(matches!(read, Err(Error::Timeout(250))), "{read:?}");
    assert!(
        reads.load(Ordering::Relaxed) <= 6,
        "{} rounds",
        reads.load(Ordering::Relaxed)
    );
    std::mem::forget(transport);
}

/// A USB pipe whose device answers every request with `size` bytes of data and no end of message.
struct NeverEnds {
    tag: u8,
    size: u8,
    reads: Arc<AtomicUsize>,
    delay: Duration,
}

#[async_trait::async_trait]
impl BulkPipe for NeverEnds {
    async fn write(&mut self, data: &[u8], _timeout: Duration) -> hwmcp_core::Result<()> {
        self.tag = data[1];
        Ok(())
    }

    async fn read(&mut self, _timeout: Duration) -> hwmcp_core::Result<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(self.delay).await;
        // DEV_DEP_MSG_IN, tag, inverse tag, reserved, TransferSize (little endian),
        // attributes without EOM, reserved; then the data, padded to four bytes.
        let mut transfer = vec![2, self.tag, !self.tag, 0, self.size, 0, 0, 0, 0, 0, 0, 0];
        transfer.extend(std::iter::repeat_n(b'x', usize::from(self.size)));
        transfer.resize(transfer.len().next_multiple_of(4), 0);
        Ok(transfer)
    }
}

#[tokio::test]
async fn usbtmc_empty_transfer_that_does_not_end_the_message_is_an_error() {
    let reads = Arc::new(AtomicUsize::new(0));
    let pipe = NeverEnds {
        tag: 0,
        size: 0,
        reads: Arc::clone(&reads),
        delay: Duration::ZERO,
    };
    let mut transport = UsbtmcTransport::new(pipe);
    let read = tokio::time::timeout(HANG, transport.read_message(Duration::from_millis(100)))
        .await
        .expect("the read ends");
    assert!(
        matches!(&read, Err(Error::Protocol(why)) if why.contains("empty transfer")),
        "{read:?}"
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn usbtmc_read_has_one_deadline_for_all_its_transfers() {
    let reads = Arc::new(AtomicUsize::new(0));
    let pipe = NeverEnds {
        tag: 0,
        size: 4,
        reads: Arc::clone(&reads),
        delay: Duration::from_millis(60),
    };
    let mut transport = UsbtmcTransport::new(pipe);
    let read = tokio::time::timeout(HANG, transport.read_message(Duration::from_millis(250)))
        .await
        .expect("the read ends");
    assert!(matches!(read, Err(Error::Timeout(250))), "{read:?}");
    assert!(
        reads.load(Ordering::Relaxed) <= 6,
        "{} transfers",
        reads.load(Ordering::Relaxed)
    );
}

/// A peer that stops reading: once the buffers are full a write would wait for good.
#[tokio::test(start_paused = true)]
async fn a_write_to_a_peer_that_stopped_reading_gives_up() {
    let (mut ours, _theirs_never_reads) = tokio::io::duplex(64);
    let started = tokio::time::Instant::now();
    let error = write_all_within(&mut ours, &[0u8; 4096]).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("stopped accepting data"), "{error}");
    assert_eq!(started.elapsed(), WRITE_TIMEOUT);
    // A peer that reads is not affected.
    let (mut ours, mut theirs) = tokio::io::duplex(64);
    let reader = tokio::spawn(async move {
        let mut all = Vec::new();
        theirs.read_to_end(&mut all).await.unwrap();
        all.len()
    });
    write_all_within(&mut ours, &[0u8; 4096]).await.unwrap();
    drop(ours);
    assert_eq!(reader.await.unwrap(), 4096);
}
