//! The WCH CH9143, a bridge between USB, a UART and Bluetooth Low Energy, on its
//! USB serial port, and a façade that lets it be driven with text messages like
//! every other instrument.
//!
//! What goes into one of the three comes out of the other two. With its AT pin
//! low, a switch on most boards, the chip instead takes AT commands: a line
//! `AT+<name>?` or `AT+<name>=<value>`, answered with the value and `OK`, or
//! `ERR:` and a code. It has no other way to tell the two apart, so the adapter
//! sends an AT command only after the chip has answered the test for it, and
//! no data after that.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?` | `CH9143` |
//! | `DATA:WRITE <hex>`, `DATA:READ? <count> <ms>` | send; receive what comes within a time |
//! | `AT:TEST?` | `ON` if the chip takes AT commands, else `OFF`; the test goes out as data then |
//! | `AT:INFO?` | addresses, connection interval, power, UART settings and calibration, as JSON |
//! | `AT:POWER <dbm>` | Bluetooth transmit power |
//! | `AT:INTERVAL <min> <max>` | connection interval in steps of 1.25 ms |
//! | `AT:UART <baud> <8N1 ...> <ms>` | settings of the UART after power-up, and its time-out |
use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Instant};

/// Most bytes one command sends or returns.
pub const MAX_BYTES: usize = 4096;
/// How long the chip may take to answer.
const PATIENCE: Duration = Duration::from_millis(500);
/// Transmit power in dBm by the number the chip has for it.
const POWERS: [i32; 8] = [0, 1, 2, 3, -3, -8, -14, -20];
const BAUDS: [u32; 6] = [9600, 19_200, 38_400, 57_600, 115_200, 1_000_000];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Model,
    Write(Vec<u8>),
    Read {
        count: usize,
        wait: Duration,
    },
    Test,
    Info,
    /// The chip's number for the power.
    Power(usize),
    Interval(u16, u16),
    /// As the chip takes it: baud, data bits, stop bits, parity, time-out.
    Uart(String),
}

impl Command {
    /// Parse one façade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let number = |s: &str, low: u32, high: u32, what: &str| {
            s.parse::<u32>()
                .ok()
                .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
                .filter(|n| (low..=high).contains(n))
                .ok_or_else(|| format!("{what} {s:?} is not a number from {low} to {high}"))
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["DATA:WRITE", hex] => {
                let digits = hex.as_bytes();
                if digits.is_empty() || digits.len() % 2 != 0 || !digits.iter().all(u8::is_ascii_hexdigit) {
                    return Err(format!("{hex:?} is not a string of hex bytes"));
                }
                if digits.len() / 2 > MAX_BYTES {
                    return Err(format!("{} bytes, at most {MAX_BYTES}", digits.len() / 2));
                }
                Self::Write(
                    (0..hex.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|e| e.to_string()))
                        .collect::<std::result::Result<_, _>>()?,
                )
            }
            ["DATA:READ?", count, ms] => Self::Read {
                count: number(count, 1, MAX_BYTES as u32, "count")? as usize,
                wait: Duration::from_millis(number(ms, 1, 3000, "time")?.into()),
            },
            ["AT:TEST?"] => Self::Test,
            ["AT:INFO?"] => Self::Info,
            ["AT:POWER", dbm] => Self::Power(
                POWERS
                    .iter()
                    .position(|p| p.to_string() == *dbm)
                    .ok_or_else(|| format!("{dbm:?} dBm is not one of {POWERS:?}"))?,
            ),
            ["AT:INTERVAL", low, high] => {
                // The range of the Bluetooth standard: 7.5 ms to 4 s.
                let low = number(low, 6, 3200, "the shortest interval")?;
                let high = number(high, low, 3200, "the longest interval")?;
                Self::Interval(low as u16, high as u16)
            }
            ["AT:UART", baud, format, ms] => {
                let baud = number(baud, 9600, 1_000_000, "baud rate")?;
                if !BAUDS.contains(&baud) {
                    return Err(format!("{baud} baud is not one of {BAUDS:?}"));
                }
                let [b'8', parity @ (b'N' | b'O' | b'E'), stop @ (b'1' | b'2')] = format.as_bytes() else {
                    return Err(format!("{format:?} is not one of 8N1, 8N2, 8O1, 8O2, 8E1, 8E2"));
                };
                let parity = match parity {
                    b'N' => 0,
                    b'O' => 1,
                    _ => 2,
                };
                let ms = number(ms, 1, 1000, "time-out")?;
                Self::Uart(format!("{baud},8,{},{parity},{ms}", stop - b'0'))
            }
            _ => return Err(format!("{text:?} is not a CH9143 facade command")),
        })
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// The answer in what has come so far: `None` until it is complete.
fn answer(received: &str) -> Option<std::result::Result<String, String>> {
    if let Some(value) = received.strip_suffix("OK\r\n") {
        return Some(Ok(value.trim().to_string()));
    }
    let (_, code) = received.strip_suffix("\r\n")?.rsplit_once("ERR:")?;
    let why = match code {
        "01" => "it has no buffer free; try again",
        "02" => "it does not accept that value",
        "03" => "it does not support that in its present mode",
        "04" => "it is busy; try again",
        _ => "it reported an unknown error",
    };
    Some(Err(format!("{why} (error {code})")))
}

