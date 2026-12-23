//! Fichero D11s label printer (an AiYin D11s): its byte commands, and a façade
//! that lets it be driven with text messages like every other device.
//!
//! The printer takes short commands that begin `10 FF`, and prints a 1-bit image
//! sent with the ESC/POS raster command `1D 76 30`. Its head is 96 dots wide at
//! 8 dots a millimetre. Answers have no frame and no terminator: an answer is
//! what arrives until the line has been quiet for a moment.
//!
//! Written from the protocol reference of `0xMH/fichero-printer`, whose author
//! took it from the vendor's Android app and checked it on a D11s with firmware
//! 2.4.6. Nothing here has run on a printer yet.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?`, `SERIAL?` | what the printer says it is |
//! | `BATT?` | battery charge in percent |
//! | `STATUS?` | `ready`, or what keeps it from printing, as words |
//! | `DENS?`, `DENS LIGHT\|MEDIUM\|DARK` | how dark the next labels are printed |
//! | `PAPER?`, `PAPER GAP\|MARK\|CONT` | what kind of labels are loaded |
//! | `SHUTDOWN?`, `SHUTDOWN <minutes>` | idle time before it switches itself off |
//! | `FEED` | advance to the next label |
//! | `PRINT <hex>` | print rows of 96 dots, 12 bytes a row, and wait until it is done |
use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, InstrumentError, Result};
use hwmcp_transport::{BoxStream, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{sleep, timeout};

/// Bytes in one row of dots across the head.
pub const ROW_BYTES: usize = 12;
/// The longest label taken: 100 mm.
pub const MAX_ROWS: usize = 800;
/// Idle minutes before the printer switches off, as far as this driver sets them.
pub const SHUTDOWN_MINUTES: std::ops::RangeInclusive<u16> = 1..=480;

pub const GET_MODEL: [u8; 4] = [0x10, 0xFF, 0x20, 0xF0];
pub const GET_FIRMWARE: [u8; 4] = [0x10, 0xFF, 0x20, 0xF1];
pub const GET_SERIAL: [u8; 4] = [0x10, 0xFF, 0x20, 0xF2];
pub const GET_BATTERY: [u8; 4] = [0x10, 0xFF, 0x50, 0xF1];
pub const GET_STATUS: [u8; 3] = [0x10, 0xFF, 0x40];
pub const GET_SHUTDOWN: [u8; 3] = [0x10, 0xFF, 0x13];
pub const SET_DENSITY: [u8; 4] = [0x10, 0xFF, 0x10, 0x00];
pub const SET_PAPER: [u8; 3] = [0x10, 0xFF, 0x84];
pub const SET_SHUTDOWN: [u8; 3] = [0x10, 0xFF, 0x12];
/// What starts and ends a print on AiYin printers. Other printers of the same
/// vendor app take `10 FF F1 03` and `10 FF F1 45`, and print nothing after these.
pub const ENABLE: [u8; 4] = [0x10, 0xFF, 0xFE, 0x01];
pub const STOP: [u8; 4] = [0x10, 0xFF, 0xFE, 0x45];
pub const WAKE: [u8; 12] = [0; 12];
pub const RASTER: [u8; 6] = [0x1D, 0x76, 0x30, 0x00, ROW_BYTES as u8, 0x00];
pub const FORM_FEED: [u8; 2] = [0x1D, 0x0C];

/// Status bits of `10 FF 40`.
pub const PRINTING: u8 = 0x01;
pub const COVER_OPEN: u8 = 0x02;
pub const NO_PAPER: u8 = 0x04;
pub const LOW_BATTERY: u8 = 0x08;
pub const OVERHEATED: u8 = 0x50;
pub const CHARGING: u8 = 0x20;

/// How long an answer may take, and how long after its last byte it is complete.
const ANSWER: Duration = Duration::from_secs(2);
const QUIET: Duration = Duration::from_millis(60);
/// How long the printer may take to report that a label is out.
const PRINTED: Duration = Duration::from_secs(60);
/// Pauses the vendor's app leaves between the steps of a print.
const AFTER_DENSITY: Duration = Duration::from_millis(100);
const BETWEEN_COMMANDS: Duration = Duration::from_millis(50);
const AFTER_RASTER: Duration = Duration::from_millis(500);
const AFTER_FEED: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Density {
    Light,
    Medium,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paper {
    Gap,
    Mark,
    Continuous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Model,
    Firmware,
    Serial,
    Battery,
    Status,
    Density(Option<Density>),
    Paper(Option<Paper>),
    Shutdown(Option<u16>),
    Feed,
    Print(Vec<u8>),
}

impl Command {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        let (head, argument) = match text.split_once(' ') {
            Some((head, argument)) => (head, Some(argument.trim())),
            None => (text, None),
        };
        let keyword = |a: &str| a.to_ascii_uppercase();
        Ok(match (head.to_ascii_uppercase().as_str(), argument) {
            ("MODEL?", None) => Self::Model,
            ("FW?", None) => Self::Firmware,
            ("SERIAL?", None) => Self::Serial,
            ("BATT?", None) => Self::Battery,
            ("STATUS?", None) => Self::Status,
            ("DENS?", None) => Self::Density(None),
            ("PAPER?", None) => Self::Paper(None),
            ("SHUTDOWN?", None) => Self::Shutdown(None),
            ("FEED", None) => Self::Feed,
            ("DENS", Some(a)) => Self::Density(Some(match keyword(a).as_str() {
                "LIGHT" => Density::Light,
                "MEDIUM" => Density::Medium,
                "DARK" => Density::Dark,
                _ => return Err(format!("DENS takes LIGHT, MEDIUM or DARK, not {a:?}")),
            })),
            ("PAPER", Some(a)) => Self::Paper(Some(match keyword(a).as_str() {
                "GAP" => Paper::Gap,
                "MARK" => Paper::Mark,
                "CONT" => Paper::Continuous,
                _ => return Err(format!("PAPER takes GAP, MARK or CONT, not {a:?}")),
            })),
            ("SHUTDOWN", Some(a)) => match a.parse::<u16>() {
                Ok(minutes) if SHUTDOWN_MINUTES.contains(&minutes) => Self::Shutdown(Some(minutes)),
                _ => {
                    return Err(format!(
                        "SHUTDOWN takes {} to {} minutes, not {a:?}",
                        SHUTDOWN_MINUTES.start(),
                        SHUTDOWN_MINUTES.end()
                    ))
                }
            },
            ("PRINT", Some(a)) => Self::Print(rows(a)?),
            _ => return Err(format!("{text:?} is not in the Fichero facade dialect")),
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

/// What a status byte means, as words: `ready`, or everything that is set.
pub fn status_words(status: u8) -> String {
    let words: Vec<&str> = [
        (PRINTING, "printing"),
        (COVER_OPEN, "cover open"),
        (NO_PAPER, "out of labels"),
        (LOW_BATTERY, "low battery"),
        (OVERHEATED, "overheated"),
        (CHARGING, "charging"),
    ]
    .iter()
    .filter(|(bit, _)| status & bit != 0)
    .map(|(_, word)| *word)
    .collect();
    if words.is_empty() {
        "ready".into()
    } else {
        words.join(", ")
    }
}

/// What the printer reports with `FF nn` in place of an answer.
fn fault_words(fault: u8) -> String {
    let words: Vec<&str> = [
        (0x01, "overheated"),
        (0x02, "cover open"),
        (0x04, "out of labels"),
        (0x08, "low battery"),
    ]
    .iter()
    .filter(|(bit, _)| fault & bit != 0)
    .map(|(_, word)| *word)
    .collect();
    if words.is_empty() {
        format!("fault 0x{fault:02X}")
    } else {
        words.join(", ")
    }
}

fn refused(code: u8, message: String) -> Error {
    Error::Instrument(vec![InstrumentError {
        code: i32::from(code),
        message,
    }])
}

pub struct Facade {
    stream: Option<BoxStream>,
    patience: Duration,
    model: String,
    /// Sent with every print, so they are what the next label is printed with.
    density: Density,
    paper: Paper,
    responses: VecDeque<String>,
}

impl Facade {
    /// Ask the printer for its model. Nothing is changed.
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let mut f = Self {
            stream: Some(stream),
            patience,
            model: String::new(),
            density: Density::Medium,
            paper: Paper::Gap,
            responses: VecDeque::new(),
        };
        f.model = f.text(&GET_MODEL).await.map_err(|e| match e {
            Error::Timeout(_) | Error::Protocol(_) => Error::Transport(
                "nothing on this port answers like a Fichero printer: check that it is switched \
                 on, paired, and that this is the outgoing port of the pairing"
                    .into(),
            ),
            other => other,
        })?;
        Ok(f)
    }

    fn stream(&mut self) -> Result<&mut BoxStream> {
        self.stream
            .as_mut()
            .ok_or_else(|| Error::Transport("reconnect the printer after a failed exchange".into()))
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        // A long label is a few kilobytes over Bluetooth.
        let patience = self.patience.max(Duration::from_secs(10));
        let stream = self.stream()?;
        let written = timeout(patience, async {
            stream.write_all(bytes).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| Error::Timeout(patience.as_millis() as u64))
        .and_then(|r| r.map_err(|e| Error::Transport(e.to_string())));
        if written.is_err() {
            self.stream = None;
        }
        written
    }

    /// Send a command and take what comes back within `wait`, up to a quiet moment.
    /// What was still unread from before is thrown away first: nothing ties an
    /// answer to its command but the order.
    async fn ask(&mut self, command: &[u8], wait: Duration) -> Result<Vec<u8>> {
        let mut chunk = [0u8; 256];
        while let Ok(read) = timeout(Duration::from_millis(1), self.stream()?.read(&mut chunk)).await {
            if !matches!(read, Ok(n) if n > 0) {
                self.stream = None;
                return Err(Error::Transport("the connection to the printer closed".into()));
            }
        }
        self.send(command).await?;
        let mut answer = Vec::new();
        loop {
            let patience = if answer.is_empty() { wait } else { QUIET };
            match timeout(patience, self.stream()?.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => answer.extend_from_slice(&chunk[..n]),
                Ok(_) => {
                    self.stream = None;
                    return Err(Error::Transport("the connection to the printer closed".into()));
                }
                Err(_) if answer.is_empty() => return Err(Error::Timeout(wait.as_millis() as u64)),
                Err(_) => break,
            }
            if answer.len() > 512 {
                return Err(Error::Protocol(
                    "the printer keeps sending; is this a Fichero?".into(),
                ));
            }
        }
        // In place of an answer, `FF nn` says what is wrong.
        if let [0xFF, fault] = answer[..] {
            return Err(refused(
                fault,
                format!("the printer reports: {}", fault_words(fault)),
            ));
        }
        Ok(answer)
    }

    async fn text(&mut self, command: &[u8]) -> Result<String> {
        let answer = self.ask(command, ANSWER).await?;
        let text = String::from_utf8_lossy(&answer).trim().to_string();
        let plain = !text.is_empty() && text.chars().all(|c| c.is_ascii_graphic() || c == ' ');
        if !plain {
            return Err(Error::Protocol(format!(
                "expected text from the printer, got {answer:02X?}"
            )));
        }
        Ok(text)
    }

    /// A setting the printer acknowledges with `OK`.
    async fn set(&mut self, command: &[u8], what: &str) -> Result<()> {
        let answer = self.ask(command, ANSWER).await?;
        if answer != b"OK" {
            return Err(Error::Protocol(format!(
                "the printer did not take the {what}: it answered {answer:02X?}"
            )));
        }
        Ok(())
    }

    async fn status(&mut self) -> Result<u8> {
        let answer = self.ask(&GET_STATUS, ANSWER).await?;
        answer
            .last()
            .copied()
            .ok_or_else(|| Error::Protocol("the printer sent no status".into()))
    }

    async fn set_density(&mut self) -> Result<()> {
        let level = match self.density {
            Density::Light => 0,
            Density::Medium => 1,
            Density::Dark => 2,
        };
        self.set(&[&SET_DENSITY[..], &[level]].concat(), "density").await
    }

    async fn set_paper(&mut self) -> Result<()> {
        let kind = match self.paper {
            Paper::Gap => 0,
            Paper::Mark => 1,
            Paper::Continuous => 2,
        };
        self.set(&[&SET_PAPER[..], &[kind]].concat(), "kind of labels")
            .await
    }

    /// The print sequence of the vendor's app. Returns when the printer says the label is out.
    async fn print(&mut self, rows: &[u8]) -> Result<()> {
        let status = self.status().await?;
        if status & (PRINTING | COVER_OPEN | NO_PAPER | OVERHEATED) != 0 {
            return Err(refused(
                status,
                format!("the printer cannot print now: {}", status_words(status)),
            ));
        }
        self.set_density().await?;
        sleep(AFTER_DENSITY).await;
        self.set_paper().await?;
        sleep(BETWEEN_COMMANDS).await;
        self.send(&WAKE).await?;
        sleep(BETWEEN_COMMANDS).await;
        self.send(&ENABLE).await?;
        sleep(BETWEEN_COMMANDS).await;
        let count = (rows.len() / ROW_BYTES) as u16;
        let mut image = RASTER.to_vec();
        image.extend(count.to_le_bytes());
        image.extend_from_slice(rows);
        self.send(&image).await?;
        sleep(AFTER_RASTER).await;
        self.send(&FORM_FEED).await?;
        sleep(AFTER_FEED).await;
        let done = self.ask(&STOP, PRINTED).await.map_err(|e| match e {
            Error::Timeout(_) => Error::Protocol(format!(
                "the printer did not report within {} s that the label is out; look at it before printing again",
                PRINTED.as_secs()
            )),
            other => other,
        })?;
        if done.first() == Some(&0xAA) || done.starts_with(b"OK") {
            Ok(())
        } else {
            Err(Error::Protocol(format!(
                "the printer answered {done:02X?} where it reports a finished label; look at it before printing again"
            )))
        }
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        Ok(match command {
            Command::Model => Some(self.model.clone()),
            Command::Firmware => Some(self.text(&GET_FIRMWARE).await?),
            Command::Serial => Some(self.text(&GET_SERIAL).await?),
            Command::Battery => {
                let answer = self.ask(&GET_BATTERY, ANSWER).await?;
                match answer[..] {
                    [_, percent] if percent <= 100 => Some(percent.to_string()),
                    _ => {
                        return Err(Error::Protocol(format!(
                            "expected two bytes of battery state, got {answer:02X?}"
                        )))
                    }
                }
            }
            Command::Status => Some(status_words(self.status().await?)),
            Command::Density(None) => Some(
                match self.density {
                    Density::Light => "LIGHT",
                    Density::Medium => "MEDIUM",
                    Density::Dark => "DARK",
                }
                .into(),
            ),
            Command::Density(Some(density)) => {
                let before = std::mem::replace(&mut self.density, density);
                if let Err(e) = self.set_density().await {
                    self.density = before;
                    return Err(e);
                }
                None
            }
            Command::Paper(None) => Some(
                match self.paper {
                    Paper::Gap => "GAP",
                    Paper::Mark => "MARK",
                    Paper::Continuous => "CONT",
                }
                .into(),
            ),
            Command::Paper(Some(paper)) => {
                let before = std::mem::replace(&mut self.paper, paper);
                if let Err(e) = self.set_paper().await {
                    self.paper = before;
                    return Err(e);
                }
                None
            }
            Command::Shutdown(None) => {
                let answer = self.ask(&GET_SHUTDOWN, ANSWER).await?;
                match answer[..] {
                    [high, low] => Some(u16::from_be_bytes([high, low]).to_string()),
                    _ => {
                        return Err(Error::Protocol(format!(
                            "expected two bytes of minutes, got {answer:02X?}"
                        )))
                    }
                }
            }
            Command::Shutdown(Some(minutes)) => {
                let command = [&SET_SHUTDOWN[..], &minutes.to_be_bytes()].concat();
                self.set(&command, "shutdown time").await?;
                None
            }
            Command::Feed => {
                self.send(&FORM_FEED).await?;
                sleep(AFTER_FEED).await;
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

    const QUICK: Duration = Duration::from_millis(500);

    async fn facade(printer: &Arc<Mutex<Printer>>) -> Facade {
        Facade::connect(sim::connect_to(Arc::clone(printer)), QUICK)
            .await
            .unwrap()
    }

    async fn ask(f: &mut Facade, message: &str) -> Result<String> {
        f.write_message(message.as_bytes()).await?;
        let answer = f.read_message(QUICK).await?;
        Ok(String::from_utf8(answer).unwrap())
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn the_dialect_takes_what_it_documents_and_nothing_else() {
        for good in [
            "MODEL?",
            "fw?",
            "SERIAL?",
            "BATT?",
            "STATUS?",
            "DENS?",
            "DENS dark",
            "PAPER?",
            "PAPER CONT",
            "SHUTDOWN?",
            "SHUTDOWN 30",
            "FEED",
        ] {
            assert!(allowed(good), "{good}");
        }
        assert!(allowed(&format!("PRINT {}", "00".repeat(ROW_BYTES))));
        assert!(allowed(&format!("PRINT {}", "ff".repeat(ROW_BYTES * MAX_ROWS))));
        for bad in [
            "",
            "MODEL",
            "DENS",
            "DENS 2",
            "PAPER ROLL",
            "SHUTDOWN 0",
            "SHUTDOWN 481",
            "FEED 3",
            "RESET",
            "PRINT",
            "PRINT 00",
            "PRINT zz",
            "10FF04",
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
        assert_eq!(status_words(0), "ready");
        assert_eq!(status_words(CHARGING), "charging");
        assert_eq!(status_words(0x06), "cover open, out of labels");
        assert_eq!(status_words(0x10), "overheated");
        assert_eq!(status_words(0x40), "overheated");
        assert_eq!(fault_words(0x0A), "cover open, low battery");
        assert_eq!(fault_words(0x80), "fault 0x80");
    }

    #[tokio::test]
    async fn queries_and_settings() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        assert_eq!(ask(&mut f, "MODEL?").await.unwrap(), "D11s");
        assert_eq!(ask(&mut f, "FW?").await.unwrap(), "2.4.6");
        assert_eq!(ask(&mut f, "SERIAL?").await.unwrap(), sim::SERIAL);
        assert_eq!(ask(&mut f, "BATT?").await.unwrap(), "86");
        assert_eq!(ask(&mut f, "STATUS?").await.unwrap(), "ready");
        assert_eq!(ask(&mut f, "SHUTDOWN?").await.unwrap(), "20");
        f.write_message(b"SHUTDOWN 300").await.unwrap();
        assert_eq!(ask(&mut f, "SHUTDOWN?").await.unwrap(), "300");
        assert_eq!(ask(&mut f, "DENS?").await.unwrap(), "MEDIUM");
        f.write_message(b"DENS DARK").await.unwrap();
        f.write_message(b"PAPER CONT").await.unwrap();
        assert_eq!(ask(&mut f, "DENS?").await.unwrap(), "DARK");
        assert_eq!(ask(&mut f, "PAPER?").await.unwrap(), "CONT");
        let state = printer.lock().unwrap().clone();
        assert_eq!((state.density, state.paper), (2, 2));
        assert_eq!(ask(&mut f, "SYST:ERR?").await.unwrap(), "0,\"No error\"");
        printer.lock().unwrap().status = CHARGING | LOW_BATTERY;
        assert_eq!(ask(&mut f, "STATUS?").await.unwrap(), "low battery, charging");
    }

    #[tokio::test]
    async fn a_print_sends_the_app_s_sequence_and_waits_for_the_printer() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        let mut rows = vec![0u8; ROW_BYTES * 240];
        rows[0] = 0x80;
        rows[ROW_BYTES * 240 - 1] = 0x01;
        f.write_message(b"DENS LIGHT").await.unwrap();
        f.write_message(format!("PRINT {}", hex(&rows)).as_bytes())
            .await
            .unwrap();
        let state = printer.lock().unwrap().clone();
        assert_eq!(state.printed.len(), 1);
        assert_eq!(state.printed[0].rows, rows);
        assert_eq!((state.printed[0].density, state.printed[0].paper), (0, 0));
        // Charging and a low battery do not stop a print.
        printer.lock().unwrap().status = CHARGING | LOW_BATTERY;
        f.write_message(format!("PRINT {}", hex(&rows[..ROW_BYTES])).as_bytes())
            .await
            .unwrap();
        assert_eq!(printer.lock().unwrap().printed.len(), 2);
        f.write_message(b"FEED").await.unwrap();
        assert_eq!(printer.lock().unwrap().fed, 3);
    }

    #[tokio::test]
    async fn a_printer_that_cannot_print_is_not_sent_the_label() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        let mut f = facade(&printer).await;
        let print = format!("PRINT {}", "FF".repeat(ROW_BYTES));
        for (status, words) in [
            (NO_PAPER, "out of labels"),
            (COVER_OPEN, "cover open"),
            (0x40, "overheated"),
            (PRINTING, "printing"),
        ] {
            printer.lock().unwrap().status = status;
            let refused = f.write_message(print.as_bytes()).await.unwrap_err();
            assert!(
                matches!(&refused, Error::Instrument(e) if e[0].message.contains(words)),
                "{refused}"
            );
        }
        let state = printer.lock().unwrap().clone();
        assert!(state.printed.is_empty() && state.raster_bytes == 0, "{state:?}");
        // The labels run out during the print: the printer says so where it reports the end.
        printer.lock().unwrap().status = 0;
        printer.lock().unwrap().fails_with = Some(0x04);
        let failed = f.write_message(print.as_bytes()).await.unwrap_err();
        assert!(
            matches!(&failed, Error::Instrument(e) if e[0].message.contains("out of labels")),
            "{failed}"
        );
        assert!(printer.lock().unwrap().printed.is_empty());
    }

    #[tokio::test]
    async fn a_port_that_is_not_a_printer_is_told_apart() {
        // Silent.
        let (host, _peer) = tokio::io::duplex(64);
        let silent = Facade::connect(Box::new(host), Duration::from_millis(50)).await;
        // Something that sends bytes which are not a model name.
        let (host, mut peer) = tokio::io::duplex(64);
        tokio::spawn(async move {
            let mut command = [0u8; 4];
            let _ = peer.read_exact(&mut command).await;
            let _ = peer.write_all(&[0x00, 0x01, 0x02]).await;
            sleep(Duration::from_secs(5)).await;
        });
        let other = Facade::connect(Box::new(host), QUICK).await;
        for result in [silent, other] {
            let why = result.err().expect("not a printer").to_string();
            assert!(why.contains("answers like a Fichero printer"), "{why}");
        }
    }

    #[tokio::test]
    async fn an_answer_left_over_is_not_taken_for_the_next_one() {
        let printer = Arc::new(Mutex::new(Printer::default()));
        printer.lock().unwrap().says_twice = true;
        let mut f = facade(&printer).await;
        // Nothing ties an answer to its command, so only one that has arrived can be told apart.
        sleep(Duration::from_millis(150)).await;
        assert_eq!(ask(&mut f, "FW?").await.unwrap(), "2.4.6");
        sleep(Duration::from_millis(150)).await;
        assert_eq!(ask(&mut f, "BATT?").await.unwrap(), "86");
        sleep(Duration::from_millis(150)).await;
        assert_eq!(ask(&mut f, "SERIAL?").await.unwrap(), sim::SERIAL);
    }
}
