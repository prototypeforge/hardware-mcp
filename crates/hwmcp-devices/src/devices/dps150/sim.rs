//! A simulated FNIRSI DPS-150. It answers only inside a session, takes what it
//! is sent, sends a reading of its own before every answer like the real one
//! does now and then, and puts the setpoint on the output while it is on, up to
//! 0.15 V below its input. Unlike the real one, the output changes at once.
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const MODEL: &str = "DPS-150";
pub const INPUT_VOLTS: f32 = 20.0;

struct Supply {
    session: bool,
    output: bool,
    /// The full status, kept as the real supply lays it out.
    status: [u8; 139],
}

impl Supply {
    fn new() -> Self {
        let mut s = Self {
            session: false,
            output: false,
            status: [0; 139],
        };
        for (at, value) in [
            (0, INPUT_VOLTS),
            (4, 5.0),
            (8, 1.0),
            (24, 30.0),
            (76, 31.0),
            (80, 5.2),
            (84, 155.0),
            (88, 80.0),
            (92, 5.0),
            (111, INPUT_VOLTS - 0.2),
            (115, 5.1),
        ] {
            s.put(at, value);
        }
        s.status[109] = 1;
        s
    }

    fn put(&mut self, at: usize, value: f32) {
        self.status[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn get(&self, at: usize) -> f32 {
        f32::from_le_bytes(self.status[at..at + 4].try_into().unwrap())
    }

    fn settle(&mut self) {
        // Like the real one, the output stops about 0.15 V below the input.
        let volts = if self.output {
            self.get(4).min(INPUT_VOLTS - 0.15)
        } else {
            0.0
        };
        self.put(12, volts);
        self.status[107] = u8::from(self.output);
    }

    /// What to send back for one frame from the host.
    fn handle(&mut self, start: u8, command: u8, data: &[u8]) -> Vec<u8> {
        match (start, command) {
            (0xC1, 0x00) => {
                self.session = data == [1];
                Vec::new()
            }
            _ if !self.session => Vec::new(),
            (0xA1, 0xDE) => reply(command, MODEL.as_bytes()),
            (0xA1, 0xDF) => reply(command, b"V1.0"),
            (0xA1, 0xE0) => reply(command, b"SIM"),
            (0xA1, 0xFF) => {
                self.settle();
                let mut out = reply(0xC3, &[0; 12]);
                out.extend(reply(command, &self.status.clone()));
                out
            }
            (0xB1, 0xDB) => {
                self.output = data == [1];
                reply(command, data)
            }
            (0xB1, 0xC1 | 0xC2 | 0xD1 | 0xD2 | 0xD3 | 0xD5) if data.len() == 4 => {
                let at = match command {
                    0xC1 => 4,
                    0xC2 => 8,
                    0xD1 => 76,
                    0xD2 => 80,
                    0xD3 => 84,
                    _ => 92,
                };
                let value = f32::from_le_bytes(data.try_into().unwrap());
                self.put(at, value);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

fn reply(command: u8, data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xF0, 0xA1, command, data.len() as u8];
    bytes.extend_from_slice(data);
    bytes.push(
        data.iter()
            .fold(command.wrapping_add(data.len() as u8), |s, b| s.wrapping_add(*b)),
    );
    bytes
}

pub fn connect() -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let mut supply = Supply::new();
        loop {
            let mut head = [0u8; 4];
            if peer.read_exact(&mut head).await.is_err() || head[0] != 0xF1 {
                return;
            }
            let mut rest = vec![0u8; usize::from(head[3]) + 1];
            if peer.read_exact(&mut rest).await.is_err() {
                return;
            }
            let data = &rest[..rest.len() - 1];
            let out = supply.handle(head[1], head[2], data);
            if !out.is_empty() && peer.write_all(&out).await.is_err() {
                return;
            }
        }
    });
    Box::new(host)
}