/// An address as it is usually written; the chip sends its lowest byte first.
fn address(sent: &str) -> Value {
    let mut bytes: Vec<&str> = sent.split(':').collect();
    if bytes.len() != 6 || bytes.iter().all(|b| *b == "00") {
        return Value::Null;
    }
    bytes.reverse();
    json!(bytes.join(":"))
}

pub struct Facade {
    /// Gone after the port failed.
    stream: Option<BoxStream>,
    /// The chip answered the test: it takes AT commands, not data.
    commands: bool,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

/// Why a command stopped: a broken link, or a refusal that leaves the link usable.
enum Stop {
    Link(Error),
    Refused(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Link(e)
    }
}

impl Facade {
    /// Take the open port. Nothing is sent: it would come out of the UART.
    pub fn new(stream: BoxStream) -> Self {
        Self {
            stream: Some(stream),
            commands: false,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        }
    }

    fn stream(&mut self) -> Result<&mut BoxStream> {
        self.stream
            .as_mut()
            .ok_or_else(|| Error::Transport("reconnect the CH9143 after its port failed".into()))
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        // At 9600 baud 4096 bytes take 4.3 s to leave.
        let sent = timeout(Duration::from_secs(8), self.stream()?.write_all(bytes)).await;
        match sent {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.stream = None;
                Err(Error::Transport(e.to_string()))
            }
            Err(_) => {
                self.stream = None;
                Err(Error::Timeout(8000))
            }
        }
    }

