//! Synthetic Bus Pirate 5. Only accepts verified BPIO2 status requests.
use bpio2::{
    RequestPacket, ResponsePacket, ResponsePacketArgs, ResponsePacketContents, StatusResponse,
    StatusResponseArgs,
};
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub fn connect() -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(1024);
    tokio::spawn(async move {
        let mut frame = Vec::new();
        while let Ok(byte) = peer.read_u8().await {
            if byte != 0 {
                if frame.len() >= 1024 {
                    return;
                }
                frame.push(byte);
                continue;
            }
            let Ok(bytes) = cobs::decode_vec(&frame) else {
                return;
            };
            let Ok(packet) = flatbuffers::root::<RequestPacket>(&bytes) else {
                return;
            };
            if packet.version_major() != 2
                || packet.minimum_version_minor() != 0
                || packet.contents_as_status_request().is_none()
            {
                return;
            }
            frame.clear();
            if peer.write_all(&response()).await.is_err() {
                return;
            }
        }
    });
    Box::new(host)
}

fn response() -> Vec<u8> {
    let mut b = flatbuffers::FlatBufferBuilder::new();
    let hash = b.create_string("SIMULATED");
    let mode = b.create_string("HiZ");
    let adc = b.create_vector(&[0u32; 8]);
    let status = StatusResponse::create(
        &mut b,
        &StatusResponseArgs {
            version_flatbuffers_major: 2,
            version_hardware_major: 5,
            version_hardware_minor: 10,
            version_firmware_git_hash: Some(hash),
            mode_current: Some(mode),
            adc_mv: Some(adc),
            ..Default::default()
        },
    );
    let packet = ResponsePacket::create(
        &mut b,
        &ResponsePacketArgs {
            contents_type: ResponsePacketContents::StatusResponse,
            contents: Some(status.as_union_value()),
            ..Default::default()
        },
    );
    b.finish(packet, None);
    let mut frame = cobs::encode_vec(b.finished_data());
    frame.push(0);
    frame
}
