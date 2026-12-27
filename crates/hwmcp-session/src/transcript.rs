//! Session transcripts: record everything exchanged with an instrument, and
//! play it back later without the hardware.
//!
//! A transcript is a text file, one entry per line, tagged by its first
//! characters:
//!
//! ```text
//! # address: tcp://192.168.1.50:5025        header and comments
//! @ {"op":"measure","quantity":"voltage_dc"} an operation a frontend asked for
//! > MEAS:VOLT:DC?                            message sent to the instrument
//! < +3.30050836E+00                          text message received
//! <# iVBORw0KGgo=                            binary block received (base64 payload)
//! <! timeout 5000                            a read that failed
//! = {"value":3.30050836,"unit":"V"}          the operation's outcome
//! ```
//!
//! Replaying re-runs the operations against the recorded replies and checks
//! that the driver sends exactly the recorded messages and reaches the same
//! outcomes. A transcript recorded on a real instrument thus becomes a test
//! that keeps its driver working without the hardware.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use hwmcp_core::{Error, Result};
use hwmcp_transport::Transport;
use serde_json::Value;

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const MAGIC: &str = "# hardware-mcp session transcript v1";

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// A message sent to the instrument.
    Write(Vec<u8>),
    /// A text message received.
    Read(Vec<u8>),
    /// The payload of a binary block received.
    Block(Vec<u8>),
    /// A read that failed: `timeout <ms>` or a transport error text.
    ReadError(String),
    /// An operation requested by a frontend.
    Op(Value),
    /// The outcome of the operation before it.
    Outcome(Value),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    /// `# key: value` lines from the top of the file.
    pub header: BTreeMap<String, String>,
    pub entries: Vec<Entry>,
}

/// Printable ASCII is kept readable; anything else goes through base64.
fn encode(tag: &str, bytes: &[u8]) -> String {
    let plain = bytes.iter().all(|b| (0x20..0x7F).contains(b)) && !bytes.ends_with(b" ");
    if plain {
        format!("{tag} {}", String::from_utf8_lossy(bytes))
    } else {
        format!("{tag}~ {}", BASE64.encode(bytes))
    }
}

impl Entry {
    fn line(&self) -> String {
        match self {
            Self::Write(bytes) => encode(">", bytes),
            Self::Read(bytes) => encode("<", bytes),
            Self::Block(bytes) => format!("<# {}", BASE64.encode(bytes)),
            Self::ReadError(text) => format!("<! {}", text.replace(['\r', '\n'], " ")),
            Self::Op(value) => format!("@ {value}"),
            Self::Outcome(value) => format!("= {value}"),
        }
    }
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.line())
    }
}

impl Transcript {
    pub fn parse(text: &str) -> Result<Self> {
        let mut transcript = Self::default();
        for (index, line) in text.lines().enumerate() {
            let bad = |why: &str| Error::Protocol(format!("transcript line {}: {why}", index + 1));
            let decode = |body: &str| BASE64.decode(body.trim()).map_err(|_| bad("invalid base64"));
            let json = |body: &str| serde_json::from_str(body).map_err(|_| bad("invalid JSON"));
            if line.trim().is_empty() {
                continue;
            }
            let (tag, body) = line.split_once(' ').unwrap_or((line, ""));
            let entry = match tag {
                "#" => {
                    if let Some((key, value)) = body.split_once(": ") {
                        if transcript.entries.is_empty() {
                            transcript
                                .header
                                .insert(key.trim().to_string(), value.trim().to_string());
                        }
                    }
                    continue;
                }
                ">" => Entry::Write(body.as_bytes().to_vec()),
                ">~" => Entry::Write(decode(body)?),
                "<" => Entry::Read(body.as_bytes().to_vec()),
                "<~" => Entry::Read(decode(body)?),
                "<#" => Entry::Block(decode(body)?),
                "<!" => Entry::ReadError(body.to_string()),
                "@" => Entry::Op(json(body)?),
                "=" => Entry::Outcome(json(body)?),
                _ => return Err(bad("unknown entry tag")),
            };
            transcript.entries.push(entry);
        }
        Ok(transcript)
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Transport(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&text).map_err(|e| Error::Protocol(format!("{}: {e}", path.display())))
    }
}

