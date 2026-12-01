//! LSP base-protocol framing: a header block (`Content-Length: N`, an
//! optional `Content-Type`, each line CRLF-terminated, then an empty line)
//! followed by exactly N bytes of UTF-8 JSON.
//!
//! [`FrameDecoder`] is sans-IO so partial and coalesced reads can be
//! tested byte by byte; [`FrameReader`] drives it from any `AsyncRead`.

use std::io;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Upper bound for one header block. Real headers are a few dozen bytes;
/// anything longer means the peer is writing non-protocol output (logs,
/// a banner) to stdout and the stream can't be trusted.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

const READ_CHUNK: usize = 16 * 1024;
const EXCERPT_BYTES: usize = 120;

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("message header has no Content-Length")]
    MissingContentLength,
    #[error("invalid Content-Length: {0:?}")]
    InvalidContentLength(String),
    #[error("malformed header line: {0:?}")]
    MalformedHeader(String),
    #[error("message header exceeds {MAX_HEADER_BYTES} bytes")]
    HeaderTooLarge,
    #[error("stream ended in the middle of a message")]
    UnexpectedEof,
    #[error("read failed: {0}")]
    Io(#[from] io::Error),
}

/// Wrap a message body in its `Content-Length` header. The length counts
/// bytes, not characters.
pub fn encode(body: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

/// [`encode`] for a JSON value, serialized compactly.
pub fn encode_value(message: &Value) -> Vec<u8> {
    encode(message.to_string().as_bytes())
}

/// Incremental decoder: feed raw bytes with [`push`](Self::push), take
/// complete bodies with [`next_frame`](Self::next_frame). After an error
/// the stream is out of sync and the decoder must be discarded.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    // Set once a header has been consumed and its body is still arriving.
    body_len: Option<usize>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// No buffered bytes and no message in progress — EOF here is clean.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.body_len.is_none()
    }

    /// The next complete body, `Ok(None)` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FramingError> {
        let len = match self.body_len {
            Some(len) => len,
            None => match parse_header(&self.buf)? {
                Some((header_len, len)) => {
                    self.buf.drain(..header_len);
                    self.body_len = Some(len);
                    len
                }
                None => return Ok(None),
            },
        };
        if self.buf.len() < len {
            return Ok(None);
        }
        let rest = self.buf.split_off(len);
        let body = std::mem::replace(&mut self.buf, rest);
        self.body_len = None;
        Ok(Some(body))
    }
}

/// `(header_len, content_length)` once the blank line ending the header
/// block has arrived. Lines may end in `\n` alone; unknown headers are
/// skipped; the last `Content-Length` wins.
fn parse_header(buf: &[u8]) -> Result<Option<(usize, usize)>, FramingError> {
    let window = &buf[..buf.len().min(MAX_HEADER_BYTES)];
    let mut pos = 0;
    let mut content_length = None;
    while let Some(nl) = window[pos..].iter().position(|&b| b == b'\n') {
        let raw = &window[pos..pos + nl];
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        pos += nl + 1;
        if line.is_empty() {
            return match content_length {
                Some(len) => Ok(Some((pos, len))),
                None => Err(FramingError::MissingContentLength),
            };
        }
        let text = std::str::from_utf8(line).map_err(|_| malformed(line))?;
        let (name, value) = text.split_once(':').ok_or_else(|| malformed(line))?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            let value = value.trim();
            let len = value
                .parse::<usize>()
                .map_err(|_| FramingError::InvalidContentLength(value.to_string()))?;
            content_length = Some(len);
        }
    }
    if buf.len() >= MAX_HEADER_BYTES {
        return Err(FramingError::HeaderTooLarge);
    }
    Ok(None)
}

fn malformed(line: &[u8]) -> FramingError {
    let end = line.len().min(EXCERPT_BYTES);
    FramingError::MalformedHeader(String::from_utf8_lossy(&line[..end]).into_owned())
}

