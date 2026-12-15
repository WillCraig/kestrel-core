//! Wire protocol between the Kestrel client and the `kestrel-remote` daemon.
//!
//! # Framing
//!
//! One frame is a 4-byte big-endian length followed by that many bytes of
//! UTF-8 JSON: `u32 BE len || JSON`. Frames larger than [`MAX_FRAME`] are
//! rejected. [`decode`] consumes one frame from the front of a buffer and
//! returns `Ok(None)` when more bytes are needed, so a streaming reader can
//! feed it arbitrary chunk boundaries.
//!
//! # Version negotiation
//!
//! A session opens with [`Request::Hello`] carrying the client's protocol
//! major ([`PROTOCOL_VERSION`]) and a [`Capabilities`] set. The daemon
//! replies exactly one of:
//!
//! - [`Response::Pong`] with the negotiated major and the intersection of
//!   both capability sets — the session proceeds, and only negotiated
//!   capabilities may be used. Sending a request whose
//!   [`Request::required_capability`] is not negotiated is answered with a
//!   terminal [`Response::Error`] ([`ErrorCode::Forbidden`]).
//! - a terminal [`Response::Error`] with [`ErrorCode::UnsupportedProtocol`]
//!   when [`negotiate_protocol`] rejects the client's major; the daemon then
//!   closes the session.
//!
//! The rules within a protocol major are:
//!
//! 1. **Major-only negotiation.** Both sides exchange whole majors. This
//!    implementation speaks major 2 by default and accepts majors 1 and 2
//!    ([`MIN_SUPPORTED_PROTOCOL`]..=[`MAX_SUPPORTED_PROTOCOL`]), so a
//!    protocol-v1 client keeps working against a protocol-v2 daemon: the
//!    handshake negotiates its major (1) and the session carries only
//!    protocol-v1 messages.
//! 2. **No silent downgrade or upgrade.** A client major inside the daemon's
//!    range is used as-is; outside it, the handshake fails loudly.
//! 3. **Additive evolution.** New fields are optional on decode
//!    (`#[serde(default)]`), unknown fields are ignored, and a missing
//!    additive field reads as its default — so a minor revision within a
//!    major never breaks a peer that predates it.
//! 4. **Closed variant sets.** New message/event variants are *not* additive
//!    (an older peer cannot decode them), so they arrive only gated behind a
//!    capability the older peer never advertises, or with the next major.
//! 5. **Capabilities gate features.** New operations ship as new
//!    capabilities, negotiated in the handshake before first use.
//!
//! # Protocol v2 (issue #515)
//!
//! Protocol v2 adds the remote filesystem mutation operations that v1
//! could not express within its closed variant set: server-side `FsCopy`
//! (duplicate a file on the host without shipping its bytes to the
//! client and back), `FsRename`, `FsCreateDir` and `FsRemove`. They are
//! gated twice over: the negotiated major must be at least 2
//! ([`Request::minimum_protocol`]) *and* the [`Capability::FsMutate`]
//! capability must be in the negotiated set. A v1-negotiated session
//! therefore never carries one of these frames, and a v1-only peer never
//! has to decode them (nor the v2-only [`ErrorCode::AlreadyExists`] /
//! [`ErrorCode::PermissionDenied`] codes the new operations report),
//! while v2 peers negotiate the capability in `Hello`/`Pong` exactly
//! like every other feature. `PROTOCOL_VERSION` is the major this build
//! asks for; the daemon accepts any major in the supported range.
//!
//! # Ids, streaming and cancellation
//!
//! Every message carries a request `id`; see the [`v1`] module docs for the
//! correlation rules. In short: streamed responses repeat the opening
//! request's id and end with exactly one terminal [`Response::Exit`] or
//! [`Response::Error`] for that id ([`Response::is_terminal`]), and
//! [`Request::Cancel`] aborts an in-flight id. Ids must not repeat while in
//! flight; after a terminal message the id may be reused.
//!
//! # Example
//!
//! ```
//! use kestrel_remote_proto::{decode, encode, Request};
//! let req = Request::Hello {
//!     id: 1,
//!     protocol: kestrel_remote_proto::PROTOCOL_VERSION,
//!     version: "0.1.0".into(),
//!     capabilities: Default::default(),
//!     auth_token: None,
//! };
//! let frame = encode(&req);
//! let (back, used): (Request, usize) = decode(&frame).unwrap().unwrap();
//! assert_eq!(back, req);
//! assert_eq!(used, frame.len());
//! assert!(decode::<Request>(&frame[..2]).unwrap().is_none());
//! ```

