//! DYMO LabelManager tape printers: the D1 tape protocol on USB, and a façade
//! that lets them be driven with text messages like every other device.
//!
//! The protocol is six opcodes on the bulk OUT endpoint of the printer-class
//! interface: `ESC A` asks for one status byte, `ESC B n` shifts the print
//! across the head, `ESC C n` says what tape is loaded, `ESC D n` sets how many
//! bytes a row has, `SYN` followed by that many bytes prints one row, and with
//! `ESC D 0` a bare `SYN` advances the tape by one row. The head has 64 dots at
//! 180 dots an inch.
//!
//! Written from the D1 protocol pages of the thermal-label project and from
//! labelle, which agree, and which name DYMO's LabelWriter technical reference
//! as their source. Nothing here has run on a printer yet.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?` | which LabelManager this is, from its USB id |
//! | `STATUS?` | `ready`, or `no cassette`, `cutter jammed`, `error` |
//! | `TAPE?`, `TAPE <kind>` | the colours of the tape loaded, which set the heat |
//! | `FEED <rows>` | advance the tape without printing |
//! | `PRINT <hex>` | print rows of 64 dots, 8 bytes a row, then advance past the cutter |
use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, InstrumentError, Result};
use hwmcp_transport::{Transport, VendorUsb, VendorUsbId};

pub const VENDOR: u16 = 0x0922;
/// Product ids in printer mode, and what they are.
pub const MODELS: [(u16, &str); 2] = [(0x1006, "LabelManager 280"), (0x1002, "LabelManager PnP")];

pub const ESC: u8 = 0x1B;
pub const SYN: u8 = 0x16;
/// Bytes in one row of dots across the head.
pub const ROW_BYTES: usize = 8;
/// The longest label taken: 150 mm.
pub const MAX_ROWS: usize = 1050;
/// The most tape `FEED` advances at once: about 28 mm.
pub const MAX_FEED: u16 = 200;
/// Rows advanced after a label, about 16 mm: the head is 8 mm before the cutter,
/// so this leaves as much bare tape after the print as there is before it.
pub const TRAILING_ROWS: usize = 113;
/// Rows sent between two status queries. The query is answered when the printer
/// has caught up, which keeps a long label from overrunning it.
const ROWS_A_CHUNK: usize = 64;

/// Status bits of `ESC A`.
pub const CASSETTE: u8 = 0x40;
pub const CUTTER_JAMMED: u8 = 0x10;
pub const GENERAL_ERROR: u8 = 0x04;

const WRITE: Duration = Duration::from_secs(5);
/// The status is answered after what was sent is printed.
const STATUS: Duration = Duration::from_secs(15);

/// What `ESC C` takes, in its order: text colour on tape colour.
pub const TAPES: [&str; 13] = [
    "BLACK_ON_WHITE",
    "BLACK_ON_BLUE",
    "BLACK_ON_RED",
    "BLACK_ON_SILVER",
    "BLACK_ON_YELLOW",
    "BLACK_ON_GOLD",
    "BLACK_ON_GREEN",
    "BLACK_ON_FLUORESCENT_GREEN",
    "BLACK_ON_FLUORESCENT_RED",
    "WHITE_ON_CLEAR",
    "WHITE_ON_BLACK",
    "BLUE_ON_WHITE",
    "RED_ON_WHITE",
];

