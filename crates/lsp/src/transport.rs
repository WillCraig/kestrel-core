//! LSP base-protocol framing over any async byte stream.
//!
//! Wire format (LSP specification, "Base Protocol"): each message is a
//! header terminated by `\r\n\r\n`, followed by a UTF-8 JSON body whose
//! length is given by a mandatory `Content-Length` header. Unknown headers
//! (e.g. `Content-Type`) are ignored.
//!
//! The decoder is hardened against hostile or broken servers: header and
//! body sizes are capped, duplicate `Content-Length` headers are rejected,
//! and all length arithmetic is checked, so arbitrary bytes can neither
//! allocate unboundedly nor overflow. Every failure is a [`FrameError`],
//! never a panic.

use std::collections::VecDeque;
use std::fmt;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum size of a frame header, including the `\r\n\r\n` terminator.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Maximum size of a frame body (one JSON message). 32 MiB comfortably
/// covers large `publishDiagnostics` / completion payloads while keeping
/// memory bounded on iPad.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Size of the scratch buffer used when reading from the stream.
const READ_CHUNK: usize = 8 * 1024;

/// Frames a JSON-RPC body with an LSP `Content-Length` header.
///
/// ```
/// use kestrel_lsp::encode_message;
/// assert_eq!(
///     encode_message("{}"),
///     b"Content-Length: 2\r\n\r\n{}".to_vec()
/// );
/// ```
pub fn encode_message(body: &str) -> Vec<u8> {
    encode_bytes(body.as_bytes())
}

/// Frames raw body bytes with an LSP `Content-Length` header.
pub fn encode_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + body.len());
    out.extend_from_slice(b"Content-Length: ");
    out.extend_from_slice(body.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body);
    out
}

/// Builds a JSON-RPC request body (kept for compatibility with the
/// original framing helpers; new code should prefer [`crate::LspClient`]).
pub fn request(id: u64, method: &str, params: Value) -> String {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        .to_string()
}

/// Why a frame could not be decoded.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The header contained no `Content-Length` field.
    MissingContentLength,
    /// The header was not well-formed (`Name: value` lines of UTF-8).
    InvalidHeader,
    /// The body was not valid UTF-8 (only reported by [`decode_message`];
    /// the streaming decoder works on bytes).
    InvalidUtf8,
    /// The header exceeded [`MAX_HEADER_BYTES`] without terminating.
    HeaderTooLarge,
    /// The declared body length exceeds [`MAX_BODY_BYTES`].
    BodyTooLarge(usize),
    /// `Content-Length` appeared more than once.
    DuplicateContentLength,
    /// `Content-Length` was not a non-negative decimal integer.
    InvalidContentLength,
    /// The stream ended in the middle of a frame.
    Truncated,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::MissingContentLength => write!(f, "missing Content-Length header"),
            FrameError::InvalidHeader => write!(f, "invalid frame header"),
            FrameError::InvalidUtf8 => write!(f, "frame body is not valid UTF-8"),
            FrameError::HeaderTooLarge => {
                write!(f, "frame header exceeds {MAX_HEADER_BYTES} bytes")
            }
            FrameError::BodyTooLarge(n) => {
                write!(f, "frame body of {n} bytes exceeds limit {MAX_BODY_BYTES}")
            }
            FrameError::DuplicateContentLength => write!(f, "duplicate Content-Length header"),
            FrameError::InvalidContentLength => write!(f, "invalid Content-Length value"),
            FrameError::Truncated => write!(f, "stream ended mid-frame"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Parses the header at the start of `buf`.
///
/// Returns `Ok(None)` when more bytes are needed, or the body length and
/// the total header length (including the `\r\n\r\n` terminator).
fn parse_header(buf: &[u8]) -> Result<Option<(usize, usize)>, FrameError> {
    let search_len = buf.len().min(MAX_HEADER_BYTES);
    let Some(header_end) = buf[..search_len].windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(FrameError::HeaderTooLarge);
        }
        return Ok(None);
    };
    let header = std::str::from_utf8(&buf[..header_end]).map_err(|_| FrameError::InvalidHeader)?;
    let mut len: Option<usize> = None;
    for line in header.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once(':').ok_or(FrameError::InvalidHeader)?;
        if k.trim().eq_ignore_ascii_case("content-length") {
            if len.is_some() {
                return Err(FrameError::DuplicateContentLength);
            }
            let parsed: usize = v
                .trim()
                .parse()
                .map_err(|_| FrameError::InvalidContentLength)?;
            if parsed > MAX_BODY_BYTES {
                return Err(FrameError::BodyTooLarge(parsed));
            }
            len = Some(parsed);
        }
    }
    let len = len.ok_or(FrameError::MissingContentLength)?;
    Ok(Some((len, header_end + 4)))
}