pub mod v1;

pub use v1::{
    negotiate_capabilities, negotiate_protocol, Capabilities, Capability, EnvEntry, ErrorCode,
    FsEntry, FsKind, FsStat, NegotiationError, Request, Response, SearchHit, Stream, WatchEvent,
};

use serde::{de::DeserializeOwned, Serialize};

/// Current wire protocol major spoken by this build: the major its
/// `Hello` asks for, and the highest major it accepts.
pub const PROTOCOL_VERSION: u32 = 2;
/// Lowest protocol major this build accepts in the handshake. Major 1
/// stays accepted so protocol-v1 clients keep working against a v2
/// daemon (negotiated major 1 = v1 message set only; see the crate
/// docs).
pub const MIN_SUPPORTED_PROTOCOL: u32 = 1;
/// Highest protocol major this build accepts in the handshake.
pub const MAX_SUPPORTED_PROTOCOL: u32 = 2;
/// Frames larger than this are rejected.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Why decoding one frame failed.
///
/// Decoding never allocates unboundedly from the length prefix: an over-long
/// declared length is rejected before the payload is touched, and an
/// incomplete payload yields `Ok(None)`, not an error.
#[derive(Debug)]
pub enum DecodeError {
    /// Declared frame length exceeds [`MAX_FRAME`].
    TooLarge(usize),
    /// Payload bytes are not valid JSON for the target type.
    Json(serde_json::Error),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds limit"),
            DecodeError::Json(e) => write!(f, "invalid frame json: {e}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Why encoding one frame failed.
///
/// Encoding enforces the same [`MAX_FRAME`] bound as [`decode`], so every
/// frame this crate emits is a frame its own decoder accepts: an oversized
/// payload fails deterministically here, at the sender, instead of
/// surfacing later as an undecodable frame at the receiver.
#[derive(Debug)]
pub enum EncodeError {
    /// Serialized message exceeds [`MAX_FRAME`] bytes.
    TooLarge(usize),
    /// Payload could not be serialized to JSON.
    Json(serde_json::Error),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncodeError::TooLarge(n) => {
                write!(f, "encoded message of {n} bytes exceeds limit {MAX_FRAME}")
            }
            EncodeError::Json(e) => write!(f, "invalid message json: {e}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Encodes a message as one frame (4-byte BE length + JSON), failing with
/// [`EncodeError::TooLarge`] when the serialized message exceeds
/// [`MAX_FRAME`] instead of truncating the length prefix or emitting a
/// frame [`decode`] would reject. Senders that deal in unbounded payloads
/// (file contents, streamed output) should use this and surface the error
/// (e.g. as a terminal [`Response::Error`]) rather than panicking.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{try_encode, Response};
/// let frame = try_encode(&Response::Exit { id: 3, code: 0 }).unwrap();
/// assert_eq!(u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize, frame.len() - 4);
/// ```
pub fn try_encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, EncodeError> {
    let json = serde_json::to_vec(msg).map_err(EncodeError::Json)?;
    if json.len() > MAX_FRAME {
        return Err(EncodeError::TooLarge(json.len()));
    }
    let len = u32::try_from(json.len()).map_err(|_| EncodeError::TooLarge(json.len()))?;
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

/// Encodes a message as one frame (4-byte BE length + JSON).
///
/// # Panics
///
/// Panics if the serialized message exceeds [`MAX_FRAME`] — such a frame
/// could never be decoded, so producing one silently (or truncating its
/// length prefix) is worse than failing loudly at the sender. Use
/// [`try_encode`] where oversize is a realistic outcome.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{encode, Response};
/// let frame = encode(&Response::Exit { id: 3, code: 0 });
/// assert_eq!(u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize, frame.len() - 4);
/// ```
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    try_encode(msg).expect("protocol message exceeds MAX_FRAME and cannot be framed")
}

/// Decodes one frame from the start of `buf`.
///
/// `Ok(None)` means more bytes are needed (either the length prefix or the
/// payload is incomplete); `Ok(Some((msg, used)))` consumes `used` bytes;
/// `Err` means the length prefix exceeds [`MAX_FRAME`] or the payload is
/// not valid JSON for `T`. Never panics on arbitrary input — this is the
/// crate's untrusted-input boundary and carries a cargo-fuzz target.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{decode, encode, Response};
/// let frame = encode(&Response::Ack { id: 9 });
/// assert_eq!(decode::<Response>(&frame).unwrap().unwrap().0, Response::Ack { id: 9 });
/// assert!(decode::<Response>(&frame[..frame.len() - 1]).unwrap().is_none());
/// ```
pub fn decode<T: DeserializeOwned>(buf: &[u8]) -> Result<Option<(T, usize)>, DecodeError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME {
        return Err(DecodeError::TooLarge(len));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let msg = serde_json::from_slice(&buf[4..4 + len]).map_err(DecodeError::Json)?;
    Ok(Some((msg, 4 + len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let req = Request::Exec {
            id: 7,
            program: "cargo".into(),
            args: vec!["build".into()],
            cwd: None,
            env: vec![],
            stdin: None,
            timeout_ms: None,
        };
        let bytes = encode(&req);
        assert!(decode::<Request>(&bytes[..3]).unwrap().is_none());
        let (back, used): (Request, usize) = decode(&bytes).unwrap().unwrap();
        assert_eq!(back, req);
        assert_eq!(used, bytes.len());
    }

    #[test]
    fn concatenated_frames_decode_sequentially() {
        let a = encode(&Response::Ack { id: 1 });
        let b = encode(&Response::Exit { id: 2, code: 3 });
        let a_len = a.len();
        let mut buf = a;
        buf.extend_from_slice(&b);
        let (first, used) = decode::<Response>(&buf).unwrap().unwrap();
        assert_eq!(first, Response::Ack { id: 1 });
        assert_eq!(used, a_len);
        let (second, used2) = decode::<Response>(&buf[used..]).unwrap().unwrap();
        assert_eq!(second, Response::Exit { id: 2, code: 3 });
        assert_eq!(used + used2, buf.len());
    }

    #[test]
    fn oversized_and_garbage_frames_error() {
        let huge = (MAX_FRAME as u32 + 1).to_be_bytes();
        assert!(matches!(
            decode::<Request>(&huge),
            Err(DecodeError::TooLarge(_))
        ));
        let garbage: &[u8] = b"\x00\x00\x00\x05hello";
        assert!(matches!(
            decode::<Request>(garbage),
            Err(DecodeError::Json(_))
        ));
    }

    #[test]
    fn hello_auth_token_is_additive() {
        // Absent on the wire (a pre-token peer): decodes as None, and
        // a None token encodes without the field at all, so the
        // byte shape of a tokenless Hello is unchanged.
        let legacy: &[u8] = br#"{"type":"hello","id":1,"protocol":1,"version":"0.1.0","capabilities":{"exec":true,"pty":false,"lsp":false,"fs_read":false,"fs_write":false,"fs_watch":false,"search":false,"fs_mutate":false}}"#;
        let req: Request = serde_json::from_slice(legacy).unwrap();
        match &req {
            Request::Hello { auth_token, .. } => assert_eq!(*auth_token, None),
            other => panic!("expected Hello, got {other:?}"),
        }
        let frame = encode(&req);
        let json = String::from_utf8_lossy(&frame[4..]).into_owned();
        assert!(
            !json.contains("auth_token"),
            "tokenless hello grew a field: {json}"
        );

        // Present: round-trips, and only the token field differs.
        let with_token = Request::Hello {
            id: 1,
            protocol: 1,
            version: "0.1.0".into(),
            capabilities: Capabilities {
                exec: true,
                ..Default::default()
            },
            auth_token: Some("test-token-0123456789".into()),
        };
        let frame = encode(&with_token);
        let json = String::from_utf8_lossy(&frame[4..]).into_owned();
        assert!(
            json.contains(r#""auth_token":"test-token-0123456789""#),
            "{json}"
        );
        let (back, _): (Request, usize) = decode(&frame).unwrap().unwrap();
        assert_eq!(back, with_token);
    }

    #[test]
    fn missing_optional_fields_decode_with_defaults() {
        // A pre-v1 Exec (no `env`) and pre-code Error still decode.
        let exec: &[u8] = br#"{"type":"exec","id":1,"program":"ls","args":[],"cwd":null}"#;
        let req: Request = serde_json::from_slice(exec).unwrap();
        assert_eq!(req.id(), 1);
        // Exec without the AoC stdin/timeout fields (a pre-#100 peer)
        // decodes as EOF stdin with no deadline.
        match &req {
            Request::Exec {
                stdin, timeout_ms, ..
            } => {
                assert_eq!(*stdin, None);
                assert_eq!(*timeout_ms, None);
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        let err: &[u8] = br#"{"type":"error","id":2,"message":"boom"}"#;
        let resp: Response = serde_json::from_slice(err).unwrap();
        assert_eq!(
            resp,
            Response::Error {
                id: 2,
                code: ErrorCode::Internal,
                message: "boom".into()
            }
        );
    }

    fn output(data: String) -> Response {
        Response::Output {
            id: 1,
            stream: Stream::Stdout,
            data,
        }
    }

    #[test]
    fn oversized_payload_fails_at_the_sender_not_the_receiver() {
        // 17 MiB of output: previously encode() emitted a frame that
        // decode() immediately rejected, discovered only at the receiver.
        let msg = output("a".repeat(MAX_FRAME + 1024 * 1024));
        match try_encode(&msg) {
            Err(EncodeError::TooLarge(n)) => assert!(n > MAX_FRAME, "reported {n} bytes"),
            other => panic!("expected TooLarge, got {}", other.is_ok()),
        }
        // The infallible wrapper fails loudly instead of truncating the
        // length prefix or emitting an undecodable frame.
        let result = std::panic::catch_unwind(|| encode(&output("a".repeat(MAX_FRAME))));
        assert!(result.is_err(), "encode() must refuse oversized frames");
    }

    #[test]
    fn exactly_max_frame_encodes_and_roundtrips() {
        // JSON overhead of an empty Output frame, so the payload below
        // lands exactly on the MAX_FRAME boundary ('a' needs no escapes).
        let empty = encode(&output(String::new()));
        let overhead = empty.len() - 4;
        let at_limit = output("a".repeat(MAX_FRAME - overhead));
        let frame = try_encode(&at_limit).unwrap();
        assert_eq!(frame.len() - 4, MAX_FRAME);
        let (back, used): (Response, usize) = decode(&frame).unwrap().unwrap();
        assert_eq!(back, at_limit);
        assert_eq!(used, frame.len());

        // One byte past the limit fails deterministically at the sender.
        let over = output("a".repeat(MAX_FRAME - overhead + 1));
        assert!(matches!(
            try_encode(&over),
            Err(EncodeError::TooLarge(n)) if n == MAX_FRAME + 1
        ));
    }
}
