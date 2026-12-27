//! A simulated Fichero D11s. It answers the commands the real one is known to
//! answer, and keeps what it was told to print. Like the real one it prints
//! nothing unless the print was enabled first, and where it would report a
//! finished label it reports a fault instead when one is set.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

pub const MODEL: &str = "D11s";
pub const FIRMWARE: &str = "2.4.6";
pub const SERIAL: &str = "SIM0D11S0001";

/// One printed label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printed {
    /// Rows of 96 dots, 12 bytes a row.
    pub rows: Vec<u8>,
    pub density: u8,
    pub paper: u8,
}

/// The state of the simulated printer, for tests to set and to look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printer {
    /// What `10 FF 40` answers.
    pub status: u8,
    pub battery: u8,
    pub density: u8,
    pub paper: u8,
    pub shutdown_minutes: u16,
    pub printed: Vec<Printed>,
    /// Form feeds taken.
    pub fed: u32,
    /// Raster bytes taken, printed or not.
    pub raster_bytes: usize,
    /// Report this fault in place of the next finished label.
    pub fails_with: Option<u8>,
    /// Send every answer again 100 ms later, as a late duplicate would arrive.
    pub says_twice: bool,
    enabled: bool,
    pending: Option<Vec<u8>>,
}

impl Default for Printer {
    fn default() -> Self {
        Self {
            status: 0,
            battery: 86,
            density: 1,
            paper: 0,
            shutdown_minutes: 20,
            printed: Vec::new(),
            fed: 0,
            raster_bytes: 0,
            fails_with: None,
            says_twice: false,
            enabled: false,
            pending: None,
        }
    }
}

async fn byte(peer: &mut DuplexStream) -> Option<u8> {
    peer.read_u8().await.ok()
}

/// Read one command and act on it. `None`: the host is gone or sent something unknown.
async fn serve_one(peer: &mut DuplexStream, printer: &Mutex<Printer>) -> Option<Vec<u8>> {
    let answer = match byte(peer).await? {
        // Wake-up padding.
        0x00 => Vec::new(),
        0x10 => {
            if byte(peer).await? != 0xFF {
                return None;
            }
            match byte(peer).await? {
                0x20 => match byte(peer).await? {
                    0xF0 => MODEL.into(),
                    0xF1 => FIRMWARE.into(),
                    0xF2 => SERIAL.into(),
                    0xEF => "V1.00".into(),
                    _ => Vec::new(),
                },
                0x50 => {
                    byte(peer).await?;
                    vec![0x00, printer.lock().unwrap().battery]
                }
                0x40 => vec![printer.lock().unwrap().status],
                0x13 => printer.lock().unwrap().shutdown_minutes.to_be_bytes().to_vec(),
                0x10 => {
                    byte(peer).await?;
                    printer.lock().unwrap().density = byte(peer).await?;
                    b"OK".to_vec()
                }
                0x84 => {
                    printer.lock().unwrap().paper = byte(peer).await?;
                    b"OK".to_vec()
                }
                0x12 => {
                    let minutes = u16::from_be_bytes([byte(peer).await?, byte(peer).await?]);
                    printer.lock().unwrap().shutdown_minutes = minutes;
                    b"OK".to_vec()
                }
                0xFE => match byte(peer).await? {
                    0x01 => {
                        printer.lock().unwrap().enabled = true;
                        Vec::new()
                    }
                    0x45 => {
                        let mut p = printer.lock().unwrap();
                        let image = p.pending.take();
                        p.enabled = false;
                        match (p.fails_with.take(), image) {
                            (Some(fault), _) => vec![0xFF, fault],
                            (None, Some(rows)) => {
                                let (density, paper) = (p.density, p.paper);
                                p.printed.push(Printed { rows, density, paper });
                                vec![0xAA]
                            }
                            // Nothing was printed: the real one reports the end all the same.
                            (None, None) => vec![0xAA],
                        }
                    }
                    _ => Vec::new(),
                },
                _ => return None,
            }
        }
        0x1D => match byte(peer).await? {
            0x0C => {
                printer.lock().unwrap().fed += 1;
                Vec::new()
            }
            0x76 => {
                let mut head = [0u8; 6];
                peer.read_exact(&mut head).await.ok()?;
                let width = usize::from(u16::from_le_bytes([head[2], head[3]]));
                let rows = usize::from(u16::from_le_bytes([head[4], head[5]]));
                let mut image = vec![0u8; width * rows];
                peer.read_exact(&mut image).await.ok()?;
                let mut p = printer.lock().unwrap();
                p.raster_bytes += image.len();
                if p.enabled && head[0] == 0x30 && width == 12 {
                    p.pending = Some(image);
                }
                Vec::new()
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(answer)
}

/// A simulated printer whose state the caller can set and look at.
pub fn connect_to(printer: Arc<Mutex<Printer>>) -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(16 * 1024);
    tokio::spawn(async move {
        while let Some(answer) = serve_one(&mut peer, &printer).await {
            if answer.is_empty() {
                continue;
            }
            if peer.write_all(&answer).await.is_err() {
                return;
            }
            if printer.lock().unwrap().says_twice {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if peer.write_all(&answer).await.is_err() {
                    return;
                }
            }
        }
    });
    Box::new(host)
}

pub fn connect() -> BoxStream {
    connect_to(Arc::new(Mutex::new(Printer::default())))
}
