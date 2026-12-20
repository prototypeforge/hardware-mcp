//! Bus Pirate 5 status-only BPIO2 adapter. The facade never forwards caller bytes.
use std::time::Duration;

use async_trait::async_trait;
use bpio2::{RequestPacket, RequestPacketArgs, RequestPacketContents, ResponsePacket, StatusRequest};
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

// Local cap for an encoded status response, including the zero delimiter.
const LIMIT: usize = 1024;

pub fn allowed(command: &str) -> bool {
    matches!(
        command,
        "MODEL?" | "FW?" | "DEVICE?" | "PROTOCOL?" | "PINS?" | "POWER?"
    )
}

fn request() -> Vec<u8> {
    let mut b = flatbuffers::FlatBufferBuilder::new();
    // An absent query vector selects all status groups on firmware 2deb6a4.
    let status = StatusRequest::create(&mut b, &Default::default());
    let packet = RequestPacket::create(
        &mut b,
        &RequestPacketArgs {
            version_major: 2,
            minimum_version_minor: 0,
            contents_type: RequestPacketContents::StatusRequest,
            contents: Some(status.as_union_value()),
        },
    );
    b.finish(packet, None);
    let mut frame = cobs::encode_vec(b.finished_data());
    frame.push(0);
    frame
}

fn decode(frame: &[u8]) -> Result<Value> {
    let bytes = cobs::decode_vec(frame).map_err(|_| Error::Protocol("invalid BPIO2 COBS frame".into()))?;
    let packet = flatbuffers::root::<ResponsePacket>(&bytes)
        .map_err(|e| Error::Protocol(format!("invalid BPIO2 packet: {e}")))?;
    if let Some(error) = packet.error() {
        return Err(Error::Protocol(format!("BPIO2: {error}")));
    }
    // Reject all data (including async packets) and configuration responses.
    let s = packet
        .contents_as_status_response()
        .ok_or_else(|| Error::Protocol(format!("expected status, received {:?}", packet.contents_type())))?;
    if let Some(error) = s.error() {
        return Err(Error::Protocol(format!("BPIO2 status: {error}")));
    }
    if s.version_flatbuffers_major() != 2 || s.version_hardware_major() != 5 {
        return Err(Error::Unsupported(format!(
            "expected Bus Pirate 5 / BPIO2, got hardware {} / protocol {}.{}",
            s.version_hardware_major(),
            s.version_flatbuffers_major(),
            s.version_flatbuffers_minor()
        )));
    }
    Ok(json!({
        "protocol": format!("2.{}", s.version_flatbuffers_minor()),
        "model": format!("Bus Pirate 5 REV{}", s.version_hardware_minor()),
        "firmware": s.version_firmware_git_hash(),
        "build_date": s.version_firmware_date(),
        "mode": s.mode_current(),
        "pins": {
            "labels": s.mode_pin_labels().map(|v| v.iter().collect::<Vec<_>>()),
            "direction_mask": s.io_direction(),
            "value_mask": s.io_value(),
            "pullups": s.pullup_enabled(),
            "adc_mv": s.adc_mv().map(|v| v.iter().collect::<Vec<_>>())
        },
        "power": {
            "enabled": s.psu_enabled(),
            "set_mv": s.psu_set_mv(),
            "set_ma": s.psu_set_ma(),
            "measured_mv": s.psu_measured_mv(),
            "measured_ma": s.psu_measured_ma(),
            "error": s.psu_current_error()
        }
    }))
}

fn transport(e: std::io::Error) -> Error {
    Error::Transport(e.to_string())
}

async fn exchange(stream: &mut BoxStream) -> Result<Value> {
    let mut frame = [0u8; LIMIT];
    // No transaction IDs. Never consume queued bytes as a new answer.
    if let Ok(result) = timeout(Duration::from_millis(2), stream.read(&mut frame)).await {
        result.map_err(transport)?;
        return Err(Error::Protocol("BPIO2 disconnected or unsolicited input".into()));
    }
    stream.write_all(&request()).await.map_err(transport)?;
    let mut used = 0;
    while used < LIMIT {
        let n = stream.read(&mut frame[used..]).await.map_err(transport)?;
        if n == 0 {
            return Err(Error::Transport("BPIO2 disconnected".into()));
        }
        if let Some(end) = frame[used..used + n].iter().position(|&b| b == 0) {
            if end + 1 != n {
                return Err(Error::Protocol("unsolicited bytes after BPIO2 reply".into()));
            }
            return decode(&frame[..used + end]);
        }
        used += n;
    }
    Err(Error::Protocol("oversized BPIO2 frame".into()))
}

pub struct Facade {
    stream: Option<BoxStream>,
    patience: Duration,
    identity: Value,
    response: Option<Vec<u8>>,
}

