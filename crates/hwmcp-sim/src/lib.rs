//! Simulated instruments. They sit behind the normal [`Transport`] trait, so
//! every layer above the wire is exercised exactly as with real hardware.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::scpi::header_matches;
use hwmcp_transport::{block, Transport};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub mod bpio;
pub mod ccdebugger;
pub mod ch9143;
mod dmm;
pub mod dps150;
pub mod fnb58;
pub mod ft4232h;
pub mod fx2logic;
mod lan;
mod png;
pub mod psu;
pub mod robotell;
pub mod rtlsdr;
pub mod saleae;
mod scope;
pub mod ubertooth;
pub mod vna;
pub mod vna2;
pub mod weact;

pub use dmm::SimDmm;
pub use lan::{serve_hislip, serve_vxi11};
pub use scope::SimScope;

/// Models available as `sim://<model>`.
pub const MODELS: &[&str] = &[
    "dmm",
    "scope",
    "psu",
    "vna",
    "vna2",
    "ubertooth",
    "bp5",
    "dps150",
    "fnb58",
    "logic8",
    "logicpro8",
    "logicpro16",
    "logicmso",
    "weact",
    "ft4232h",
    "rtlsdr",
    "fx2logic",
    "ccdebugger",
    "ch9143",
    "robotell",
];

/// A simulated instrument: consumes one program message, may produce a
/// response (text, or a binary block for waveform and screenshot queries).
pub trait Instrument: Send {
    fn handle(&mut self, message: &str) -> Option<Vec<u8>>;
}

/// Create a simulated SCPI instrument by model name. The power supply
/// (Modbus) and the network analyzer (serial shell) are not message based:
/// see [`psu::connect`], [`vna::connect`], [`vna2::connect`], [`ubertooth::connect`], [`bpio::connect`], [`dps150::connect`],
/// [`fnb58::connect`], [`saleae::connect`], [`weact::connect`], [`ft4232h::connect`],
/// [`rtlsdr::connect`], [`ccdebugger::connect`], [`fx2logic::connect`],
/// [`ch9143::connect`] and [`robotell::connect`].
pub fn create(model: &str) -> Result<Box<dyn Instrument>> {
    match model {
        "dmm" => Ok(Box::new(SimDmm::default())),
        "scope" => Ok(Box::new(SimScope::default())),
        other => Err(Error::NotFound(format!(
            "simulated instrument {other:?} (available: {})",
            MODELS.join(", ")
        ))),
    }
}

/// In-process transport to a simulated instrument.
pub struct SimTransport {
    instrument: Box<dyn Instrument>,
    responses: VecDeque<Vec<u8>>,
}

impl SimTransport {
    pub fn new(instrument: Box<dyn Instrument>) -> Self {
        Self {
            instrument,
            responses: VecDeque::new(),
        }
    }
}

#[async_trait]
impl Transport for SimTransport {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(message);
        if let Some(response) = self.instrument.handle(&text) {
            self.responses.push_back(response);
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // A real instrument stays silent when nothing was queried; so do we.
        self.responses
            .pop_front()
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        block::parse(&self.read_message(timeout).await?)
    }
}

/// Serve simulated instruments on a TCP socket, one fresh instrument per connection.
/// Lets other SCPI software, and our own TCP transport, talk to the simulator.
pub async fn serve_tcp(listener: TcpListener, model: &str) -> Result<()> {
    create(model)?; // fail early on an unknown model
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| Error::Transport(format!("accept failed: {e}")))?;
        let mut instrument = create(model)?;
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(mut response) = instrument.handle(&line) {
                    response.push(b'\n');
                    if write.write_all(&response).await.is_err() {
                        break;
                    }
                }
            }
        });
    }
}

/// A scripted instrument for driver tests: answers exact commands with canned
/// replies and records everything it was sent, so a test can assert that a
/// driver emits precisely the commands its descriptor declares.
pub struct Scripted {
    idn: String,
    replies: Vec<(String, Option<Vec<u8>>)>,
    quiet: Vec<(String, String)>,
    errors: VecDeque<String>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Scripted {
    /// `idn` is the full `*IDN?` response, e.g. `"ACME,X1,123,1.0"`.
    pub fn new(idn: &str) -> Self {
        Self {
            idn: idn.to_string(),
            replies: Vec::new(),
            quiet: Vec::new(),
            errors: VecDeque::new(),
            log: Arc::default(),
        }
    }

    /// Answer `command` (compared verbatim) with `reply`.
    pub fn reply(mut self, command: &str, reply: &str) -> Self {
        self.replies
            .push((command.to_string(), Some(reply.as_bytes().to_vec())));
        self
    }

    /// Accept `command` silently, as an instrument does for a valid setting or action.
    pub fn accept(mut self, command: &str) -> Self {
        self.replies.push((command.to_string(), None));
        self
    }

    /// Answer `command` with `reply` once, without logging it: for the queries
    /// a driver sends to identify an instrument that has no `*IDN?`.
    pub fn identity(mut self, command: &str, reply: &str) -> Self {
        self.quiet.push((command.to_string(), reply.to_string()));
        self
    }

    /// Answer `command` with a binary block holding `payload`.
    pub fn reply_block(mut self, command: &str, payload: &[u8]) -> Self {
        self.replies
            .push((command.to_string(), Some(block::encode(payload))));
        self
    }

    /// Shared handle to the list of messages received, excluding housekeeping
    /// (`*IDN?` and error queue reads).
    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.log)
    }
}

impl Instrument for Scripted {
    fn handle(&mut self, message: &str) -> Option<Vec<u8>> {
        if message == "*IDN?" {
            return Some(self.idn.clone().into_bytes());
        }
        if header_matches("SYSTem:ERRor?", message) {
            let entry = self
                .errors
                .pop_front()
                .unwrap_or_else(|| "+0,\"No error\"".into());
            return Some(entry.into_bytes());
        }
        // Identification happens once, at connect; later the same query is an ordinary command.
        if let Some(at) = self.quiet.iter().position(|(command, _)| command == message) {
            return Some(self.quiet.remove(at).1.into_bytes());
        }
        self.log.lock().unwrap().push(message.to_string());
        match self.replies.iter().find(|(command, _)| command == message) {
            Some((_, reply)) => reply.clone(),
            None => {
                self.errors.push_back("-113,\"Undefined header\"".into());
                None
            }
        }
    }
}
