//! Minimal RTSP/1.0 framing for the WFD control channel.

use thirai_core::{CastError, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub start_line: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Status code when this is a response.
    pub fn status(&self) -> Option<u16> {
        self.start_line
            .strip_prefix("RTSP/1.0 ")?
            .split(' ')
            .next()?
            .parse()
            .ok()
    }

    pub fn method(&self) -> &str {
        self.start_line.split(' ').next().unwrap_or_default()
    }

    /// Value of a `name: value` line in the body.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.body.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

fn protocol_error(what: impl std::fmt::Display) -> CastError {
    CastError::Backend {
        backend: "miracast".into(),
        message: format!("RTSP: {what}"),
    }
}

/// Takes one complete message off the front of `buf`, or `None` if more bytes are needed.
pub fn take_message(buf: &mut Vec<u8>) -> Result<Option<Message>> {
    // Tolerate stray line breaks between messages.
    let lead = buf
        .iter()
        .take_while(|b| matches!(b, b'\r' | b'\n'))
        .count();
    buf.drain(..lead);
    let Some(head_len) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > MAX_MESSAGE_BYTES {
            return Err(protocol_error("header too large"));
        }
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..head_len]).into_owned();
    let mut lines = head.split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut msg = Message {
        start_line,
        headers,
        body: String::new(),
    };
    let body_len = match msg.header("Content-Length") {
        Some(v) => v
            .parse::<usize>()
            .ok()
            .filter(|n| *n <= MAX_MESSAGE_BYTES)
            .ok_or_else(|| protocol_error("invalid Content-Length"))?,
        None => 0,
    };
    let total = head_len + 4 + body_len;
    if buf.len() < total {
        return Ok(None);
    }
    msg.body = String::from_utf8_lossy(&buf[head_len + 4..total]).into_owned();
    buf.drain(..total);
    Ok(Some(msg))
}

pub struct Channel {
    stream: TcpStream,
    buf: Vec<u8>,
    next_cseq: u32,
}

impl Channel {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            next_cseq: 1,
        }
    }

    /// Reads the next message. Cancel-safe: partial input stays buffered.
    pub async fn read(&mut self) -> Result<Message> {
        loop {
            if let Some(msg) = take_message(&mut self.buf)? {
                tracing::debug!(line = %msg.start_line, "RTSP received");
                return Ok(msg);
            }
            if self.stream.read_buf(&mut self.buf).await? == 0 {
                return Err(protocol_error("TV closed the connection"));
            }
        }
    }

    pub async fn request(
        &mut self,
        line: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<()> {
        let cseq = self.next_cseq;
        self.next_cseq += 1;
        self.write(&format!("{line} RTSP/1.0"), cseq, headers, body)
            .await
    }

    pub async fn reply_ok(&mut self, req: &Message, headers: &[(&str, &str)]) -> Result<()> {
        let cseq = req
            .header("CSeq")
            .and_then(|v| v.parse().ok())
            .unwrap_or_default();
        self.write("RTSP/1.0 200 OK", cseq, headers, "").await
    }

    /// Answers a `GET_PARAMETER` request with parameter values.
    pub async fn reply_ok_with_body(&mut self, req: &Message, body: &str) -> Result<()> {
        let cseq = req
            .header("CSeq")
            .and_then(|v| v.parse().ok())
            .unwrap_or_default();
        self.write("RTSP/1.0 200 OK", cseq, &[], body).await
    }

    async fn write(
        &mut self,
        start: &str,
        cseq: u32,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<()> {
        tracing::debug!(line = start, "RTSP sent");
        let mut out = format!("{start}\r\nCSeq: {cseq}\r\n");
        for (k, v) in headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            out.push_str(&format!(
                "Content-Type: text/parameters\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        out.push_str("\r\n");
        out.push_str(body);
        self.stream.write_all(out.as_bytes()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_fragmented_and_pipelined_messages() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: 21\r\n\r\nwfd_audio_codecs: X\r\nOPTIONS * RTSP/1.0\r\ncseq: 7\r\n\r\n";
        let mut buf = raw[..40].to_vec();
        assert_eq!(take_message(&mut buf).unwrap(), None);
        buf.extend_from_slice(&raw[40..]);

        let first = take_message(&mut buf).unwrap().unwrap();
        assert_eq!(first.status(), Some(200));
        assert_eq!(first.param("wfd_audio_codecs"), Some("X"));
        let second = take_message(&mut buf).unwrap().unwrap();
        assert_eq!((second.method(), second.status()), ("OPTIONS", None));
        assert_eq!(second.header("CSeq"), Some("7"));
        assert!(buf.is_empty());
    }

    proptest! {
        #[test]
        fn take_message_never_panics(mut raw in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = take_message(&mut raw);
        }
    }
}