pub fn usb_id(product: u16, serial: Option<String>) -> VendorUsbId {
    VendorUsbId {
        ids: vec![(VENDOR, product)],
        serial,
        interface: 0,
        alternate: 0,
        bulk_in: 0x85,
        bulk_out: Some(0x05),
        packet: 64,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Model,
    Status,
    Tape(Option<u8>),
    Feed(u16),
    Print(Vec<u8>),
}

impl Command {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        let (head, argument) = match text.split_once(' ') {
            Some((head, argument)) => (head, Some(argument.trim())),
            None => (text, None),
        };
        Ok(match (head.to_ascii_uppercase().as_str(), argument) {
            ("MODEL?", None) => Self::Model,
            ("STATUS?", None) => Self::Status,
            ("TAPE?", None) => Self::Tape(None),
            ("TAPE", Some(a)) => {
                let kind = TAPES.iter().position(|t| t.eq_ignore_ascii_case(a));
                Self::Tape(Some(
                    kind.ok_or_else(|| format!("TAPE takes one of {}", TAPES.join(", ")))? as u8,
                ))
            }
            ("FEED", Some(a)) => match a.parse::<u16>() {
                Ok(rows) if (1..=MAX_FEED).contains(&rows) => Self::Feed(rows),
                _ => return Err(format!("FEED takes 1 to {MAX_FEED} rows, not {a:?}")),
            },
            ("PRINT", Some(a)) => Self::Print(rows(a)?),
            _ => return Err(format!("{text:?} is not in the DYMO LabelManager facade dialect")),
        })
    }
}

