//! Instruments with a text shell on a serial port (the NanoVNA family, many
//! small USB gadgets): you send a command line, the device echoes it, prints
//! any output and then a prompt.
//!
//! The façade lets such instruments be driven through the same command model
//! as SCPI instruments. In a driver, a template whose first word ends in `?`
//! is a query: the `?` is dropped, the command is sent and its output is the
//! reply (lines joined with `\n`). Any other template is sent as it is, and
//! whatever the device prints in return counts as an error message. It
//! answers `SYSTem:ERRor?` from its own queue.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use tokio::io::AsyncReadExt;

/// Upper bound for one command's output.
const MAX_OUTPUT: usize = 4 << 20;

/// How a shell talks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSettings {
    /// What the device prints when it is ready for a command, e.g. `ch> `.
    pub prompt: String,
    /// What ends a command line, usually `\r`.
    pub terminator: String,
    /// Whether the device repeats the command line before its output.
    pub echo: bool,
    /// Output consisting of one line with this ending means "unknown command"
    /// (the NanoVNA prints `foo?`). Empty to disable.
    pub error_suffix: String,
}

pub struct ShellFacade {
    stream: BoxStream,
    settings: ShellSettings,
    buffer: Vec<u8>,
    /// The command whose output has not been collected yet, and whether it was a query.
    awaiting: Option<(String, bool)>,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
    /// How long to wait for the output of a command nobody reads the reply of.
    patience: Duration,
    /// The reader of the command in `awaiting` gave up waiting. Its output,
    /// when it comes, answers nobody and must not be queued as a response.
    abandoned: bool,
}

impl ShellFacade {
    /// Wrap a stream and get the shell to a fresh prompt.
    pub async fn connect(stream: BoxStream, settings: ShellSettings, patience: Duration) -> Result<Self> {
        if settings.prompt.is_empty() || settings.terminator.is_empty() {
            return Err(Error::Driver("a shell needs a prompt and a terminator".into()));
        }
        let mut shell = Self {
            stream,
            settings,
            buffer: Vec::new(),
            awaiting: None,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
            patience,
            abandoned: false,
        };
        // An empty line makes the device print its prompt, whatever state it was in.
        shell.send("").await?;
        shell.until_prompt(patience).await.map_err(|e| match e {
            Error::Timeout(_) => Error::Protocol(format!(
                "no {:?} prompt; this does not look like the expected shell",
                shell.settings.prompt
            )),
            other => other,
        })?;
        Ok(shell)
    }

    async fn send(&mut self, line: &str) -> Result<()> {
        let io = |e: std::io::Error| Error::Transport(format!("shell connection failed: {e}"));
        let bytes = format!("{line}{}", self.settings.terminator);
        hwmcp_transport::write_all_within(&mut self.stream, bytes.as_bytes())
            .await
            .map_err(io)
    }

    /// Read up to the next prompt and return what came before it. Cancel safe.
    async fn until_prompt(&mut self, timeout: Duration) -> Result<String> {
        let prompt = self.settings.prompt.as_bytes().to_vec();
        let receive = async {
            // What was searched already holds no prompt; only its tail can start one.
            let mut from = 0;
            loop {
                let found = self.buffer[from..]
                    .windows(prompt.len())
                    .position(|w| w == prompt)
                    .map(|at| at + from);
                if let Some(at) = found {
                    let output = String::from_utf8_lossy(&self.buffer[..at]).into_owned();
                    self.buffer.drain(..at + prompt.len());
                    return Ok(output);
                }
                from = self.buffer.len().saturating_sub(prompt.len() - 1);
                if self.buffer.len() > MAX_OUTPUT {
                    // Keeping it would fail every later command on the same full buffer.
                    self.buffer = Vec::new();
                    self.abandoned = true;
                    return Err(Error::Protocol("shell output exceeds the size limit".into()));
                }
                let read = self
                    .stream
                    .read_buf(&mut self.buffer)
                    .await
                    .map_err(|e| Error::Transport(format!("shell connection failed: {e}")))?;
                if read == 0 {
                    return Err(Error::Transport("the device closed the connection".into()));
                }
            }
        };
        tokio::time::timeout(timeout, receive)
            .await
            .map_err(|_| Error::Timeout(timeout.as_millis() as u64))?
    }

    /// Collect the output of the command last sent.
    async fn collect(&mut self, timeout: Duration) -> Result<()> {
        let Some((line, query)) = self.awaiting.clone() else {
            return Ok(());
        };
        let output = self.until_prompt(timeout).await?;
        self.awaiting = None;
        if std::mem::take(&mut self.abandoned) {
            return Ok(());
        }
        let mut lines: Vec<&str> = output.lines().map(str::trim_end).collect();
        if self.settings.echo && lines.first().is_some_and(|first| first.trim() == line) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|last| last.is_empty()) {
            lines.pop();
        }
        let suffix = &self.settings.error_suffix;
        let unknown = !suffix.is_empty() && lines.len() == 1 && lines[0].ends_with(suffix.as_str());
        if unknown {
            self.errors
                .push_back((-113, format!("Unknown command: {}", lines[0])));
        } else if query {
            self.responses.push_back(lines.join("\n"));
        } else if !lines.is_empty() {
            // A command that should be silent said something: usually a usage message.
            self.errors.push_back((-100, lines.join(" / ")));
        }
        Ok(())
    }
}

#[async_trait]
impl Transport for ShellFacade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        // The previous command's output must be out of the way first.
        self.collect(self.patience).await?;
        // A response nobody read answers an earlier request, not the one being sent.
        self.responses.clear();
        let text = String::from_utf8_lossy(message);
        let text = text.trim();
        let (header, arguments) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        if crate::scpi::header_matches("SYSTem:ERRor?", header) {
            self.responses.push_back(match self.errors.pop_front() {
                Some((code, message)) => format!("{code},\"{}\"", message.replace('"', "'")),
                None => "0,\"No error\"".into(),
            });
            return Ok(());
        }
        let query = header.ends_with('?');
        let line = format!("{} {}", header.trim_end_matches('?'), arguments.trim());
        let line = line.trim().to_string();
        self.send(&line).await?;
        self.awaiting = Some((line, query));
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        if let Err(e) = self.collect(timeout).await {
            self.abandoned = self.awaiting.is_some();
            return Err(e);
        }
        self.responses
            .pop_front()
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported(
            "shell instruments have no binary block data".into(),
        ))
    }
}