    /// What comes until `enough` says so, or the time is over.
    async fn receive(
        &mut self,
        count: usize,
        wait: Duration,
        enough: impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>> {
        let deadline = Instant::now() + wait;
        let mut got = Vec::new();
        let mut chunk = [0u8; 512];
        while got.len() < count && !enough(&got) {
            let left = deadline.saturating_duration_since(Instant::now());
            let room = (count - got.len()).min(chunk.len());
            match timeout(left, self.stream()?.read(&mut chunk[..room])).await {
                Err(_) => break,
                Ok(Ok(n)) if n > 0 => got.extend_from_slice(&chunk[..n]),
                Ok(_) => {
                    self.stream = None;
                    return Err(Error::Transport("the CH9143 disconnected".into()));
                }
            }
        }
        Ok(got)
    }

    /// Send one AT line. `None`: no answer.
    async fn at(&mut self, line: &str) -> Result<Option<std::result::Result<String, String>>> {
        // Forget what came in before.
        self.receive(MAX_BYTES, Duration::from_millis(5), |_| false)
            .await?;
        self.send(format!("{line}\r\n").as_bytes()).await?;
        let got = self
            .receive(MAX_BYTES, PATIENCE, |b| {
                answer(&String::from_utf8_lossy(b)).is_some()
            })
            .await?;
        Ok(answer(&String::from_utf8_lossy(&got)))
    }

    async fn command(&mut self, line: &str) -> std::result::Result<String, Stop> {
        if !self.commands {
            return Err(Stop::Refused(
                "the chip is not known to take AT commands: set its AT switch on, then run at.test".into(),
            ));
        }
        match self.at(line).await? {
            Some(Ok(value)) => Ok(value),
            Some(Err(why)) => Err(Stop::Refused(format!("the CH9143 refused {line}: {why}"))),
            None => {
                self.commands = false;
                Err(Stop::Refused(format!(
                    "the CH9143 did not answer {line}; is its AT switch still on?"
                )))
            }
        }
    }

    async fn info(&mut self) -> std::result::Result<Value, Stop> {
        let own = self.command("AT+MAC?").await?;
        let peer = self.command("AT+CCADD?").await?;
        let interval = self.command("AT+CONNINTER?").await?;
        let power = self.command("AT+TPL?").await?;
        let uart = self.command("AT+UART?").await?;
        let clock = self.command("AT+LSICALI?").await?;
        let radio = self.command("AT+RFCALI?").await?;
        let dbm = power.parse::<usize>().ok().and_then(|n| POWERS.get(n));
        let mut out = json!({
            "address": address(&own),
            "connected_to": address(&peer),
            "interval": interval,
            "power_dbm": dbm,
            "clock_calibration": clock,
            "radio_calibration": radio,
        });
        let fields: Vec<&str> = uart.split(',').collect();
        out["uart"] = match fields.as_slice() {
            [baud, bits, stop, parity, ms] => json!({
                "baud": baud.parse::<u32>().ok(),
                "format": format!("{bits}{}{stop}", match *parity { "0" => "N", "1" => "O", "2" => "E", _ => "?" }),
                "timeout_ms": ms.parse::<u32>().ok(),
            }),
            _ => json!(uart),
        };
        Ok(out)
    }

    /// Send data, or a refusal when the chip would take it for commands.
    fn need_data(&self) -> std::result::Result<(), Stop> {
        if self.commands {
            return Err(Stop::Refused(
                "the chip takes AT commands now; set its AT switch off, then run at.test".into(),
            ));
        }
        Ok(())
    }

    async fn run(&mut self, command: Command) -> std::result::Result<Option<String>, Stop> {
        Ok(match command {
            Command::Model => Some("CH9143".into()),
            Command::Write(data) => {
                self.need_data()?;
                self.send(&data).await?;
                None
            }
            Command::Read { count, wait } => {
                self.need_data()?;
                let got = self.receive(count, wait, |_| false).await?;
                let hex: String = got.iter().map(|b| format!("{b:02X}")).collect();
                Some(
                    json!({"count": got.len(), "hex": hex, "text": String::from_utf8_lossy(&got)})
                        .to_string(),
                )
            }
            Command::Test => {
                self.commands = matches!(self.at("AT...").await?, Some(Ok(_)));
                Some(if self.commands { "ON" } else { "OFF" }.into())
            }
            Command::Info => Some(self.info().await?.to_string()),
            Command::Power(n) => {
                self.command(&format!("AT+TPL={n}")).await?;
                None
            }
            Command::Interval(low, high) => {
                self.command(&format!("AT+CONNINTER={low}-{high}")).await?;
                None
            }
            Command::Uart(settings) => {
                self.command(&format!("AT+UART={settings}")).await?;
                None
            }
        })
    }
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // Refusals are queued like an instrument's error queue, for the SCPI client to collect.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            let reply = match self.errors.pop_front() {
                Some((code, why)) => format!("{code},\"{}\"", why.replace('"', "'")),
                None => "0,\"No error\"".into(),
            };
            self.responses.push_back(reply);
            return Ok(());
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await {
            Ok(Some(answer)) => self.responses.push_back(answer),
            Ok(None) => {}
            Err(Stop::Refused(why)) => self.errors.push_back((-200, format!("Execution error; {why}"))),
            Err(Stop::Link(e)) => return Err(e),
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
        Err(Error::Unsupported("no CH9143 block access".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(Command::parse("AT:POWER -8"), Ok(Command::Power(5)));
        assert_eq!(
            Command::parse("AT:UART 1000000 8E2 50"),
            Ok(Command::Uart("1000000,8,2,2,50".into()))
        );
        for bad in [
            "AT:POWER 4",
            "AT:INTERVAL 20 10",
            "AT:INTERVAL 5 10",
            "AT:UART 4800 8N1 50",
            "AT:UART 9600 7N1 50",
            "DATA:WRITE 0",
            "DATA:READ? 0 10",
            "AT+MAC=00:00:00:00:00:00",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn the_datasheets_answers_are_read() {
        assert_eq!(answer("OK\r\n"), Some(Ok(String::new())));
        assert_eq!(
            answer("05:DF:39:4C:99:B4\r\nOK\r\n"),
            Some(Ok("05:DF:39:4C:99:B4".into()))
        );
        assert_eq!(answer("05:DF:39:4C:99:B4\r\n"), None);
        assert!(matches!(answer("\r\nERR:02\r\n"), Some(Err(why)) if why.contains("value")));
        assert_eq!(address("05:DF:39:4C:99:B4"), json!("B4:99:4C:39:DF:05"));
        assert_eq!(address("00:00:00:00:00:00"), Value::Null);
    }
}
