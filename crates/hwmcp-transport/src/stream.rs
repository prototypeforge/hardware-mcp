//! Newline-terminated messaging over a byte stream: TCP sockets and serial ports.

use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_serial::{SerialPortBuilderExt, SerialStream};

use crate::{block, Transport};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for one text response, to survive a device that never sends a terminator.
const MAX_MESSAGE: usize = 1 << 20;

/// Messages over any byte stream. Text responses end with a newline; binary
/// blocks carry their own length.
pub struct StreamTransport<S> {
    reader: BufReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    /// A block was just read; the terminator that follows it has not arrived yet.
    terminator_pending: bool,
}

/// Raw SCPI over a TCP socket.
pub type TcpTransport = StreamTransport<TcpStream>;
/// SCPI over a serial port (RS-232, USB-CDC, USB-UART bridges).
pub type SerialTransport = StreamTransport<SerialStream>;

impl<S: AsyncRead + AsyncWrite> StreamTransport<S> {
    pub fn new(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
            terminator_pending: false,
        }
    }
}

/// A raw byte stream to an instrument, for protocols that do their own
/// framing (Modbus, serial shells) instead of newline-terminated messages.
pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}

pub type BoxStream = Box<dyn ByteStream>;

/// Open a TCP connection as a raw byte stream.
pub async fn open_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| Error::Timeout(CONNECT_TIMEOUT.as_millis() as u64))?
        .map_err(|e| Error::Transport(format!("cannot connect to {host}:{port}: {e}")))?;
    // Instrument traffic is small request/response messages; do not batch them.
    stream.set_nodelay(true).ok();
    Ok(stream)
}

/// Open a serial port at `baud`, 8 data bits, no parity, 1 stop bit, no flow control.
pub fn open_serial(path: &str, baud: u32) -> Result<SerialStream> {
    tokio_serial::new(path, baud)
        .open_native_async()
        .map_err(|e| Error::Transport(format!("cannot open serial port {path}: {e}")))
}

impl StreamTransport<TcpStream> {
    pub async fn connect(host: &str, port: u16) -> Result<Self> {
        Ok(Self::new(open_tcp(host, port).await?))
    }
}

impl StreamTransport<SerialStream> {
    /// Open a serial port at `baud`, 8 data bits, no parity, 1 stop bit, no flow control.
    pub fn open(path: &str, baud: u32) -> Result<Self> {
        Ok(Self::new(open_serial(path, baud)?))
    }
}

impl<S: AsyncRead + AsyncWrite + Send> StreamTransport<S> {
    /// Drop the terminator left behind by a preceding block, if it is there.
    async fn skip_pending_terminator(&mut self) -> std::io::Result<()> {
        if !std::mem::take(&mut self.terminator_pending) {
            return Ok(());
        }
        for expected in *b"\r\n" {
            if self.reader.fill_buf().await?.first() == Some(&expected) {
                self.reader.consume(1);
            }
        }
        Ok(())
    }

    async fn read_line(&mut self) -> std::io::Result<Vec<u8>> {
        self.skip_pending_terminator().await?;
        let mut buf = Vec::new();
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
                Some(i) => (i + 1, true),
                None => (chunk.len(), false),
            };
            buf.extend_from_slice(&chunk[..take]);
            self.reader.consume(take);
            if done || buf.len() > MAX_MESSAGE {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                return Ok(buf);
            }
        }
    }
}

fn io_error(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::UnexpectedEof => Error::Transport("connection closed by the instrument".into()),
        _ => Error::Transport(format!("read failed: {e}")),
    }
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Send> Transport for StreamTransport<S> {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let mut buf = Vec::with_capacity(message.len() + 1);
        buf.extend_from_slice(message);
        buf.push(b'\n');
        let write = async {
            self.writer.write_all(&buf).await?;
            self.writer.flush().await
        };
        write
            .await
            .map_err(|e| Error::Transport(format!("write failed: {e}")))
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        match tokio::time::timeout(timeout, self.read_line()).await {
            Err(_) => Err(Error::Timeout(timeout.as_millis() as u64)),
            Ok(result) => result.map_err(io_error),
        }
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let read = async {
            self.skip_pending_terminator().await.map_err(io_error)?;
            block::read_from(&mut self.reader).await
        };
        let payload = tokio::time::timeout(timeout, read)
            .await
            .map_err(|_| Error::Timeout(timeout.as_millis() as u64))??;
        self.terminator_pending = true;
        Ok(payload)
    }
}
