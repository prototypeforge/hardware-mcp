//! As much of gRPC as Saleae's automation API needs: one request, one answer,
//! over HTTP/2 without encryption on this computer.

use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use h2::client::SendRequest;
use hwmcp_core::{Error, InstrumentError, Result};
use hwmcp_transport::BoxStream;
use prost::Message;
use tokio::task::JoinHandle;

const SERVICE: &str = "saleae.automation.Manager";
/// Answers are ids and short lists; data goes through files.
const MAX_ANSWER: usize = 4 * 1024 * 1024;
/// The server explains a refused setting by listing the valid ones, so its messages can be long.
const MAX_MESSAGE_CHARS: usize = 1500;

/// gRPC status codes.
const ABORTED: u32 = 10;
const UNIMPLEMENTED: u32 = 12;

pub struct Grpc {
    send: SendRequest<Bytes>,
    connection: JoinHandle<()>,
}

impl Drop for Grpc {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

fn lost(e: impl std::fmt::Display) -> Error {
    Error::Transport(format!(
        "the link to Saleae Logic 2 failed: {e}; reconnect the device"
    ))
}

impl Grpc {
    pub async fn connect(stream: BoxStream, patience: Duration) -> Result<Self> {
        let handshake = h2::client::handshake(stream);
        let (send, connection) = tokio::time::timeout(patience, handshake)
            .await
            .map_err(|_| Error::Timeout(patience.as_millis() as u64))?
            .map_err(lost)?;
        let connection = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(Self { send, connection })
    }

    /// Call `method`. After `patience` the call is cancelled and [`Error::Timeout`] returned;
    /// the link stays usable.
    pub async fn call<Q: Message, A: Message + Default>(
        &mut self,
        method: &str,
        request: &Q,
        patience: Duration,
    ) -> Result<A> {
        // Dropping the unfinished call resets its stream, which cancels it at the server.
        let body = tokio::time::timeout(patience, self.exchange(method, request.encode_to_vec()))
            .await
            .map_err(|_| Error::Timeout(patience.as_millis() as u64))??;
        A::decode(body).map_err(|e| Error::Protocol(format!("Logic 2 answered {method} with {e}")))
    }

    async fn exchange(&mut self, method: &str, message: Vec<u8>) -> Result<Bytes> {
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("http://127.0.0.1/{SERVICE}/{method}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(())
            .expect("a fixed request");
        let mut send = self.send.clone().ready().await.map_err(lost)?;
        let (answer, mut body) = send.send_request(request, false).map_err(lost)?;
        body.send_data(frame(&message), true).map_err(lost)?;
        let answer = answer.await.map_err(lost)?;
        if answer.status() != http::StatusCode::OK {
            return Err(Error::Protocol(format!(
                "this is not a Saleae automation server: it answered HTTP {}",
                answer.status().as_u16()
            )));
        }
        // A refusal can come without a body, with the status in the headers.
        let headers = answer.headers().clone();
        let mut body = answer.into_body();
        let mut data = BytesMut::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.map_err(lost)?;
            let _ = body.flow_control().release_capacity(chunk.len());
            if data.len() + chunk.len() > MAX_ANSWER {
                return Err(Error::Protocol(format!("the answer to {method} is too long")));
            }
            data.extend_from_slice(&chunk);
        }
        let trailers = body.trailers().await.map_err(lost)?.unwrap_or_default();
        let field = |name: &str| {
            let value = trailers.get(name).or_else(|| headers.get(name))?;
            Some(String::from_utf8_lossy(value.as_bytes()).into_owned())
        };
        let status = field("grpc-status").and_then(|s| s.trim().parse().ok());
        match status {
            Some(0) => unframe(data.freeze(), method),
            Some(code) => Err(refusal(
                code,
                &percent_decode(&field("grpc-message").unwrap_or_default()),
            )),
            None => Err(Error::Protocol(format!(
                "the answer to {method} has no gRPC status"
            ))),
        }
    }
}

/// A message with its gRPC prefix: not compressed, and its length.
pub fn frame(message: &[u8]) -> Bytes {
    let mut framed = BytesMut::with_capacity(5 + message.len());
    framed.put_u8(0);
    framed.put_u32(message.len() as u32);
    framed.put_slice(message);
    framed.freeze()
}

/// The one message in a gRPC body.
pub fn unframe(mut body: Bytes, method: &str) -> Result<Bytes> {
    let bad = || Error::Protocol(format!("the body of {method} is not one plain gRPC message"));
    if body.len() < 5 || body.get_u8() != 0 {
        return Err(bad());
    }
    let length = body.get_u32() as usize;
    (body.len() == length).then_some(body).ok_or_else(bad)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(bytes[at]));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the server refused, in its own words. It sends its errors as `<code>: <message>`.
fn refusal(status: u32, message: &str) -> Error {
    let message = hwmcp_core::short_device_text(&message.replace('\n', " "), MAX_MESSAGE_CHARS);
    match status {
        ABORTED => {
            let (code, why) = match message.split_once(": ") {
                Some((code, why)) if code.parse::<i32>().is_ok() => (code.parse().unwrap(), why.to_string()),
                _ => (0, message),
            };
            Error::Instrument(vec![InstrumentError { code, message: why }])
        }
        UNIMPLEMENTED => Error::Unsupported(format!(
            "this version of Logic 2 does not have this function ({message}); update it"
        )),
        _ => Error::Protocol(format!("Logic 2 failed with gRPC status {status}: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_carry_exactly_one_plain_message() {
        assert_eq!(&frame(b"ab")[..], [0, 0, 0, 0, 2, b'a', b'b']);
        assert_eq!(&unframe(frame(b"ab"), "X").unwrap()[..], b"ab");
        for bad in [
            &[][..],
            &[0, 0, 0, 0],
            &[1, 0, 0, 0, 0],
            &[0, 0, 0, 0, 2, 1],
            &[0, 0, 0, 0, 0, 1],
        ] {
            assert!(unframe(Bytes::copy_from_slice(bad), "X").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refusals_keep_the_servers_code_and_words() {
        let Error::Instrument(errors) = refusal(ABORTED, &percent_decode("10: bad rate%3A 5%0Avalid: 10"))
        else {
            panic!("not an instrument error");
        };
        assert_eq!(errors[0].code, 10);
        assert_eq!(errors[0].message, "bad rate: 5 valid: 10");
        assert!(matches!(refusal(UNIMPLEMENTED, "x"), Error::Unsupported(_)));
        assert!(matches!(refusal(14, "x"), Error::Protocol(_)));
        assert_eq!(percent_decode("100% %zz %C5%82"), "100% %zz ł");
    }
}