impl std::fmt::Display for Transcript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{MAGIC}")?;
        for (key, value) in &self.header {
            writeln!(f, "# {key}: {value}")?;
        }
        for entry in &self.entries {
            writeln!(f, "{}", entry.line())?;
        }
        Ok(())
    }
}

/// Appends entries to a transcript as they happen. Cheap to clone; the
/// transport wrapper and the device actor share one.
#[derive(Clone)]
pub struct Recorder(Arc<Mutex<Box<dyn Write + Send>>>);

impl Recorder {
    pub fn new(sink: Box<dyn Write + Send>, header: &[(&str, &str)]) -> Self {
        let recorder = Self(Arc::new(Mutex::new(sink)));
        recorder.raw(MAGIC);
        for (key, value) in header {
            recorder.raw(&format!("# {key}: {}", value.replace(['\r', '\n'], " ")));
        }
        recorder
    }

    pub fn create(path: &std::path::Path, header: &[(&str, &str)]) -> Result<Self> {
        let file = std::fs::File::create(path)
            .map_err(|e| Error::Transport(format!("cannot create {}: {e}", path.display())))?;
        Ok(Self::new(Box::new(file), header))
    }

    fn raw(&self, line: &str) {
        // Recording is best effort: a full disk must not stop a measurement.
        if let Ok(mut sink) = self.0.lock() {
            let _ = writeln!(sink, "{line}");
            let _ = sink.flush();
        }
    }

    pub fn entry(&self, entry: &Entry) {
        self.raw(&entry.line());
    }

    pub fn comment(&self, key: &str, value: &str) {
        self.raw(&format!("# {key}: {}", value.replace(['\r', '\n'], " ")));
    }
}

fn error_text(error: &Error) -> String {
    match error {
        Error::Timeout(ms) => format!("timeout {ms}"),
        other => other.to_string(),
    }
}

/// A transport that records everything passing through it.
pub struct Recording {
    inner: Box<dyn Transport>,
    recorder: Recorder,
}

impl Recording {
    pub fn new(inner: Box<dyn Transport>, recorder: Recorder) -> Self {
        // A replay has to regain step where the session did, so it must know this.
        if inner.unframed() {
            recorder.comment(UNFRAMED, "yes");
        }
        Self { inner, recorder }
    }
}

/// Header key noting that the session ran over a bare byte stream.
const UNFRAMED: &str = "unframed";

#[async_trait]
impl Transport for Recording {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        self.recorder.entry(&Entry::Write(message.to_vec()));
        self.inner.write_message(message).await
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let result = self.inner.read_message(timeout).await;
        self.recorder.entry(&match &result {
            Ok(bytes) => Entry::Read(bytes.clone()),
            Err(e) => Entry::ReadError(error_text(e)),
        });
        result
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let result = self.inner.read_block(timeout).await;
        self.recorder.entry(&match &result {
            Ok(bytes) => Entry::Block(bytes.clone()),
            Err(e) => Entry::ReadError(error_text(e)),
        });
        result
    }

    fn unframed(&self) -> bool {
        self.inner.unframed()
    }

    async fn has_unread_input(&mut self) -> bool {
        self.inner.has_unread_input().await
    }

    async fn discard_input(&mut self) -> Result<()> {
        self.inner.discard_input().await
    }

    async fn shut_down(&mut self) -> Result<()> {
        self.inner.shut_down().await
    }
}

/// A transport that plays a transcript back and insists the caller sends
/// exactly what was recorded, in the same order.
pub struct Replay {
    entries: VecDeque<Entry>,
    unframed: bool,
}

impl Replay {
    pub fn new(transcript: &Transcript) -> Self {
        let entries = transcript
            .entries
            .iter()
            .filter(|e| !matches!(e, Entry::Op(_) | Entry::Outcome(_)))
            .cloned()
            .collect();
        Self {
            entries,
            unframed: transcript.header.get(UNFRAMED).is_some_and(|v| v == "yes"),
        }
    }

