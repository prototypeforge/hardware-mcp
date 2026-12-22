//! A simulated FNIRSI FNB58 with a load drawing 0.25 A at 5.08 V, the current
//! rising and falling by 10 mA once a second. Like the real one it sends four
//! samples every 40 ms once started, and stops 1.5 s after it was last told to
//! keep sending.
use std::time::Duration;

use hwmcp_protocol::fnb58::{readings, report, Sample, INFO, INIT, PER_REPORT, REFRESH, REPORT, START};
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

pub const SERIAL: &str = "SIM";
pub const VOLTS: f64 = 5.08;
pub const AMPS: f64 = 0.25;

const KEEP_SENDING: Duration = Duration::from_millis(1500);

fn sample(n: u64) -> Sample {
    let ripple = if (n / 50).is_multiple_of(2) { 0.01 } else { -0.01 };
    Sample {
        volts: VOLTS,
        amps: AMPS + ripple,
        dplus: 2.7,
        dminus: 2.69,
        celsius: 28.6,
    }
}

pub fn connect() -> BoxStream {
    let (host, peer) = tokio::io::duplex(64 * REPORT);
    let (mut from_host, mut to_host) = tokio::io::split(peer);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(40));
        let mut until: Option<Instant> = None;
        let mut n = 0u64;
        let mut request = [0u8; REPORT];
        loop {
            tokio::select! {
                read = from_host.read_exact(&mut request) => {
                    if read.is_err() {
                        return;
                    }
                    let out = match request[1] {
                        INIT => Some(report(INFO, &[2, 0, 0, 0, 0x3a, 0, 0x76, 0, 0x2f, 0xa5, 1, 0, 0x0e])),
                        START | REFRESH => {
                            until = Some(Instant::now() + KEEP_SENDING);
                            None
                        }
                        _ => None,
                    };
                    if let Some(out) = out {
                        if to_host.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                }
                _ = tick.tick() => {
                    if until.is_some_and(|until| Instant::now() < until) {
                        let samples: [Sample; PER_REPORT] = std::array::from_fn(|i| sample(n + i as u64));
                        n += PER_REPORT as u64;
                        if to_host.write_all(&readings(&samples)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
    Box::new(host)
}
