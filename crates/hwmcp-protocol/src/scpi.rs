//! SCPI over any [`Transport`]: queries, identification, error queue.

use std::time::Duration;

use hwmcp_core::{Error, Identity, InstrumentError, Result};
use hwmcp_transport::Transport;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// Stop draining after this many entries so a misbehaving device cannot loop us forever.
const MAX_ERROR_QUEUE: usize = 32;

/// The longest reply of several lines that is read, in bytes.
const MAX_LINES_BYTES: usize = 64 * 1024;

/// How many stale lines to read past while looking for the sentinel's answer.
const MAX_STALE_REPLIES: usize = 16;

pub struct ScpiClient {
    transport: Box<dyn Transport>,
    timeout: Duration,
    /// A read failed on a transport that cannot tell replies apart: the answer
    /// may still arrive, and would be taken for the answer to the next query.
    out_of_step: bool,
    /// The instrument's `*IDN?` response, the one reply known in advance.
    idn: Option<String>,
}

impl ScpiClient {
    pub fn new(transport: Box<dyn Transport>) -> Self {
        Self {
            transport,
            timeout: DEFAULT_TIMEOUT,
            out_of_step: false,
            idn: None,
        }
    }

    /// How long an ordinary reply may take.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Give the transport back, for example after identifying a device.
    pub fn into_transport(self) -> Box<dyn Transport> {
        self.transport
    }

    /// Send a command that produces no response.
    pub async fn write(&mut self, command: &str) -> Result<()> {
        let command = check_command(command)?;
        // Input waiting before anything is asked answers an earlier request, or nobody.
        if !self.out_of_step && self.transport.has_unread_input().await {
            self.out_of_step = true;
        }
        self.regain_step().await?;
        self.transport.write_message(command.as_bytes()).await
    }

    /// Whether a failed read has left replies and requests possibly out of step.
    pub fn is_out_of_step(&self) -> bool {
        self.out_of_step
    }

