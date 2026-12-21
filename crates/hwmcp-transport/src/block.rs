//! IEEE 488.2 definite-length arbitrary block data: `#<n><length><payload>`,
//! where `<n>` is one digit giving the number of digits in `<length>`.
//! Instruments use it for waveforms, screenshots and other binary responses.

use hwmcp_core::{Error, Result};
use tokio::io::{AsyncBufRead, AsyncReadExt};

/// Largest block accepted, to bound memory if a header is corrupt.
pub const MAX_BLOCK: usize = 16 << 20;

fn length_digits(n: u8) -> Result<usize> {
    match n {
        b'1'..=b'9' => Ok(usize::from(n - b'0')),
        b'0' => Err(Error::Protocol(
            "indefinite-length block data (#0) is not supported".into(),
        )),
        _ => Err(Error::Protocol("malformed block header".into())),
    }
}

fn payload_length(digits: &[u8]) -> Result<usize> {
    let length = std::str::from_utf8(digits)
        .ok()
        .and_then(|d| d.parse::<usize>().ok())
        .ok_or_else(|| Error::Protocol("malformed block length".into()))?;
    if length > MAX_BLOCK {
        return Err(Error::Protocol(format!(
            "block of {length} bytes exceeds the {MAX_BLOCK} byte limit"
        )));
    }
    Ok(length)
}

fn not_a_block(found: &[u8]) -> Error {
    let preview = String::from_utf8_lossy(&found[..found.len().min(40)]).into_owned();
    Error::Protocol(format!("expected binary block data, got {preview:?}"))
}

/// Encode a payload as a definite-length block (used by simulators and tests).
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let length = payload.len().to_string();
    let mut out = format!("#{}{length}", length.len()).into_bytes();
    out.extend_from_slice(payload);
    out
}

/// Extract the payload from a complete message holding one block.
/// Used by message-oriented transports (USBTMC), where the message arrives whole.
pub fn parse(message: &[u8]) -> Result<Vec<u8>> {
    let start = message
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(message.len());
    let message = &message[start..];
    if message.first() != Some(&b'#') || message.len() < 2 {
        return Err(not_a_block(message));
    }
    let digits = length_digits(message[1])?;
    let header = 2 + digits;
    if message.len() < header {
        return Err(Error::Protocol("truncated block header".into()));
    }
    let length = payload_length(&message[2..header])?;
    message
        .get(header..header + length)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| {
            Error::Protocol(format!(
                "truncated block: expected {length} bytes, got {}",
                message.len() - header
            ))
        })
}

/// How much of a text response is read where a block was expected.
const NOT_A_BLOCK_PREVIEW: usize = 256;

/// Read one block from a byte stream (TCP, serial), consuming exactly the block.
/// The message terminator that follows is left for the caller.
pub async fn read_from<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => Error::Transport("connection closed by the instrument".into()),
        _ => Error::Transport(format!("read failed: {e}")),
    };
    let mut first = reader.read_u8().await.map_err(io)?;
    while first.is_ascii_whitespace() {
        first = reader.read_u8().await.map_err(io)?;
    }
    if first != b'#' {
        // A text response where a block was expected. Consume the rest of the
        // line so the stream stays aligned with the next response.
        // Only its start is kept, for the message: a peer that never ends the line
        // must not be able to fill memory. What is left unread is discarded when the
        // caller brings the stream back in step.
        let mut line = vec![first];
        while line.len() < NOT_A_BLOCK_PREVIEW {
            match reader.read_u8().await.map_err(io)? {
                b'\n' => break,
                byte => line.push(byte),
            }
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        return Err(not_a_block(&line));
    }
    let digits = length_digits(reader.read_u8().await.map_err(io)?)?;
    let mut header = vec![0u8; digits];
    reader.read_exact(&mut header).await.map_err(io)?;
    let mut payload = vec![0u8; payload_length(&header)?];
    reader.read_exact(&mut payload).await.map_err(io)?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let payload: Vec<u8> = (0..=255).collect();
        let encoded = encode(&payload);
        assert!(encoded.starts_with(b"#3256"));
        assert_eq!(parse(&encoded).unwrap(), payload);
        assert_eq!(parse(&encode(b"")).unwrap(), b"");
    }

    #[test]
    fn parses_real_world_headers() {
        // Rigol pads the length to nine digits; a terminator follows the payload.
        assert_eq!(parse(b"#9000000004\x01\x02\x03\x04\n").unwrap(), [1, 2, 3, 4]);
        assert_eq!(parse(b" #15hello\r\n").unwrap(), b"hello");
        // Payload bytes that look like terminators are data.
        assert_eq!(parse(b"#13\n\n\n\n").unwrap(), b"\n\n\n");
    }

    #[test]
    fn rejects_malformed_blocks() {
        for bad in [
            &b"+3.3E+00"[..],
            b"",
            b"#",
            b"#0abc\n",
            b"#x12",
            b"#3",
            b"#2xx",
            b"#15hell",
        ] {
            assert!(parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        assert!(parse(b"#9999999999").unwrap_err().to_string().contains("limit"));
    }

    #[tokio::test]
    async fn stream_reader_consumes_exactly_the_block() {
        let mut stream = &b"#14ab\ncd\nnext\n"[..];
        assert_eq!(read_from(&mut stream).await.unwrap(), b"ab\nc");
        assert_eq!(stream, b"d\nnext\n");
    }

    #[tokio::test]
    async fn stream_reader_resyncs_after_text() {
        let mut stream = &b"-113 oops\r\n#12ok"[..];
        let error = read_from(&mut stream).await.unwrap_err().to_string();
        assert!(error.contains("-113 oops"), "{error}");
        assert_eq!(read_from(&mut stream).await.unwrap(), b"ok");
    }

    #[tokio::test]
    async fn stream_reader_reports_truncation() {
        let mut stream = &b"#210abc"[..];
        assert!(matches!(read_from(&mut stream).await, Err(Error::Transport(_))));
    }
}
