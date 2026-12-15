//! LSP client: JSON-RPC framing, request routing and capability handling.

use std::fmt;

/// Frames a JSON-RPC body with an LSP Content-Length header.
pub fn encode_message(body: &str) -> Vec<u8> {
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body).into_bytes()
}

/// Builds a JSON-RPC request body.
pub fn request(id: u64, method: &str, params: serde_json::Value) -> String {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        .to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    MissingContentLength,
    InvalidHeader,
    InvalidUtf8,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for FrameError {}

/// Decodes one framed message from the start of "buf".
///
/// Returns Ok(None) if more bytes are needed, or the body and the number of
/// bytes consumed.
pub fn decode_message(buf: &[u8]) -> Result<Option<(String, usize)>, FrameError> {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let header = std::str::from_utf8(&buf[..header_end]).map_err(|_| FrameError::InvalidHeader)?;
    let mut len = None;
    for line in header.split("\r\n") {
        let (k, v) = line.split_once(':').ok_or(FrameError::InvalidHeader)?;
        if k.eq_ignore_ascii_case("content-length") {
            len = Some(
                v.trim()
                    .parse::<usize>()
                    .map_err(|_| FrameError::InvalidHeader)?,
            );
        }
    }
    let len = len.ok_or(FrameError::MissingContentLength)?;
    let start = header_end + 4;
    // A length that overflows `usize` when added to `start` can never be
    // satisfied by a real buffer. Report it as malformed instead of letting
    // the end offset wrap back into bounds (found by the `lsp_decode`
    // fuzz target; see fuzz/corpus/lsp_decode/seed-004).
    let end = start.checked_add(len).ok_or(FrameError::InvalidHeader)?;
    if buf.len() < end {
        return Ok(None);
    }
    let body = String::from_utf8(buf[start..end].to_vec()).map_err(|_| FrameError::InvalidUtf8)?;
    Ok(Some((body, end)))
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
    fn huge_content_length_does_not_overflow() {
        // Regression test for the crash found by the `lsp_decode` fuzz
        // target (issue #31): a Content-Length of `usize::MAX` used to
        // overflow `start + len` and panic on untrusted server output.
        // The same input is kept as fuzz/corpus/lsp_decode/seed-004.
        let input = format!("Content-Length: {}\r\n\r\n{{}}", usize::MAX);
        assert_eq!(
            decode_message(input.as_bytes()),
            Err(FrameError::InvalidHeader)
        );

        // A large length that still fits after adding the header offset is
        // simply an incomplete frame, not an error.
        assert_eq!(
            decode_message(b"Content-Length: 1000000\r\n\r\n{}"),
            Ok(None)
        );
    }
}
