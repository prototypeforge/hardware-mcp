//! A simulated Robotell USB-CAN adapter on a bus with one other member. That
//! one sends a heartbeat, [`HEARTBEAT`] with a counter, ten times a second, and
//! answers each data frame with the same data at an identifier 8 higher, as a
//! car's controllers do. The adapter's filters decide what gets through.
use std::time::Duration;

use hwmcp_protocol::robotell::*;
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const HEARTBEAT: u32 = 0x700;
pub const SERIAL: &str = "53494D000000000000000001";

struct Adapter {
    bitrate: u32,
    retransmit: u8,
    recovery: u8,
    filters: [[u32; 2]; FILTERS as usize],
}

impl Adapter {
    fn passes(&self, frame: &Frame) -> bool {
        self.filters.iter().any(|[id, mask]| {
            id & FILTER_ON != 0
                && (id & FILTER_EXTENDED != 0) == frame.extended
                && (id ^ frame.id) & mask & 0x1FFF_FFFF == 0
        })
    }

    /// Change or read a setting; both are answered with what it is now.
    fn setting(&mut self, frame: &Frame) -> Option<Frame> {
        let word = |at: usize| u32::from_le_bytes(frame.data[at..at + 4].try_into().unwrap());
        let change = !frame.remote;
        let mut data = [0u8; 8];
        match frame.id {
            BITRATE => {
                if change {
                    self.bitrate = word(0);
                }
                data[..4].copy_from_slice(&self.bitrate.to_le_bytes());
                // The real one sends leftovers behind the value.
                data[4..].copy_from_slice(&[0x97, 0x28, 0x00, 0x08]);
            }
            RETRANSMIT | RECOVERY => {
                let setting = if frame.id == RETRANSMIT {
                    &mut self.retransmit
                } else {
                    &mut self.recovery
                };
                if change {
                    *setting = frame.data[0];
                }
                data[0] = *setting;
            }
            SERIAL1 => data.copy_from_slice(b"SIM\0\0\0\0\0"),
            SERIAL2 => data[3] = 1,
            id if (FILTER..FILTER + FILTERS).contains(&id) => {
                let filter = &mut self.filters[(id - FILTER) as usize];
                if change {
                    *filter = [word(0), word(4)];
                }
                data[..4].copy_from_slice(&filter[0].to_le_bytes());
                data[4..].copy_from_slice(&filter[1].to_le_bytes());
            }
            _ => return None,
        }
        Some(Frame {
            data,
            length: 8,
            remote: false,
            ..*frame
        })
    }
}

pub fn connect() -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(16_384);
    tokio::spawn(async move {
        let mut filters = [[0x1FFF_FFFF, 0x1FFF_FFFF]; FILTERS as usize];
        filters[0] = [FILTER_ON, 0];
        filters[1] = [FILTER_ON | FILTER_EXTENDED, 0];
        let mut adapter = Adapter {
            bitrate: 500_000,
            retransmit: 0,
            recovery: 0,
            filters,
        };
        let mut decoder = Decoder::default();
        let mut chunk = [0u8; 1024];
        let mut beat = tokio::time::interval(Duration::from_millis(100));
        let mut count = 0u8;
        loop {
            let mut out = Vec::new();
            tokio::select! {
                read = peer.read(&mut chunk) => {
                    let Ok(n @ 1..) = read else { return };
                    for frame in chunk[..n].iter().filter_map(|b| decoder.feed(*b)).flatten() {
                        if frame.channel == SETTINGS {
                            out.extend(adapter.setting(&frame).iter().flat_map(Frame::packet));
                        } else if !frame.remote {
                            let answer = Frame { id: frame.id + 8, ..frame };
                            if adapter.passes(&answer) {
                                out.extend(answer.packet());
                            }
                        }
                    }
                }
                _ = beat.tick() => {
                    count = count.wrapping_add(1);
                    let heartbeat = Frame {
                        id: HEARTBEAT,
                        data: [count, 0, 0, 0, 0, 0, 0, 0],
                        length: 1,
                        channel: 0,
                        extended: false,
                        remote: false,
                    };
                    if adapter.passes(&heartbeat) {
                        out.extend(heartbeat.packet());
                    }
                }
            }
            if !out.is_empty() && peer.write_all(&out).await.is_err() {
                return;
            }
        }
    });
    Box::new(host)
}