    /// Note the outcome of a read: a failed one may be answered later.
    fn after_read<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() && self.transport.unframed() {
            self.out_of_step = true;
        }
        result
    }

    /// Before sending anything after a failed read, make sure the next reply
    /// read will be the answer to the next query: discard what has arrived,
    /// then ask for the one reply known in advance and read until it comes.
    /// Nothing else is sent until that has worked.
    async fn regain_step(&mut self) -> Result<()> {
        if !self.out_of_step {
            return Ok(());
        }
        self.transport.discard_input().await?;
        if let Some(idn) = self.idn.clone() {
            self.transport.write_message(b"*IDN?").await?;
            let mut stale = 0;
            loop {
                let line = match self.transport.read_message(self.timeout).await {
                    Ok(line) => line,
                    Err(Error::Timeout(_)) => {
                        return Err(Error::Protocol(format!(
                            "the instrument has not answered since an earlier query timed out \
                             (waited another {} ms); it may still be busy with that query. \
                             Nothing further was sent. Try again later, or reconnect",
                            self.timeout.as_millis()
                        )))
                    }
                    Err(other) => return Err(other),
                };
                if hwmcp_core::device_text(String::from_utf8_lossy(&line).trim()) == idn {
                    break;
                }
                stale += 1;
                if stale > MAX_STALE_REPLIES {
                    return Err(Error::Protocol(
                        "the instrument's replies no longer match what is asked; reconnect".into(),
                    ));
                }
            }
            // An instrument that answered the earlier query twice over has more in flight.
            self.transport.discard_input().await?;
        }
        self.out_of_step = false;
        Ok(())
    }

    /// Send a query and return its response as text.
    pub async fn query(&mut self, command: &str) -> Result<String> {
        self.query_within(command, self.timeout).await
    }

    /// Like [`query`](Self::query), for operations that take longer than an ordinary reply.
    pub async fn query_within(&mut self, command: &str, timeout: Duration) -> Result<String> {
        self.write(command).await?;
        let read = self.transport.read_message(timeout).await;
        let bytes = self.after_read(read)?;
        String::from_utf8(bytes)
            .map(|s| hwmcp_core::device_text(s.trim()))
            .map_err(|_| Error::Protocol("response is not valid text".into()))
    }

    /// Send a query whose response is several lines, ended by an empty one.
    /// A transport with framing of its own hands them over as one message.
    pub async fn query_lines(&mut self, command: &str) -> Result<String> {
        self.write(command).await?;
        let mut text = String::new();
        loop {
            let read = self.transport.read_message(self.timeout).await;
            let part = self.after_read(read)?;
            let part = String::from_utf8_lossy(&part);
            let part = part.trim();
            if part.is_empty() {
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
            if !self.transport.unframed() {
                break;
            }
            if text.len() > MAX_LINES_BYTES {
                // The rest is still coming and must not answer the next query.
                self.out_of_step = true;
                return Err(Error::Protocol(format!(
                    "the reply did not end within {MAX_LINES_BYTES} bytes"
                )));
            }
        }
        Ok(hwmcp_core::device_text(&text))
    }

    /// Send a query whose response is a binary block; return the block's payload.
    pub async fn query_block(&mut self, command: &str, timeout: Duration) -> Result<Vec<u8>> {
        self.write(command).await?;
        let read = self.transport.read_block(timeout).await;
        self.after_read(read)
    }

    pub async fn query_f64(&mut self, command: &str) -> Result<f64> {
        let response = self.query(command).await?;
        parse_f64(&response)
    }

    pub async fn identify(&mut self) -> Result<Identity> {
        let response = self.query("*IDN?").await?;
        let identity = Identity::parse_idn(&response)?;
        self.idn = Some(response);
        Ok(identity)
    }

    /// Read the error queue until it reports "no error".
    pub async fn drain_errors(&mut self) -> Result<Vec<InstrumentError>> {
        let mut errors = Vec::new();
        while errors.len() < MAX_ERROR_QUEUE {
            match parse_error(&self.query("SYSTem:ERRor?").await?)? {
                Some(e) => errors.push(e),
                None => break,
            }
        }
        Ok(errors)
    }
}

/// The longest error queue message that is kept.
const ERROR_MESSAGE_CHARS: usize = 200;

/// A command must be a single line; an embedded newline would smuggle in a second message.
fn check_command(command: &str) -> Result<&str> {
    let command = command.trim();
    if command.is_empty() {
        return Err(Error::Protocol("empty command".into()));
    }
    if command.contains(['\n', '\r']) {
        return Err(Error::Protocol("command must be a single line".into()));
    }
    Ok(command)
}

/// True if the message asks the instrument for a response.
pub fn is_query(command: &str) -> bool {
    // The header ends at the first whitespace; arguments may legally contain '?'.
    command
        .split(';')
        .any(|part| part.split_whitespace().next().is_some_and(|h| h.ends_with('?')))
}

/// Parse an SCPI numeric response (NR1/NR2/NR3), tolerating a trailing unit suffix.
pub fn parse_f64(response: &str) -> Result<f64> {
    let (first, rest) = response.split_once(',').unwrap_or((response, ""));
    // `0,"No error"` is an error queue entry, not a reading of zero.
    if rest.trim_start().starts_with('"') {
        return Err(Error::Protocol(format!("expected a number, got {response:?}")));
    }
    let first = first.trim();
    let numeric: String = first
        .char_indices()
        .take_while(|&(i, c)| {
            c.is_ascii_digit()
                || matches!(c, '+' | '-' | '.')
                || (matches!(c, 'e' | 'E')
                    && first[i + 1..].starts_with(|n: char| n.is_ascii_digit() || n == '+' || n == '-'))
        })
        .map(|(_, c)| c)
        .collect();
    numeric
        .parse()
        .map_err(|_| Error::Protocol(format!("expected a number, got {response:?}")))
}