/// Rows of dots from hex: whole rows, at least one, at most [`MAX_ROWS`].
fn rows(hex: &str) -> std::result::Result<Vec<u8>, String> {
    let digits = hex.as_bytes();
    if !digits.len().is_multiple_of(2) || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err("PRINT takes hex digits, two a byte".into());
    }
    let value = |d: u8| (d as char).to_digit(16).unwrap_or(0) as u8;
    let bytes: Vec<u8> = digits
        .chunks(2)
        .map(|pair| value(pair[0]) << 4 | value(pair[1]))
        .collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(ROW_BYTES) || bytes.len() > MAX_ROWS * ROW_BYTES {
        return Err(format!(
            "PRINT takes 1 to {MAX_ROWS} rows of {ROW_BYTES} bytes, got {} bytes",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// True for a message the façade accepts.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// What a status byte means, as words.
pub fn status_words(status: u8) -> String {
    let mut words = Vec::new();
    if status & CASSETTE == 0 {
        words.push("no cassette");
    }
    if status & CUTTER_JAMMED != 0 {
        words.push("cutter jammed");
    }
    if status & GENERAL_ERROR != 0 {
        words.push("error");
    }
    if words.is_empty() {
        "ready".into()
    } else {
        words.join(", ")
    }
}

fn refused(status: u8, message: String) -> Error {
    Error::Instrument(vec![InstrumentError {
        code: i32::from(status),
        message,
    }])
}

pub struct Facade {
    usb: Box<dyn VendorUsb>,
    model: &'static str,
    /// Sent with every print.
    tape: u8,
    responses: VecDeque<String>,
}

impl Facade {
    /// Ask the printer for its status once, to see that it answers. Nothing is changed.
    pub async fn connect(usb: Box<dyn VendorUsb>, model: &'static str) -> Result<Self> {
        let mut f = Self {
            usb,
            model,
            tape: 0,
            responses: VecDeque::new(),
        };
        f.status().await.map_err(|e| match e {
            Error::Timeout(_) => Error::Transport(format!(
                "the {model} does not answer; switch it on, and off and on again if it was left idle"
            )),
            other => other,
        })?;
        Ok(f)
    }

    async fn status(&mut self) -> Result<u8> {
        self.usb.bulk_out(&[ESC, b'A'], WRITE).await?;
        let answer = self.usb.bulk_in(STATUS).await?;
        answer
            .first()
            .copied()
            .ok_or_else(|| Error::Protocol("the printer sent an empty status".into()))
    }

    /// The status, or why it cannot print.
    async fn ready(&mut self, when: &str) -> Result<()> {
        let status = self.status().await?;
        if status & CASSETTE == 0 || status & (CUTTER_JAMMED | GENERAL_ERROR) != 0 {
            return Err(refused(
                status,
                format!("the printer {when}: {}", status_words(status)),
            ));
        }
        Ok(())
    }

    async fn print(&mut self, rows: &[u8]) -> Result<()> {
        self.ready("cannot print now").await?;
        // What tape is loaded, no shift across the head, eight bytes a row.
        let setup = [ESC, b'C', self.tape, ESC, b'B', 0, ESC, b'D', ROW_BYTES as u8];
        self.usb.bulk_out(&setup, WRITE).await?;
        for (n, chunk) in rows.chunks(ROW_BYTES * ROWS_A_CHUNK).enumerate() {
            if n > 0 {
                self.ready("stopped in the middle of the label").await?;
            }
            let mut bytes = Vec::with_capacity(chunk.len() + ROWS_A_CHUNK);
            for row in chunk.chunks(ROW_BYTES) {
                bytes.push(SYN);
                bytes.extend_from_slice(row);
            }
            self.usb.bulk_out(&bytes, WRITE).await?;
        }
        self.advance(TRAILING_ROWS).await?;
        self.ready("reports a problem after the label; look at it before printing again")
            .await
    }

    /// Advance the tape by bare rows.
    async fn advance(&mut self, rows: usize) -> Result<()> {
        let mut bytes = vec![ESC, b'D', 0];
        bytes.resize(3 + rows, SYN);
        self.usb.bulk_out(&bytes, WRITE).await
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(match command {
            Command::Model => Some(self.model.to_string()),
            Command::Status => Some(status_words(self.status().await?)),
            Command::Tape(None) => Some(TAPES[usize::from(self.tape)].to_string()),
            Command::Tape(Some(kind)) => {
                self.tape = kind;
                None
            }
            Command::Feed(rows) => {
                self.ready("cannot feed now").await?;
                self.advance(usize::from(rows)).await?;
                self.ready("reports a problem after feeding").await?;
                None
            }
            Command::Print(rows) => {
                self.print(&rows).await?;
                None
            }
        })
    }
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // What the printer refuses is returned at once; the queue the session asks for is empty.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            self.responses.push_back("0,\"No error\"".into());
            return Ok(());
        }
        if !self.responses.is_empty() {
            return Err(Error::Unsupported("expected one printer query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        if let Some(answer) = self.run(command).await? {
            self.responses.push_back(answer);
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.responses
            .pop_front()
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("no block access to a label printer".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::sim::{self, Printer};
    use super::*;
    use std::sync::{Arc, Mutex};

    async fn facade(printer: &Arc<Mutex<Printer>>) -> Facade {
        Facade::connect(sim::connect_to(Arc::clone(printer)), "LabelManager 280")
            .await
            .unwrap()
    }

    async fn ask(f: &mut Facade, message: &str) -> Result<String> {
        f.write_message(message.as_bytes()).await?;
        let answer = f.read_message(Duration::from_millis(100)).await?;
        Ok(String::from_utf8(answer).unwrap())
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn the_dialect_takes_what_it_documents_and_nothing_else() {
        for good in [
            "MODEL?",
            "status?",
            "TAPE?",
            "TAPE white_on_black",
            "FEED 1",
            "FEED 200",
        ] {
            assert!(allowed(good), "{good}");
        }
        assert!(allowed(&format!("PRINT {}", "00".repeat(ROW_BYTES))));
        assert!(allowed(&format!("PRINT {}", "ff".repeat(ROW_BYTES * MAX_ROWS))));
        for bad in [
            "",
            "MODEL",
            "TAPE",
            "TAPE 3",
            "TAPE PINK",
            "FEED",
            "FEED 0",
            "FEED 201",
            "CUT",
            "PRINT",
            "PRINT 00",
            "PRINT zz",
            "1B5A01",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
        assert!(!allowed(&format!("PRINT {}", "00".repeat(ROW_BYTES + 1))));
        assert!(!allowed(&format!(
            "PRINT {}",
            "00".repeat(ROW_BYTES * (MAX_ROWS + 1))
        )));
    }

    #[test]
    fn status_bytes_read_as_words() {
        assert_eq!(status_words(0x40), "ready");
        assert_eq!(status_words(0x00), "no cassette");
        assert_eq!(status_words(0x50), "cutter jammed");
        assert_eq!(status_words(0x44), "error");
        assert_eq!(status_words(0x14), "no cassette, cutter jammed, error");
        // The bits nobody documents do not matter.
        assert_eq!(status_words(0xEB), "ready");
    }

    #[tokio::test]
    async fn queries_and_the_tape_setting() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        assert_eq!(ask(&mut f, "MODEL?").await.unwrap(), "LabelManager 280");
        assert_eq!(ask(&mut f, "STATUS?").await.unwrap(), "ready");
        assert_eq!(ask(&mut f, "TAPE?").await.unwrap(), "BLACK_ON_WHITE");
        f.write_message(b"TAPE WHITE_ON_BLACK").await.unwrap();
        assert_eq!(ask(&mut f, "TAPE?").await.unwrap(), "WHITE_ON_BLACK");
        assert_eq!(ask(&mut f, "SYST:ERR?").await.unwrap(), "0,\"No error\"");
        printer.lock().unwrap().status = 0x00;
        assert_eq!(ask(&mut f, "STATUS?").await.unwrap(), "no cassette");
    }

    #[tokio::test]
    async fn a_print_sends_the_rows_and_advances_past_the_cutter() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        // Longer than one chunk, so that the printer is asked in between.
        let mut rows = vec![0u8; ROW_BYTES * 150];
        rows[0] = 0x80;
        rows[ROW_BYTES * 150 - 1] = 0x01;
        // A row made of the opcodes themselves is still data.
        rows[ROW_BYTES * 70..ROW_BYTES * 71].copy_from_slice(&[ESC, b'A', SYN, ESC, b'D', 0, SYN, SYN]);
        f.write_message(b"TAPE BLACK_ON_YELLOW").await.unwrap();
        let before = printer.lock().unwrap().status_queries;
        f.write_message(format!("PRINT {}", hex(&rows)).as_bytes())
            .await
            .unwrap();
        let state = printer.lock().unwrap().clone();
        assert_eq!(state.printed.len(), 1);
        assert_eq!(state.printed[0].rows, rows);
        assert_eq!(state.printed[0].tape, 4);
        assert_eq!(state.printed[0].advanced, TRAILING_ROWS);
        assert_eq!(state.dot_tab, 0);
        // Before, between the three chunks, and after.
        assert_eq!(state.status_queries - before, 4);
        f.write_message(b"FEED 20").await.unwrap();
        let state = printer.lock().unwrap().clone();
        assert_eq!((state.printed.len(), state.fed), (1, TRAILING_ROWS + 20));
    }

    #[tokio::test]
    async fn a_printer_that_cannot_print_is_not_sent_the_label() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        let print = format!("PRINT {}", "FF".repeat(ROW_BYTES * 100));
        for (status, words) in [(0x00, "no cassette"), (0x50, "cutter jammed"), (0x44, "error")] {
            printer.lock().unwrap().status = status;
            for message in [print.as_str(), "FEED 10"] {
                let refused = f.write_message(message.as_bytes()).await.unwrap_err();
                assert!(
                    matches!(&refused, Error::Instrument(e) if e[0].message.contains(words)),
                    "{refused}"
                );
            }
        }
        let state = printer.lock().unwrap().clone();
        assert!(
            state.printed.is_empty() && state.rows_taken == 0 && state.fed == 0,
            "{state:?}"
        );
        // The cassette runs out or jams during the label: the print stops and says so.
        printer.lock().unwrap().status = 0x40;
        printer.lock().unwrap().fails_after_rows = Some(64);
        let failed = f.write_message(print.as_bytes()).await.unwrap_err();
        assert!(
            matches!(&failed, Error::Instrument(e) if e[0].message.contains("in the middle of the label")),
            "{failed}"
        );
        assert_eq!(printer.lock().unwrap().rows_taken, 64);
    }

    #[tokio::test]
    async fn a_printer_that_does_not_answer_is_not_connected() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        printer.lock().unwrap().silent = true;
        let result = Facade::connect(sim::connect_to(printer), "LabelManager 280").await;
        let why = result.err().expect("no answer").to_string();
        assert!(why.contains("does not answer"), "{why}");
    }
}