/// Decodes one framed message from the start of `buf`.
///
/// Returns `Ok(None)` if more bytes are needed, or the body and the number
/// of bytes consumed.
pub fn decode_message(buf: &[u8]) -> Result<Option<(String, usize)>, FrameError> {
    let Some((len, header_len)) = parse_header(buf)? else {
        return Ok(None);
    };
    let end = header_len
        .checked_add(len)
        .ok_or(FrameError::BodyTooLarge(len))?;
    if buf.len() < end {
        return Ok(None);
    }
    let body =
        String::from_utf8(buf[header_len..end].to_vec()).map_err(|_| FrameError::InvalidUtf8)?;
    Ok(Some((body, end)))
}

/// Streaming frame decoder: feed arbitrary chunks, get complete bodies out.
///
/// After an error the decoder should be discarded (the byte stream is
/// desynchronised); [`FrameDecoder::clear`] resets it for reuse in tests.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// Creates an empty decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of not-yet-consumed bytes held internally.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Whether no partial frame is buffered.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Discards all buffered bytes.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Feeds `chunk` and returns the bodies of all frames it completed.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((len, header_len)) = parse_header(&self.buf)? {
            let end = header_len
                .checked_add(len)
                .ok_or(FrameError::BodyTooLarge(len))?;
            if self.buf.len() < end {
                break;
            }
            out.push(self.buf[header_len..end].to_vec());
            self.buf.drain(..end);
        }
        Ok(out)
    }

    /// Fails with [`FrameError::Truncated`] if a partial frame remains.
    pub fn finish(&self) -> Result<(), FrameError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(FrameError::Truncated)
        }
    }
}

/// Transport-level failures while reading or writing framed messages.
#[derive(Debug)]
pub enum TransportError {
    /// Underlying stream I/O failed.
    Io(std::io::Error),
    /// Framing was invalid.
    Frame(FrameError),
    /// A complete frame was not valid JSON.
    Json(serde_json::Error),
    /// The stream ended in the middle of a frame.
    UnexpectedEof,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Io(e) => write!(f, "transport I/O error: {e}"),
            TransportError::Frame(e) => write!(f, "transport framing error: {e}"),
            TransportError::Json(e) => write!(f, "transport JSON error: {e}"),
            TransportError::UnexpectedEof => write!(f, "stream ended mid-frame"),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TransportError::Io(e) => Some(e),
            TransportError::Frame(e) => Some(e),
            TransportError::Json(e) => Some(e),
            TransportError::UnexpectedEof => None,
        }
    }
}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        TransportError::Io(e)
    }
}

impl From<FrameError> for TransportError {
    fn from(e: FrameError) -> Self {
        TransportError::Frame(e)
    }
}

impl From<serde_json::Error> for TransportError {
    fn from(e: serde_json::Error) -> Self {
        TransportError::Json(e)
    }
}

/// Writes one framed body to `w` and flushes.
pub async fn write_frame<W>(writer: &mut W, body: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(&encode_bytes(body)).await?;
    writer.flush().await
}

/// Reads framed JSON messages from an async byte stream.
#[derive(Debug)]
pub struct MessageReader<R> {
    inner: R,
    decoder: FrameDecoder,
    ready: VecDeque<Vec<u8>>,
    scratch: [u8; READ_CHUNK],
    eof: bool,
}

impl<R> MessageReader<R> {
    /// Wraps `inner`.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: FrameDecoder::new(),
            ready: VecDeque::new(),
            scratch: [0; READ_CHUNK],
            eof: false,
        }
    }

    /// The wrapped reader.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: AsyncRead + Unpin> MessageReader<R> {
    /// Reads the next complete message as JSON.
    ///
    /// Returns `Ok(None)` on a clean EOF exactly at a frame boundary.
    /// Messages that are not valid JSON are skipped (framing is still
    /// synchronised); framing and I/O errors are fatal.
    pub async fn recv(&mut self) -> Result<Option<Value>, TransportError> {
        loop {
            if let Some(body) = self.ready.pop_front() {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(v) => return Ok(Some(v)),
                    Err(_) => continue,
                }
            }
            if self.eof {
                if self.decoder.is_empty() {
                    return Ok(None);
                }
                return Err(TransportError::UnexpectedEof);
            }
            let n = self.inner.read(&mut self.scratch).await?;
            if n == 0 {
                self.eof = true;
                continue;
            }
            let frames = self.decoder.feed(&self.scratch[..n])?;
            self.ready.extend(frames);
        }
    }
}

