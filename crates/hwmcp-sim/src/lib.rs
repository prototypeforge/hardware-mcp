//! Simulated instruments. They sit behind the normal [`Transport`] trait, so
//! every layer above the wire is exercised exactly as with real hardware.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::scpi::header_matches;
use hwmcp_transport::Transport;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Models available as `sim://<model>`.
pub const MODELS: &[&str] = &["dmm"];

/// A simulated instrument: consumes one program message, may produce a response.
pub trait Instrument: Send {
    fn handle(&mut self, message: &str) -> Option<String>;
}

/// Create a simulated instrument by model name.
pub fn create(model: &str) -> Result<Box<dyn Instrument>> {
    match model {
        "dmm" => Ok(Box::new(SimDmm::default())),
        other => Err(Error::NotFound(format!(
            "simulated instrument {other:?} (available: {})",
            MODELS.join(", ")
        ))),
    }
}

/// In-process transport to a simulated instrument.
pub struct SimTransport {
    instrument: Box<dyn Instrument>,
    responses: VecDeque<String>,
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
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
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
                    response.push('\n');
                    if write.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
    }
}

/// A bench multimeter looking at a 3.3 V rail.
pub struct SimDmm {
    errors: VecDeque<(i32, &'static str)>,
    noise: u32,
}

impl Default for SimDmm {
    fn default() -> Self {
        Self {
            errors: VecDeque::new(),
            noise: 0x2545_F491,
        }
    }
}

impl SimDmm {
    /// Deterministic noise in [-1, 1): readings wobble like a real meter but tests stay reproducible.
    fn noise(&mut self) -> f64 {
        self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.noise >> 8) / f64::from(1u32 << 23) - 1.0
    }

    fn reading(&mut self, nominal: f64, relative_noise: f64) -> String {
        let value = nominal * (1.0 + relative_noise * self.noise());
        format!("{value:+.8E}")
    }

    fn handle_one(&mut self, command: &str) -> Option<String> {
        let header = command.split_whitespace().next()?;
        let is = |pattern: &str| header_matches(pattern, header);

        if is("*IDN?") {
            Some("hardware-mcp,SIM-DMM,SIM0001,0.1".into())
        } else if is("*OPC?") {
            Some("1".into())
        } else if is("*RST") || is("*WAI") {
            None
        } else if is("*CLS") {
            self.errors.clear();
            None
        } else if is("SYSTem:ERRor?") || is("SYSTem:ERRor:NEXT?") {
            Some(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{message}\""),
                None => "+0,\"No error\"".into(),
            })
        } else if is("MEASure:VOLTage:DC?") || is("MEASure:VOLTage?") {
            Some(self.reading(3.3, 2e-4))
        } else if is("MEASure:VOLTage:AC?") {
            Some(self.reading(0.0021, 5e-2))
        } else if is("MEASure:CURRent:DC?") || is("MEASure:CURRent?") {
            Some(self.reading(0.1234, 5e-4))
        } else if is("MEASure:RESistance?") {
            Some(self.reading(9_985.0, 1e-4))
        } else if is("MEASure:FREQuency?") {
            Some(self.reading(1_000.0, 1e-6))
        } else {
            // Same behavior as real instruments: queue the error, stay silent.
            self.errors.push_back((-113, "Undefined header"));
            None
        }
    }
}

impl Instrument for SimDmm {
    fn handle(&mut self, message: &str) -> Option<String> {
        // A program message may hold several commands; their responses are joined with ';'.
        let responses: Vec<String> = message
            .split(';')
            .filter_map(|command| self.handle_one(command.trim()))
            .collect();
        (!responses.is_empty()).then(|| responses.join(";"))
    }
}

/// A scripted instrument for driver tests: answers exact commands with canned
/// replies and records everything it was sent, so a test can assert that a
/// driver emits precisely the commands its descriptor declares.
pub struct Scripted {
    idn: String,
    replies: Vec<(String, String)>,
    errors: VecDeque<String>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Scripted {
    /// `idn` is the full `*IDN?` response, e.g. `"ACME,X1,123,1.0"`.
    pub fn new(idn: &str) -> Self {
        Self {
            idn: idn.to_string(),
            replies: Vec::new(),
            errors: VecDeque::new(),
            log: Arc::default(),
        }
    }

    /// Answer `command` (compared verbatim) with `reply`.
    pub fn reply(mut self, command: &str, reply: &str) -> Self {
        self.replies.push((command.to_string(), reply.to_string()));
        self
    }

    /// Shared handle to the list of messages received, excluding housekeeping
    /// (`*IDN?` and error queue reads).
    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.log)
    }
}

impl Instrument for Scripted {
    fn handle(&mut self, message: &str) -> Option<String> {
        if message == "*IDN?" {
            return Some(self.idn.clone());
        }
        if header_matches("SYSTem:ERRor?", message) {
            return Some(
                self.errors
                    .pop_front()
                    .unwrap_or_else(|| "+0,\"No error\"".into()),
            );
        }
        self.log.lock().unwrap().push(message.to_string());
        match self.replies.iter().find(|(command, _)| command == message) {
            Some((_, reply)) => Some(reply.clone()),
            None => {
                self.errors.push_back("-113,\"Undefined header\"".into());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmm_answers_like_an_instrument() {
        let mut dmm = SimDmm::default();
        assert_eq!(dmm.handle("*IDN?").unwrap(), "hardware-mcp,SIM-DMM,SIM0001,0.1");
        let v: f64 = dmm.handle("meas:volt:dc? 10,0.001").unwrap().parse().unwrap();
        assert!((v - 3.3).abs() < 0.01, "{v}");
        assert_eq!(dmm.handle("*RST"), None);
    }

    #[test]
    fn unknown_command_lands_in_error_queue() {
        let mut dmm = SimDmm::default();
        assert_eq!(dmm.handle("FOO:BAR 1"), None);
        assert_eq!(dmm.handle("SYST:ERR?").unwrap(), "-113,\"Undefined header\"");
        assert_eq!(dmm.handle("SYST:ERR?").unwrap(), "+0,\"No error\"");
    }

    #[test]
    fn compound_message() {
        let mut dmm = SimDmm::default();
        assert_eq!(dmm.handle("*RST;*OPC?").unwrap(), "1");
    }
}