/// Reads framed messages from an async byte stream.
pub struct FrameReader<R> {
    inner: R,
    decoder: FrameDecoder,
    chunk: Box<[u8]>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: FrameDecoder::new(),
            chunk: vec![0; READ_CHUNK].into_boxed_slice(),
        }
    }

    /// The next complete message body; `Ok(None)` on EOF between messages,
    /// [`FramingError::UnexpectedEof`] on EOF inside one.
    ///
    /// Cancel-safe: the only await point is a single `read`, and partial
    /// data lives in the decoder, so dropping this future (e.g. losing a
    /// `select!`) loses nothing.
    pub async fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FramingError> {
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                return Ok(Some(frame));
            }
            let n = self.inner.read(&mut self.chunk).await?;
            if n == 0 {
                return if self.decoder.is_empty() {
                    Ok(None)
                } else {
                    Err(FramingError::UnexpectedEof)
                };
            }
            self.decoder.push(&self.chunk[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn decode_all(input: &[u8]) -> Result<Vec<Vec<u8>>, FramingError> {
        let mut decoder = FrameDecoder::new();
        decoder.push(input);
        let mut out = Vec::new();
        while let Some(frame) = decoder.next_frame()? {
            out.push(frame);
        }
        Ok(out)
    }

    #[test]
    fn encode_wraps_body_with_content_length() {
        assert_eq!(encode(b"{}"), b"Content-Length: 2\r\n\r\n{}");
    }

    #[test]
    fn encode_counts_bytes_not_chars() {
        let framed = encode_value(&serde_json::json!("é"));
        assert!(framed.starts_with(b"Content-Length: 4\r\n\r\n"));
    }

    #[test]
    fn decodes_one_message() {
        assert_eq!(
            decode_all(b"Content-Length: 4\r\n\r\nabcd").unwrap(),
            vec![b"abcd".to_vec()]
        );
    }

    #[test]
    fn decodes_several_messages_from_one_read() {
        let mut input = encode(b"{\"a\":1}");
        input.extend(encode(b"{\"b\":2}"));
        input.extend(encode(b"[]"));
        let frames = decode_all(&input).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1], b"{\"b\":2}");
    }

    #[test]
    fn decodes_byte_by_byte() {
        let mut input = encode(b"{\"jsonrpc\":\"2.0\"}");
        input.extend(encode(b"null"));
        let mut decoder = FrameDecoder::new();
        let mut frames = Vec::new();
        for byte in input {
            decoder.push(&[byte]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                frames.push(frame);
            }
        }
        assert_eq!(
            frames,
            vec![b"{\"jsonrpc\":\"2.0\"}".to_vec(), b"null".to_vec()]
        );
        assert!(decoder.is_empty());
    }

    #[test]
    fn waits_for_the_rest_of_a_split_body() {
        let mut decoder = FrameDecoder::new();
        decoder.push(b"Content-Length: 6\r\n\r\nabc");
        assert!(decoder.next_frame().unwrap().is_none());
        assert!(!decoder.is_empty());
        decoder.push(b"def");
        assert_eq!(decoder.next_frame().unwrap().unwrap(), b"abcdef");
    }

    #[test]
    fn headers_are_case_insensitive_and_extra_ones_ignored() {
        let input = b"content-length: 2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}";
        assert_eq!(decode_all(input).unwrap(), vec![b"{}".to_vec()]);
    }

    #[test]
    fn tolerates_bare_newline_line_endings() {
        assert_eq!(
            decode_all(b"Content-Length: 2\n\n{}").unwrap(),
            vec![b"{}".to_vec()]
        );
    }

    #[test]
    fn zero_length_body_is_a_frame() {
        assert_eq!(
            decode_all(b"Content-Length: 0\r\n\r\n").unwrap(),
            vec![Vec::<u8>::new()]
        );
    }

    #[test]
    fn rejects_missing_content_length() {
        let err = decode_all(b"X-Other: 1\r\n\r\nabcd").unwrap_err();
        assert!(matches!(err, FramingError::MissingContentLength), "{err}");
    }

    #[test]
    fn rejects_invalid_content_length() {
        let err = decode_all(b"Content-Length: -3\r\n\r\n").unwrap_err();
        assert!(matches!(err, FramingError::InvalidContentLength(ref v) if v == "-3"));
    }

    #[test]
    fn rejects_a_log_line_on_stdout() {
        let err = decode_all(b"server starting on stdio\r\n").unwrap_err();
        assert!(
            matches!(err, FramingError::MalformedHeader(ref l) if l == "server starting on stdio")
        );
    }

    #[test]
    fn rejects_unbounded_header_garbage() {
        let err = decode_all(&vec![b'x'; MAX_HEADER_BYTES]).unwrap_err();
        assert!(matches!(err, FramingError::HeaderTooLarge));
        let mut decoder = FrameDecoder::new();
        decoder.push(&vec![b'x'; MAX_HEADER_BYTES - 1]);
        assert!(
            decoder.next_frame().unwrap().is_none(),
            "still under the cap"
        );
    }

    #[tokio::test]
    async fn reader_reports_clean_eof_between_messages() {
        let input = encode(b"abcd");
        let mut reader = FrameReader::new(input.as_slice());
        assert_eq!(reader.next_frame().await.unwrap().unwrap(), b"abcd");
        assert!(reader.next_frame().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn reader_reports_eof_mid_body() {
        let mut reader = FrameReader::new(&b"Content-Length: 10\r\n\r\nab"[..]);
        let err = reader.next_frame().await.unwrap_err();
        assert!(matches!(err, FramingError::UnexpectedEof));
    }

    #[tokio::test]
    async fn reader_reports_eof_mid_header() {
        let mut reader = FrameReader::new(&b"Content-Len"[..]);
        let err = reader.next_frame().await.unwrap_err();
        assert!(matches!(err, FramingError::UnexpectedEof));
    }

    #[tokio::test]
    async fn reader_reassembles_messages_from_small_writes() {
        let (mut tx, rx) = tokio::io::duplex(8);
        let mut input = encode(b"{\"id\":1}");
        input.extend(encode(b"{\"id\":2}"));
        let writer = tokio::spawn(async move {
            for piece in input.chunks(3) {
                tx.write_all(piece).await.unwrap();
            }
        });
        let mut reader = FrameReader::new(rx);
        assert_eq!(reader.next_frame().await.unwrap().unwrap(), b"{\"id\":1}");
        assert_eq!(reader.next_frame().await.unwrap().unwrap(), b"{\"id\":2}");
        writer.await.unwrap();
        assert!(reader.next_frame().await.unwrap().is_none());
    }
}