#[cfg(test)]
mod tests {
    use hwmcp_transport::Transport;
    use serde_json::Value;

    use super::*;

    async fn error(f: &mut Facade) -> Option<String> {
        f.write_message(b"SYST:ERR?").await.unwrap();
        let text = String::from_utf8(f.read_message(Duration::ZERO).await.unwrap()).unwrap();
        (!text.starts_with("0,")).then_some(text)
    }

    async fn send(f: &mut Facade, message: &str) {
        f.write_message(message.as_bytes()).await.unwrap();
        assert_eq!(error(f).await, None, "{message}");
    }

    async fn ask(f: &mut Facade, message: &str) -> Value {
        f.write_message(message.as_bytes()).await.unwrap();
        match f.read_message(Duration::ZERO).await {
            Ok(answer) => serde_json::from_slice(&answer).unwrap(),
            Err(_) => panic!("{message}: {:?}", error(f).await),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn frames_go_out_and_come_in_past_the_filters() {
        let mut f = Facade::connect(connect()).await.unwrap();
        // Only the answer to the frame below, not the heartbeat.
        send(&mut f, "FILTER 0 STD 2024 2047").await;
        send(&mut f, "CLEAR").await;
        send(&mut f, "SEND STD 2016 02010C").await;
        let got = ask(&mut f, "RECEIVE? 1 1000").await;
        assert_eq!(got["frames"][0]["id_hex"], "7E8");
        assert_eq!(got["frames"][0]["data"], "02010C");
        assert_eq!(
            ask(&mut f, "RECEIVE? 1 500").await["frames"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        // Extended ones still pass filter 1; a frame may be empty.
        send(&mut f, "SEND EXT 1193046").await;
        let got = ask(&mut f, "RECEIVE? 1 1000").await;
        assert_eq!(
            (&got["frames"][0]["format"], &got["frames"][0]["length"]),
            (&"EXT".into(), &0.into())
        );
        send(&mut f, "FILTER:ALL").await;
        let got = ask(&mut f, "RECEIVE? 3 1000").await;
        let frames = got["frames"].as_array().unwrap();
        assert!(
            frames.len() == 3 && frames.iter().all(|m| m["id"] == HEARTBEAT),
            "{got}"
        );
        let filters = ask(&mut f, "FILTER?").await;
        assert_eq!(
            (filters[0]["mask"].as_u64(), filters[2]["on"].as_bool()),
            (Some(0), Some(false))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn settings_are_changed_and_read_back() {
        let mut f = Facade::connect(connect()).await.unwrap();
        for command in [
            "BITRATE 250000",
            "RETRANSMIT ON",
            "RECOVERY ON",
            "FILTER 5 EXT 256 511",
        ] {
            send(&mut f, command).await;
        }
        let status = ask(&mut f, "STATUS?").await;
        assert_eq!(
            (status["bitrate"].as_u64(), status["damaged"].as_u64()),
            (Some(250_000), Some(0))
        );
        assert!(status["retransmit"] == true && status["recovery"] == true);
        assert_eq!(ask(&mut f, "FILTER?").await[5]["id"], 256);
        send(&mut f, "FILTER 5 OFF").await;
        assert_eq!(ask(&mut f, "FILTER?").await[5]["on"], false);
        f.shut_down().await.unwrap();
        assert!(f.write_message(b"SEND STD 1").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_without_an_adapter_is_not_taken_for_one() {
        let (host, _silent) = tokio::io::duplex(1024);
        let error = Facade::connect(Box::new(host)).await.err().unwrap();
        assert!(error.to_string().contains("no Robotell"), "{error}");
    }
}