/// Parse a `SYST:ERR?` response such as `-113,"Undefined header"`. `0` means no error.
pub fn parse_error(response: &str) -> Result<Option<InstrumentError>> {
    let (code, message) = response.split_once(',').unwrap_or((response, ""));
    let code: i32 = code.trim().parse().map_err(|_| {
        Error::Protocol(format!(
            "unexpected error queue entry: {:?}",
            hwmcp_core::short_device_text(response, 80)
        ))
    })?;
    Ok((code != 0).then(|| InstrumentError {
        code,
        message: hwmcp_core::short_device_text(message.trim().trim_matches('"'), ERROR_MESSAGE_CHARS),
    }))
}

/// Match a received command header against an SCPI pattern like `MEASure:VOLTage:DC?`.
///
/// Each node may be given in short form (the uppercase part, `MEAS`) or long form
/// (`MEASURE`), case-insensitively. A leading colon is ignored.
pub fn header_matches(pattern: &str, header: &str) -> bool {
    let mut p = pattern.trim_start_matches(':').split(':');
    let mut h = header.trim().trim_start_matches(':').split(':');
    loop {
        match (p.next(), h.next()) {
            (None, None) => return true,
            (Some(p), Some(h)) if node_matches(p, h) => {}
            _ => return false,
        }
    }
}

fn node_matches(pattern: &str, node: &str) -> bool {
    let (pattern, node) = match (pattern.strip_suffix('?'), node.strip_suffix('?')) {
        (Some(p), Some(n)) => (p, n),
        (None, None) => (pattern, node),
        _ => return false,
    };
    let short: String = pattern.chars().filter(|c| !c.is_ascii_lowercase()).collect();
    node.eq_ignore_ascii_case(&short) || node.eq_ignore_ascii_case(pattern)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_matching() {
        let p = "MEASure:VOLTage:DC?";
        for ok in ["MEAS:VOLT:DC?", "measure:voltage:dc?", ":Meas:Voltage:DC?"] {
            assert!(header_matches(p, ok), "{ok}");
        }
        for bad in [
            "MEAS:VOLT:DC",
            "MEAS:VOLT:AC?",
            "MEA:VOLT:DC?",
            "MEAS:VOLT?",
            "MEAS:VOLT:DC:X?",
        ] {
            assert!(!header_matches(p, bad), "{bad}");
        }
        assert!(header_matches("*IDN?", "*idn?"));
        assert!(header_matches("SYSTem:ERRor?", "SYST:ERR?"));
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_f64("+3.29870000E+00").unwrap(), 3.2987);
        assert_eq!(parse_f64("-12").unwrap(), -12.0);
        assert_eq!(parse_f64("1.5 V").unwrap(), 1.5);
        assert_eq!(parse_f64("2.5E-3VDC").unwrap(), 2.5e-3);
        assert_eq!(parse_f64("1.0,2.0").unwrap(), 1.0);
        assert!(parse_f64("ON").is_err());
        assert!(parse_f64("").is_err());
    }

    #[test]
    fn error_queue_entries() {
        assert_eq!(parse_error("+0,\"No error\"").unwrap(), None);
        assert_eq!(parse_error("0").unwrap(), None);
        let e = parse_error("-113,\"Undefined header\"").unwrap().unwrap();
        assert_eq!((e.code, e.message.as_str()), (-113, "Undefined header"));
        assert!(parse_error("what").is_err());
    }

    #[test]
    fn query_detection() {
        assert!(is_query("*IDN?"));
        assert!(is_query("MEAS:VOLT:DC? 10,0.001"));
        assert!(is_query("CONF:VOLT:DC;:READ?"));
        assert!(!is_query("*RST"));
        assert!(!is_query("DISP:TEXT \"ready?\""));
    }

    #[test]
    fn rejects_multiline_commands() {
        assert!(check_command("*RST\nOUTP ON").is_err());
        assert!(check_command("  ").is_err());
        assert_eq!(check_command(" *RST ").unwrap(), "*RST");
    }
}
