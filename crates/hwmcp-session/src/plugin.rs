//! Bridge plugins: a program the operator configured that presents some
//! instrument as line-based SCPI on its standard input and output. This is
//! how devices with protocols hardware-mcp does not speak are attached
//! without changing the server.
//!
//! Only the operator can define a plugin (in the configuration file); a
//! model can connect to `plugin://name` but can never choose what runs.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{StreamTransport, Transport};
use tokio::io::Join;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct PluginTransport {
    inner: StreamTransport<Join<ChildStdout, ChildStdin>>,
    /// Kept so the program is stopped when the session ends.
    _child: Child,
}

impl PluginTransport {
    pub fn spawn(name: &str, command: &[String]) -> Result<Self> {
        let failed = |why: String| Error::Transport(format!("plugin {name:?}: {why}"));
        let (program, arguments) = command
            .split_first()
            .ok_or_else(|| failed("no command configured".into()))?;
        let mut child = Command::new(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The program's diagnostics belong in the server's log, not in the protocol.
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| failed(format!("cannot start {program:?}: {e}")))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(failed("its standard streams are not available".into()));
        };
        Ok(Self {
            inner: StreamTransport::new(tokio::io::join(stdout, stdin)),
            _child: child,
        })
    }
}

#[async_trait]
impl Transport for PluginTransport {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        self.inner.write_message(message).await
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.inner.read_message(timeout).await
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.inner.read_block(timeout).await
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
}
