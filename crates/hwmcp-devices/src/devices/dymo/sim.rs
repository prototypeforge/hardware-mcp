//! A simulated DYMO LabelManager 280. It takes the six opcodes of the D1 tape
//! protocol, answers a status query with one byte, and keeps what it printed.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::VendorUsb;

use super::facade::{ESC, SYN};

/// One label: what was printed between two status queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printed {
    /// Rows of 64 dots, 8 bytes a row.
    pub rows: Vec<u8>,
    /// The tape kind it was told, `ESC C`.
    pub tape: u8,
    /// Bare rows advanced after the last printed row.
    pub advanced: usize,
}

/// The state of the simulated printer, for tests to set and to look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printer {
    /// What `ESC A` answers.
    pub status: u8,
    pub printed: Vec<Printed>,
    /// Rows taken with dots, and bare rows advanced, in all.
    pub rows_taken: usize,
    pub fed: usize,
    pub status_queries: usize,
    pub dot_tab: u8,
    /// Report a general error from this many printed rows on.
    pub fails_after_rows: Option<usize>,
    /// Never answer.
    pub silent: bool,
    tape: u8,
    bytes_a_row: usize,
    current: Vec<u8>,
    advanced: usize,
}

impl Default for Printer {
    fn default() -> Self {
        Self {
            status: 0x40,
            printed: Vec::new(),
            rows_taken: 0,
            fed: 0,
            status_queries: 0,
            dot_tab: 0,
            fails_after_rows: None,
            silent: false,
            tape: 0,
            bytes_a_row: 0,
            current: Vec::new(),
            advanced: 0,
        }
    }
}

impl Printer {
    /// Take bytes from the host; returns the answers they cause.
    fn take(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>> {
        let unknown = || Error::Protocol("the printer does not know this opcode".into());
        let mut answers = Vec::new();
        let mut at = 0;
        let argument = |at: &mut usize| {
            *at += 1;
            data.get(*at - 1).copied().ok_or_else(unknown)
        };
        while at < data.len() {
            match argument(&mut at)? {
                SYN if self.bytes_a_row == 0 => {
                    self.fed += 1;
                    self.advanced += 1;
                }
                SYN => {
                    let row = data.get(at..at + self.bytes_a_row).ok_or_else(unknown)?;
                    at += self.bytes_a_row;
                    self.current.extend_from_slice(row);
                    self.rows_taken += 1;
                    self.advanced = 0;
                    if self.fails_after_rows.is_some_and(|rows| self.rows_taken >= rows) {
                        self.status |= 0x04;
                    }
                }
                ESC => match argument(&mut at)? {
                    b'A' => {
                        self.status_queries += 1;
                        // A label is complete once the tape was advanced after its rows.
                        if !self.current.is_empty() && self.advanced > 0 {
                            let rows = std::mem::take(&mut self.current);
                            self.printed.push(Printed {
                                rows,
                                tape: self.tape,
                                advanced: self.advanced,
                            });
                        }
                        if !self.silent {
                            answers.push(vec![self.status]);
                        }
                    }
                    b'B' => self.dot_tab = argument(&mut at)?,
                    b'C' => self.tape = argument(&mut at)?,
                    b'D' => self.bytes_a_row = usize::from(argument(&mut at)?),
                    b'E' => {}
                    _ => return Err(unknown()),
                },
                _ => return Err(unknown()),
            }
        }
        Ok(answers)
    }
}

struct Usb {
    printer: Arc<Mutex<Printer>>,
    answers: VecDeque<Vec<u8>>,
}

#[async_trait]
impl VendorUsb for Usb {
    async fn control_in(&mut self, _: u8, _: u16, _: u16, _: u16, _: Duration) -> Result<Vec<u8>> {
        Err(Error::Protocol("the device refused the request".into()))
    }

    async fn control_out(&mut self, _: u8, _: u16, _: u16, _: Duration) -> Result<()> {
        Err(Error::Protocol("the device refused the request".into()))
    }

    async fn bulk_out(&mut self, data: &[u8], _timeout: Duration) -> Result<()> {
        let answers = self.printer.lock().unwrap().take(data)?;
        self.answers.extend(answers);
        Ok(())
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        // A printer that stays silent is not waited for in tests.
        self.answers
            .pop_front()
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    fn release(&self) -> u16 {
        0x0100
    }
}

/// A simulated printer whose state the caller can set and look at.
pub fn connect_to(printer: Arc<Mutex<Printer>>) -> Box<dyn VendorUsb> {
    Box::new(Usb {
        printer,
        answers: VecDeque::new(),
    })
}

pub fn connect() -> Box<dyn VendorUsb> {
    connect_to(Arc::new(Mutex::new(Printer::default())))
}