impl Facade {
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let mut f = Self {
            stream: Some(stream),
            patience,
            identity: Value::Null,
            response: None,
        };
        f.identity = f.status().await?;
        Ok(f)
    }

    async fn status(&mut self) -> Result<Value> {
        // Drop the link on cancellation, timeout or malformed input. A late reply
        // cannot be distinguished from the next successful status.
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| Error::Transport("reconnect BPIO2 after a failed exchange".into()))?;
        let result = timeout(self.patience, exchange(&mut stream))
            .await
            .map_err(|_| Error::Timeout(self.patience.as_millis() as u64))??;
        self.stream = Some(stream);
        Ok(result)
    }
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let command = std::str::from_utf8(message).unwrap_or_default();
        if !allowed(command) || self.response.is_some() {
            return Err(Error::Unsupported("expected one BPIO2 status query".into()));
        }
        let answer = match command {
            "MODEL?" => self.identity["model"].as_str().unwrap_or_default().to_owned(),
            "FW?" => self.identity["firmware"]
                .as_str()
                .unwrap_or("unavailable")
                .to_owned(),
            "DEVICE?" => self.status().await?.to_string(),
            _ => self.status().await?[command.trim_end_matches('?').to_ascii_lowercase()].to_string(),
        };
        self.response = Some(answer.into_bytes());
        Ok(())
    }
    async fn read_message(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        self.response
            .take()
            .ok_or_else(|| Error::Protocol("no pending BPIO2 reply".into()))
    }
    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("no BPIO2 block access".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bpio2::{
        DataResponse, ResponsePacketArgs, ResponsePacketContents, StatusResponse, StatusResponseArgs,
    };
    use tokio::io::{duplex, DuplexStream};

    const QUICK: Duration = Duration::from_secs(1);

    fn reply(case: &str) -> Vec<u8> {
        let mut b = flatbuffers::FlatBufferBuilder::new();
        let err = b.create_string("rejected");
        let (kind, body) = if case == "data" {
            (
                ResponsePacketContents::DataResponse,
                DataResponse::create(&mut b, &Default::default()).as_union_value(),
            )
        } else {
            let s = StatusResponse::create(
                &mut b,
                &StatusResponseArgs {
                    version_flatbuffers_major: if case == "version" { 3 } else { 2 },
                    version_hardware_major: if case == "hardware" { 6 } else { 5 },
                    error: (case == "status").then_some(err),
                    psu_measured_mv: 3210,
                    io_value: 42,
                    ..Default::default()
                },
            );
            (ResponsePacketContents::StatusResponse, s.as_union_value())
        };
        let p = ResponsePacket::create(
            &mut b,
            &ResponsePacketArgs {
                contents_type: kind,
                contents: Some(body),
                error: (case == "packet").then_some(err),
            },
        );
        b.finish(p, None);
        let mut frame = cobs::encode_vec(b.finished_data());
        frame.push(0);
        frame
    }

    async fn expect_status(peer: &mut DuplexStream) {
        let mut frame = Vec::new();
        loop {
            let byte = peer.read_u8().await.unwrap();
            if byte == 0 {
                break;
            }
            frame.push(byte);
        }
        let bytes = cobs::decode_vec(&frame).unwrap();
        let p = flatbuffers::root::<RequestPacket>(&bytes).unwrap();
        assert_eq!((p.version_major(), p.minimum_version_minor()), (2, 0));
        assert!(p.contents_as_status_request().unwrap().query().is_none());
    }

    #[tokio::test]
    async fn fragmented_status_only_even_after_denied_writes() {
        let (host, mut peer) = duplex(7);
        let device = tokio::spawn(async move {
            for _ in 0..2 {
                expect_status(&mut peer).await;
                peer.write_all(&reply("ok")).await.unwrap();
            }
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        for bad in ["CONFIG", "DATA?", "DEVICE?;*RST", "POWER? 1", "raw", "*RST"] {
            assert!(f.write_message(bad.as_bytes()).await.is_err());
        }
        f.write_message(b"DEVICE?").await.unwrap();
        let v: Value = serde_json::from_slice(&f.read_message(QUICK).await.unwrap()).unwrap();
        assert_eq!(v["power"]["measured_mv"], 3210);
        assert_eq!(v["pins"]["value_mask"], 42);
        drop(f);
        device.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_and_coalesced_replies() {
        let valid = reply("ok");
        for bad in [
            vec![8, 1, 0],
            vec![1, 0],
            vec![1; LIMIT],
            [valid.clone(), valid].concat(),
            reply("version"),
            reply("hardware"),
            reply("data"),
            reply("status"),
            reply("packet"),
        ] {
            let (host, mut peer) = duplex(LIMIT * 2);
            let device = tokio::spawn(async move {
                expect_status(&mut peer).await;
                peer.write_all(&bad).await.unwrap();
            });
            let err = Facade::connect(Box::new(host), QUICK).await.err().unwrap();
            assert!(matches!(err, Error::Protocol(_) | Error::Unsupported(_)), "{err}");
            device.await.unwrap();
        }
    }

    #[tokio::test]
    async fn unsolicited_and_disconnected_endpoints_fail_closed() {
        let (host, mut peer) = duplex(512);
        peer.write_all(&reply("ok")).await.unwrap();
        assert!(Facade::connect(Box::new(host), QUICK).await.is_err());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
        });
        assert!(matches!(
            Facade::connect(Box::new(host), QUICK).await,
            Err(Error::Transport(_))
        ));
        device.await.unwrap();
    }

    #[tokio::test]
    async fn late_reply_cannot_reach_the_next_query() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&reply("ok")).await.unwrap();
            expect_status(&mut peer).await;
            peer
        });
        let mut f = Facade::connect(Box::new(host), QUICK).await.unwrap();
        f.patience = Duration::from_millis(100);
        assert!(matches!(f.write_message(b"PINS?").await, Err(Error::Timeout(_))));
        let mut peer = device.await.unwrap();
        assert!(peer.write_all(&reply("ok")).await.is_err());
        assert!(matches!(
            f.write_message(b"POWER?").await,
            Err(Error::Transport(_))
        ));
    }
}