/// Writes framed JSON messages to an async byte stream.
#[derive(Debug)]
pub struct MessageWriter<W> {
    inner: W,
}

impl<W> MessageWriter<W> {
    /// Wraps `inner`.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// The wrapped writer.
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: AsyncWrite + Unpin> MessageWriter<W> {
    /// Serializes and writes one message, flushing the stream.
    pub async fn send(&mut self, value: &Value) -> Result<(), TransportError> {
        let body = serde_json::to_vec(value)?;
        write_frame(&mut self.inner, &body).await?;
        Ok(())
    }
}

/// A bidirectional framed-JSON transport over one reader and one writer.
#[derive(Debug)]
pub struct LspTransport<R, W> {
    reader: MessageReader<R>,
    writer: MessageWriter<W>,
}

impl<R, W> LspTransport<R, W> {
    /// Wraps a reader/writer pair (e.g. the halves of a `tokio::io::duplex`).
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: MessageReader::new(reader),
            writer: MessageWriter::new(writer),
        }
    }

    /// Splits back into the underlying reader/writer halves.
    pub fn into_parts(self) -> (R, W) {
        (self.reader.into_inner(), self.writer.into_inner())
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> LspTransport<R, W> {
    /// Reads the next message, or `Ok(None)` on clean EOF at a boundary.
    pub async fn recv(&mut self) -> Result<Option<Value>, TransportError> {
        self.reader.recv().await
    }

    /// Writes one message and flushes.
    pub async fn send(&mut self, value: &Value) -> Result<(), TransportError> {
        self.writer.send(value).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_partial() {
        let body = request(1, "initialize", serde_json::json!({}));
        let framed = encode_message(&body);
        assert_eq!(decode_message(&framed[..framed.len() - 1]), Ok(None));
        let (decoded, used) = decode_message(&framed).unwrap().unwrap();
        assert_eq!(decoded, body);
        assert_eq!(used, framed.len());
        assert_eq!(
            decode_message(b"Foo: 1\r\n\r\n{}"),
            Err(FrameError::MissingContentLength)
        );
    }

    #[test]
    fn decoder_handles_split_and_coalesced_frames() {
        let mut framed = encode_message("{\"a\":1}");
        framed.extend_from_slice(&encode_message("{\"b\":2}"));
        let mut dec = FrameDecoder::new();
        let mut out = Vec::new();
        for chunk in framed.chunks(3) {
            out.extend(dec.feed(chunk).unwrap());
        }
        assert_eq!(out, [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        dec.finish().unwrap();
    }

    #[test]
    fn decoder_rejects_bad_headers() {
        let cases: &[(&[u8], FrameError)] = &[
            (
                b"Content-Length: x\r\n\r\n{}",
                FrameError::InvalidContentLength,
            ),
            (
                b"Content-Length: -1\r\n\r\n{}",
                FrameError::InvalidContentLength,
            ),
            (
                b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
                FrameError::DuplicateContentLength,
            ),
            (b"NoColonHere\r\n\r\n{}", FrameError::InvalidHeader),
        ];
        for (raw, want) in cases {
            let mut dec = FrameDecoder::new();
            assert_eq!(&dec.feed(raw).unwrap_err(), want, "input: {raw:?}");
        }
    }

    #[test]
    fn duplicate_content_length_is_rejected_whatever_the_values() {
        // Regression test for the framing-smuggling probe: with last-wins
        // semantics, `2` then `100` waits for bytes a sender meaning `2`
        // treats as the next message, and the reversed order consumes the
        // wrong slice. Any second Content-Length is ambiguous and must be
        // rejected, even when both values agree.
        let cases: &[&[u8]] = &[
            b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            b"Content-Length: 2\r\nContent-Length: 100\r\n\r\n{}",
            b"Content-Length: 100\r\nContent-Length: 2\r\n\r\n{}",
            b"content-length: 2\r\nContent-Length: 2\r\n\r\n{}",
            b"Content-Length: 2\r\nCONTENT-LENGTH: 3\r\n\r\n{}",
        ];
        for raw in cases {
            assert_eq!(
                decode_message(raw),
                Err(FrameError::DuplicateContentLength),
                "input: {raw:?}"
            );
            let mut dec = FrameDecoder::new();
            assert_eq!(
                dec.feed(raw).unwrap_err(),
                FrameError::DuplicateContentLength,
                "input: {raw:?}"
            );
        }
        // A single Content-Length header still frames exactly as before.
        let raw = b"Content-Length: 2\r\n\r\n{}";
        assert_eq!(decode_message(raw), Ok(Some(("{}".to_string(), raw.len()))));
    }

    #[test]
    fn decoder_rejects_oversized_and_overflowing_lengths() {
        let huge = format!("Content-Length: {}\r\n\r\n", usize::MAX);
        let mut dec = FrameDecoder::new();
        assert_eq!(
            dec.feed(huge.as_bytes()).unwrap_err(),
            FrameError::BodyTooLarge(usize::MAX)
        );
        let just_over = format!("Content-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);
        let mut dec = FrameDecoder::new();
        assert_eq!(
            dec.feed(just_over.as_bytes()).unwrap_err(),
            FrameError::BodyTooLarge(MAX_BODY_BYTES + 1)
        );
    }

    #[test]
    fn decoder_rejects_unterminated_huge_header() {
        let mut dec = FrameDecoder::new();
        let junk = vec![b'x'; MAX_HEADER_BYTES + 1];
        assert_eq!(dec.feed(&junk).unwrap_err(), FrameError::HeaderTooLarge);
    }

    #[test]
    fn decoder_accepts_case_whitespace_and_extra_headers() {
        let raw = b"content-type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length:   7  \r\n\r\n{\"a\":1}";
        let mut dec = FrameDecoder::new();
        assert_eq!(dec.feed(raw).unwrap(), [b"{\"a\":1}".to_vec()]);
    }

    #[test]
    fn finish_reports_truncation() {
        let mut dec = FrameDecoder::new();
        dec.feed(b"Content-Length: 5\r\n\r\nab").unwrap();
        assert_eq!(dec.finish(), Err(FrameError::Truncated));
    }

    #[tokio::test]
    async fn transport_roundtrip_and_clean_eof() {
        let (a, b) = tokio::io::duplex(1024);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let mut client = LspTransport::new(ar, aw);
        let mut server = LspTransport::new(br, bw);
        client
            .send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .await
            .unwrap();
        let got = server.recv().await.unwrap().unwrap();
        assert_eq!(got["method"], "ping");
        server
            .send(&serde_json::json!({"jsonrpc":"2.0","id":1,"result":null}))
            .await
            .unwrap();
        assert_eq!(
            client.recv().await.unwrap().unwrap()["result"],
            serde_json::Value::Null
        );
        drop(server);
        assert_eq!(client.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn transport_reports_mid_frame_eof() {
        let (a, mut b) = tokio::io::duplex(1024);
        let (ar, _aw) = tokio::io::split(a);
        use tokio::io::AsyncWriteExt as _;
        b.write_all(b"Content-Length: 10\r\n\r\nab").await.unwrap();
        drop(b);
        drop(_aw);
        let mut reader = MessageReader::new(ar);
        assert!(matches!(
            reader.recv().await,
            Err(TransportError::UnexpectedEof)
        ));
    }

    mod fuzz_checks {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn arbitrary_bytes_never_panic() {
            property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
                let _ = decode_message(&data);
                let mut dec = FrameDecoder::new();
                for chunk in data.chunks(7) {
                    match dec.feed(chunk) {
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let _ = dec.finish();
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn encoded_bodies_survive_arbitrary_chunking() {
            let body = gens::string_of(gens::char_range(' '..='~'), 0..=120);
            property(
                gens::tuple((
                    gens::vec(body, 0..6),
                    gens::vec(gens::usize_range(0..=63), 0..12),
                )),
                |_cx, (bodies, splits): (Vec<String>, Vec<usize>)| {
                    let mut framed = Vec::new();
                    for b in &bodies {
                        framed.extend_from_slice(&encode_message(b));
                    }
                    let mut dec = FrameDecoder::new();
                    let mut out = Vec::new();
                    let mut points: Vec<usize> =
                        splits.iter().map(|s| s % (framed.len() + 1)).collect();
                    points.sort_unstable();
                    let mut last = 0;
                    for p in points {
                        if p >= last {
                            match dec.feed(&framed[last..p]) {
                                Ok(frames) => out.extend(frames),
                                Err(e) => {
                                    prop_assert!(false, "decode failed: {e}");
                                }
                            }
                            last = p;
                        }
                    }
                    match dec.feed(&framed[last..]) {
                        Ok(frames) => out.extend(frames),
                        Err(e) => prop_assert!(false, "decode failed: {e}"),
                    }
                    prop_assert_eq!(
                        out,
                        bodies
                            .iter()
                            .map(|b| b.as_bytes().to_vec())
                            .collect::<Vec<_>>()
                    );
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
