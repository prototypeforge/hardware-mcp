//! Simulated instruments served over the LAN instrument protocols, HiSLIP and
//! VXI-11, so those transports can be exercised without hardware. The servers
//! deliberately use small message sizes to force fragmentation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use hwmcp_core::{Error, Result};
use hwmcp_transport::hislip::{self, message, Header, HEADER_LEN};
use hwmcp_transport::vxi11::{self, Reader, Xdr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::{create, Instrument};

/// The largest message the simulated HiSLIP instrument accepts or sends in one piece.
const HISLIP_CHUNK: usize = 256;
/// The largest write the simulated VXI-11 instrument accepts, and the most it returns per read.
const VXI11_CHUNK: usize = 200;

fn accept_error(e: std::io::Error) -> Error {
    Error::Transport(format!("accept failed: {e}"))
}

async fn read_hislip(stream: &mut TcpStream) -> Option<(Header, Vec<u8>)> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).await.ok()?;
    let header = Header::decode(&header).ok()?;
    let mut payload = vec![0; usize::try_from(header.length).ok().filter(|l| *l <= 1 << 24)?];
    stream.read_exact(&mut payload).await.ok()?;
    Some((header, payload))
}

/// Serve simulated instruments over HiSLIP, one fresh instrument per session.
pub async fn serve_hislip(listener: TcpListener, model: &str) -> Result<()> {
    create(model)?; // fail early on an unknown model
    let sessions = Arc::new(AtomicU32::new(1));
    loop {
        let (mut stream, _) = listener.accept().await.map_err(accept_error)?;
        let model = model.to_string();
        let sessions = Arc::clone(&sessions);
        tokio::spawn(async move {
            let Some((first, payload)) = read_hislip(&mut stream).await else {
                return;
            };
            match first.kind {
                message::INITIALIZE => {
                    if payload != b"hislip0" {
                        let refusal = hislip::encode(message::FATAL_ERROR, 3, 0, b"Invalid Init Sequence");
                        let _ = stream.write_all(&refusal).await;
                        return;
                    }
                    let session = sessions.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
                    let reply =
                        hislip::encode(message::INITIALIZE_RESPONSE, 0, (0x0100 << 16) | session, &[]);
                    if stream.write_all(&reply).await.is_ok() {
                        if let Ok(instrument) = create(&model) {
                            hislip_sync(stream, instrument).await;
                        }
                    }
                }
                message::ASYNC_INITIALIZE => {
                    let vendor = u32::from(u16::from_be_bytes(*b"SM"));
                    let reply = hislip::encode(message::ASYNC_INITIALIZE_RESPONSE, 0, vendor, &[]);
                    if stream.write_all(&reply).await.is_err() {
                        return;
                    }
                    while let Some((header, _)) = read_hislip(&mut stream).await {
                        if header.kind == message::ASYNC_MAXIMUM_MESSAGE_SIZE {
                            let size = (HISLIP_CHUNK as u64).to_be_bytes();
                            let reply =
                                hislip::encode(message::ASYNC_MAXIMUM_MESSAGE_SIZE_RESPONSE, 0, 0, &size);
                            if stream.write_all(&reply).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                _ => {
                    let refusal = hislip::encode(message::FATAL_ERROR, 2, 0, b"Invalid Init Sequence");
                    let _ = stream.write_all(&refusal).await;
                }
            }
        });
    }
}

async fn hislip_sync(mut stream: TcpStream, mut instrument: Box<dyn Instrument>) {
    let mut program = Vec::new();
    while let Some((header, payload)) = read_hislip(&mut stream).await {
        if payload.len() > HISLIP_CHUNK {
            let refusal = hislip::encode(message::ERROR, 2, 0, b"Message too large");
            let _ = stream.write_all(&refusal).await;
            program.clear();
            continue;
        }
        match header.kind {
            message::DATA => program.extend_from_slice(&payload),
            message::DATA_END => {
                program.extend_from_slice(&payload);
                let text = String::from_utf8_lossy(&program).into_owned();
                program.clear();
                let Some(mut response) = instrument.handle(text.trim_end()) else {
                    continue;
                };
                response.push(b'\n');
                let mut out = Vec::new();
                let mut chunks = response.chunks(HISLIP_CHUNK).peekable();
                while let Some(chunk) = chunks.next() {
                    if chunks.peek().is_some() {
                        // Intermediate pieces may carry an unspecified id.
                        out.extend(hislip::encode(message::DATA, 0, 0xffff_ffff, chunk));
                    } else {
                        out.extend(hislip::encode(message::DATA_END, 0, header.parameter, chunk));
                    }
                }
                if stream.write_all(&out).await.is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

/// One RPC call as received: transaction id, program, procedure and arguments.
async fn read_call(stream: &mut TcpStream) -> Option<(u32, u32, u32, Vec<u8>)> {
    let mut record = Vec::new();
    loop {
        let mark = stream.read_u32().await.ok()?;
        let length = (mark & 0x7fff_ffff) as usize;
        if record.len() + length > 1 << 24 {
            return None;
        }
        let start = record.len();
        record.resize(start + length, 0);
        stream.read_exact(&mut record[start..]).await.ok()?;
        if mark & 0x8000_0000 != 0 {
            break;
        }
    }
    let mut reader = Reader(&record);
    let xid = reader.u32().ok()?;
    let (kind, rpc_version, program) = (reader.u32().ok()?, reader.u32().ok()?, reader.u32().ok()?);
    let (_version, procedure) = (reader.u32().ok()?, reader.u32().ok()?);
    for _ in 0..2 {
        reader.u32().ok()?; // credentials, then verifier
        reader.opaque().ok()?;
    }
    (kind == 0 && rpc_version == 2).then(|| (xid, program, procedure, reader.0.to_vec()))
}

async fn send_reply(stream: &mut TcpStream, xid: u32, results: Xdr) -> bool {
    let mut body = Xdr::default().u32(xid).u32(1).u32(0).u32(0).u32(0).u32(0).0;
    body.extend_from_slice(&results.0);
    let mut record = (0x8000_0000 | body.len() as u32).to_be_bytes().to_vec();
    record.extend_from_slice(&body);
    stream.write_all(&record).await.is_ok()
}

/// Serve simulated instruments over VXI-11. `portmap` plays the portmapper
/// (port 111 on a real instrument) and points clients at `core`.
pub async fn serve_vxi11(portmap: TcpListener, core: TcpListener, model: &str) -> Result<()> {
    create(model)?;
    let core_port = core
        .local_addr()
        .map_err(|e| Error::Transport(e.to_string()))?
        .port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = portmap.accept().await {
            tokio::spawn(async move {
                while let Some((xid, program, procedure, args)) = read_call(&mut stream).await {
                    let wanted = Reader(&args).u32().unwrap_or(0);
                    let known = program == vxi11::PORTMAP_PROGRAM
                        && procedure == vxi11::PORTMAP_GETPORT
                        && wanted == vxi11::CORE_PROGRAM;
                    let port = if known { u32::from(core_port) } else { 0 };
                    if !send_reply(&mut stream, xid, Xdr::default().u32(port)).await {
                        return;
                    }
                }
            });
        }
    });
    loop {
        let (stream, _) = core.accept().await.map_err(accept_error)?;
        let instrument = create(model)?;
        tokio::spawn(vxi11_core(stream, instrument));
    }
}

async fn vxi11_core(mut stream: TcpStream, mut instrument: Box<dyn Instrument>) {
    const LINK: u32 = 7;
    let mut linked = false;
    let mut program = Vec::new();
    let mut responses: VecDeque<Vec<u8>> = VecDeque::new();
    while let Some((xid, _, procedure, args)) = read_call(&mut stream).await {
        let mut reader = Reader(&args);
        let results = match procedure {
            vxi11::CREATE_LINK => {
                let device = (|| {
                    reader.u32().ok()?;
                    reader.u32().ok()?;
                    reader.u32().ok()?;
                    reader.opaque().ok()
                })();
                if device.as_deref() == Some(b"inst0") {
                    linked = true;
                    Xdr::default().u32(0).u32(LINK).u32(0).u32(VXI11_CHUNK as u32)
                } else {
                    // Error 3: device not accessible.
                    Xdr::default().u32(3).u32(0).u32(0).u32(0)
                }
            }
            _ if !linked || reader.u32().ok() != Some(LINK) => Xdr::default().u32(4).u32(0),
            vxi11::DEVICE_WRITE => {
                let parsed = (|| {
                    reader.u32().ok()?;
                    reader.u32().ok()?;
                    let flags = reader.u32().ok()?;
                    Some((flags, reader.opaque().ok()?))
                })();
                match parsed {
                    Some((_, data)) if data.len() > VXI11_CHUNK => Xdr::default().u32(5).u32(0),
                    Some((flags, data)) => {
                        program.extend_from_slice(&data);
                        if flags & vxi11::FLAG_END != 0 {
                            let text = String::from_utf8_lossy(&program).into_owned();
                            program.clear();
                            if let Some(mut response) = instrument.handle(text.trim_end()) {
                                response.push(b'\n');
                                responses.push_back(response);
                            }
                        }
                        Xdr::default().u32(0).u32(data.len() as u32)
                    }
                    None => Xdr::default().u32(5).u32(0),
                }
            }
            vxi11::DEVICE_READ => {
                let requested = reader.u32().unwrap_or(0) as usize;
                match responses.front_mut() {
                    None => Xdr::default().u32(vxi11::ERROR_IO_TIMEOUT).u32(0).opaque(&[]),
                    Some(response) => {
                        let take = response.len().min(requested).min(VXI11_CHUNK);
                        let piece: Vec<u8> = response.drain(..take).collect();
                        let reason = if response.is_empty() {
                            responses.pop_front();
                            vxi11::REASON_END
                        } else {
                            vxi11::REASON_REQCNT
                        };
                        Xdr::default().u32(0).u32(reason).opaque(&piece)
                    }
                }
            }
            vxi11::DESTROY_LINK => {
                linked = false;
                Xdr::default().u32(0)
            }
            // Error 8: operation not supported.
            _ => Xdr::default().u32(8),
        };
        if !send_reply(&mut stream, xid, results).await {
            return;
        }
    }
}