    fn mismatch(expected: Option<&Entry>, got: &str) -> Error {
        let expected = expected.map_or("the end of the transcript".to_string(), Entry::line);
        Error::Protocol(format!(
            "replay mismatch: the transcript has {expected:?} next, but the driver {got}"
        ))
    }

    fn read(&mut self, block: bool) -> Result<Vec<u8>> {
        match self.entries.pop_front() {
            Some(Entry::Read(bytes)) if !block => Ok(bytes),
            Some(Entry::Block(bytes)) if block => Ok(bytes),
            Some(Entry::ReadError(text)) => Err(match text.strip_prefix("timeout ") {
                Some(ms) => Error::Timeout(ms.trim().parse().unwrap_or(0)),
                None => Error::Transport(text),
            }),
            other => Err(Self::mismatch(
                other.as_ref(),
                if block {
                    "tried to read a binary block"
                } else {
                    "tried to read a text message"
                },
            )),
        }
    }
}

#[async_trait]
impl Transport for Replay {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        match self.entries.pop_front() {
            Some(Entry::Write(expected)) if expected == message => Ok(()),
            other => Err(Self::mismatch(
                other.as_ref(),
                &format!("sent {:?}", String::from_utf8_lossy(message)),
            )),
        }
    }

    async fn read_message(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        self.read(false)
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        self.read(true)
    }

    fn unframed(&self) -> bool {
        self.unframed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_round_trip_through_text() {
        let transcript = Transcript {
            header: [("address".to_string(), "sim://dmm".to_string())].into(),
            entries: vec![
                Entry::Op(json!({"op": "measure", "quantity": "voltage_dc"})),
                Entry::Write(b"MEAS:VOLT:DC?".to_vec()),
                Entry::Read(b"+3.3E+00".to_vec()),
                Entry::Write(b"tab\there".to_vec()),
                Entry::Read(vec![0xFF, 0x00, b'\n']),
                Entry::Read(b"trailing space ".to_vec()),
                Entry::Read(Vec::new()),
                Entry::Block(vec![0x89, b'P', b'N', b'G', 0, 1, 2]),
                Entry::ReadError("timeout 5000".into()),
                Entry::Outcome(json!({"value": 3.3, "unit": "V"})),
            ],
        };
        let text = transcript.to_string();
        assert!(text.starts_with(MAGIC));
        assert!(
            text.contains("\n> MEAS:VOLT:DC?\n"),
            "text stays readable: {text}"
        );
        assert_eq!(Transcript::parse(&text).unwrap(), transcript);
    }

    #[test]
    fn rejects_damaged_transcripts() {
        for bad in ["? what", "<# not base64!", "@ {broken", "= nope"] {
            assert!(Transcript::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[tokio::test]
    async fn replay_insists_on_the_recorded_exchange() {
        let transcript =
            Transcript::parse("> *IDN?\n< ACME,X1,1,1\n> READ?\n<! timeout 250\n<# AQID\n").unwrap();
        let mut replay = Replay::new(&transcript);
        let t = Duration::from_secs(1);
        replay.write_message(b"*IDN?").await.unwrap();
        assert_eq!(replay.read_message(t).await.unwrap(), b"ACME,X1,1,1");
        let wrong = replay.write_message(b"FETCH?").await.unwrap_err();
        assert!(wrong.to_string().contains("READ?"), "{wrong}");

        let mut replay = Replay::new(&transcript);
        replay.write_message(b"*IDN?").await.unwrap();
        replay.read_message(t).await.unwrap();
        replay.write_message(b"READ?").await.unwrap();
        assert!(matches!(replay.read_message(t).await, Err(Error::Timeout(250))));
        assert!(
            replay.read_message(t).await.is_err(),
            "a block is not a text message"
        );
        assert!(replay.write_message(b"MORE").await.is_err(), "nothing is left");
    }
}
