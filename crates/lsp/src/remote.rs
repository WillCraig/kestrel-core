//! Remote LSP transport: an [`LspClient`](crate::LspClient)-compatible
//! `AsyncRead` + `AsyncWrite` byte pipe whose bytes travel inside
//! protocol v1 `LspSpawn`/`LspData` frames to a language server running
//! on the remote host (daemon side: `kestrel-remote`'s `lsp` module).
//!
//! ```
//! use kestrel_lsp::remote::{RemoteLspOptions, RemoteLspTransport, UriMapping};
//! use std::sync::Arc;
//!
//! // The shape of the connection (a channel adapter supplies the
//! // concrete transport; see `RemoteLspChannel`):
//! //   let transport = RemoteLspTransport::connect(channel, 7, options).await?;
//! //   let (reader, writer) = tokio::io::split(transport);
//! //   let client = LspClient::new(reader, writer, handler);
//! let _ = UriMapping::new("file:///client/ws", "/remote/ws");
//! let _options = RemoteLspOptions::new("rust-analyzer");
//! let _ = Arc::new(());
//! ```
//!
//! # Pieces
//!
//! * [`RemoteLspChannel`] — the small seam between this transport and
//!   whatever carries protocol frames (an SSH `DaemonChannel` demux in
//!   production, an in-memory channel in tests). Implementations deliver
//!   this session's responses; the transport also filters by session id
//!   defensively.
//! * [`RemoteLspTransport`] — implements `AsyncRead`/`AsyncWrite` over a
//!   channel: [`RemoteLspTransport::connect`] sends `LspSpawn` and waits
//!   for `LspSpawned`, a pump task then moves bytes both ways
//!   (`LspData` frames out, `LspData` frames in) until the daemon ends
//!   the stream (`Exit`/`Error`) or the transport is dropped (which
//!   sends `LspClose` after already-queued data).
//! * [`UriMapping`] — optional client-view ↔ remote-host URI translation
//!   applied *inside* the transport: outbound LSP frames are parsed,
//!   URIs under the client root are rewritten to the remote root
//!   (including `rootUri`, workspace folders, `textDocument.uri`, …),
//!   and inbound frames are rewritten back (diagnostics, locations,
//!   hover results). Malformed frames pass through untouched, so an
//!   opaque or buggy peer still works — mapping is an enhancement, never
//!   a corruption source. With no mapping configured the pipe is
//!   byte-transparent and callers use remote URIs throughout.
//!
//! # UTF-8 chunking
//!
//! Protocol v1 `LspData.data` is a JSON string, so the byte stream must
//! be chopped only at UTF-8 character boundaries. The writer runs every
//! outbound chunk through a [`Utf8ChunkEncoder`] that holds an
//! incomplete trailing character for the next chunk (lossy only for
//! genuinely invalid sequences, matching `String::from_utf8_lossy` over
//! the whole stream). [`AsyncWrite::poll_flush`] emits a held partial
//! character lossily, so flush at character boundaries — well-formed
//! LSP framing always does (every frame ends with `}`).
//!
//! # Backpressure
//!
//! `poll_write` queues into the pump without bound, mirroring a buffered
//! writer, but `poll_flush` only completes once the pump has actually
//! handed every queued chunk to the channel. Since [`crate::LspClient`]'s
//! writer flushes after each message and its outbound channel is
//! bounded, the end-to-end chain stays bounded in practice; the mapping
//! path additionally refuses to buffer more than a fixed cap of
//! un-framed bytes.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use kestrel_remote_proto::{EnvEntry, ErrorCode, Request, Response};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, Notify};

use crate::transport::{decode_message, encode_bytes};

/// Cap (bytes) on outbound bytes buffered by the translating writer
/// while waiting for complete frames / pump drain.
const MAX_BUFFERED_OUT_BYTES: usize = 4 * 1024 * 1024;

/// Why a remote LSP session could not be established or operated.
#[derive(Debug)]
pub enum RemoteTransportError {
    /// The channel closed before the session was established, or while
    /// operating.
    Closed(String),
    /// Sending a protocol frame over the channel failed.
    Channel(String),
    /// The daemon answered the spawn with a terminal `Error`.
    Remote {
        /// Machine-readable daemon error code.
        code: ErrorCode,
        /// Human-readable daemon message.
        message: String,
    },
    /// The daemon ended the stream with `Exit` before the server
    /// finished spawning (carries the exit code).
    Exited(i32),
}

impl fmt::Display for RemoteTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemoteTransportError::Closed(msg) => write!(f, "remote channel closed: {msg}"),
            RemoteTransportError::Channel(msg) => {
                write!(f, "remote channel send failed: {msg}")
            }
            RemoteTransportError::Remote { code, message } => {
                write!(f, "daemon rejected lsp session ({code}): {message}")
            }
            RemoteTransportError::Exited(code) => {
                write!(
                    f,
                    "daemon ended lsp session during spawn with exit code {code}"
                )
            }
        }
    }
}

impl std::error::Error for RemoteTransportError {}

impl From<RemoteTransportError> for io::Error {
    fn from(e: RemoteTransportError) -> Self {
        match e {
            RemoteTransportError::Closed(msg) => io::Error::new(io::ErrorKind::BrokenPipe, msg),
            other => io::Error::other(other),
        }
    }
}

/// The framed channel one remote LSP session runs over: how the
/// transport sends [`Request`]s and receives [`Response`]s.
///
/// This is the seam production wiring adapts to the SSH
/// `DaemonChannel` (which multiplexes every feature over one stream, so
/// an adapter demultiplexes responses by request id into a per-session
/// channel like this one) and tests adapt to an in-memory pipe.
///
/// `next_response` must be cancel-safe: dropping the returned future
/// without awaiting it to completion must not lose a response (the
/// transport polls it inside a `select!` via a pinned future that is
/// only recreated after a response arrives). `tokio::sync::mpsc`
/// receivers satisfy this; russh channel waits behind a demux forwarder
/// task satisfy it by buffering. Sending and receiving must also be
/// safe to drive concurrently (both take `&self`): a demux adapter
/// satisfies this by owning the shared stream in its forwarder task and
/// exposing per-session pipes, a test channel by interior mutexes.
pub trait RemoteLspChannel: Send + 'static {
    /// Sends one framed request to the daemon.
    fn send_request(
        &self,
        req: Request,
    ) -> impl std::future::Future<Output = Result<(), RemoteTransportError>> + Send;
    /// Awaits the next response for this session, or `Ok(None)` when the
    /// channel itself has closed.
    fn next_response(
        &self,
    ) -> impl std::future::Future<Output = Result<Option<Response>, RemoteTransportError>> + Send;
}

/// How to spawn the language server on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteLspOptions {
    /// Server program (name or path), resolved by the daemon host.
    pub program: String,
    /// Arguments, excluding the program name.
    pub args: Vec<String>,
    /// Working directory on the host; `None` is the daemon's root.
    pub cwd: Option<String>,
    /// Extra environment assignments layered on the daemon's.
    pub env: Vec<EnvEntry>,
    /// Client-view ↔ remote-host URI translation, when the client
    /// keeps its own root view (see [`UriMapping`]). `None` makes the
    /// pipe byte-transparent.
    pub uri_mapping: Option<UriMapping>,
}

impl RemoteLspOptions {
    /// Options for `program` with defaults (no args, daemon cwd/env, no
    /// URI mapping).
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            ..Default::default()
        }
    }

    /// Sets the server's arguments.
    pub fn args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    /// Sets the server's working directory on the host.
    pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Layers environment assignments over the daemon's environment.
    pub fn env(mut self, env: Vec<EnvEntry>) -> Self {
        self.env = env;
        self
    }

    /// Enables client-view ↔ remote-host URI translation.
    pub fn uri_mapping(mut self, mapping: UriMapping) -> Self {
        self.uri_mapping = Some(mapping);
        self
    }

    /// Builds options from a registry [`LaunchPlan`](crate::registry::LaunchPlan):
    /// the plan's command and arguments become the spawn request, and
    /// its detected root (when any) becomes the working directory.
    /// Environment comes from the caller via [`env`](RemoteLspOptions::env)
    /// when needed — launch plans carry no environment of their own.
    pub fn from_launch_plan(
        plan: &crate::registry::LaunchPlan,
        uri_mapping: Option<UriMapping>,
    ) -> Self {
        Self {
            program: plan.command.clone(),
            args: plan.args.clone(),
            cwd: plan
                .root_path
                .as_ref()
                .map(|root| root.to_string_lossy().into_owned()),
            env: Vec::new(),
            uri_mapping,
        }
    }
}

/// Rewrites URIs (and `rootPath` paths) between the client's view of a
/// workspace and the remote host's filesystem view.
///
/// Both roots are normalized at construction: a root given as a plain
/// absolute path (`/remote/ws`) is treated as its `file://` URI, and
/// trailing slashes are trimmed. A URI value is rewritten only when it
/// equals its side's root or sits under it at a `/` boundary — so
/// `file:///client/ws2/x` is *not* under root `file:///client/ws`, and
/// non-file schemes (`untitled:`, `https:`) and out-of-root paths pass
/// through unchanged.
///
/// ```
/// use kestrel_lsp::remote::UriMapping;
///
/// let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
/// assert_eq!(
///     mapping.to_remote_uri("file:///client/ws/src/main.rs"),
///     "file:///remote/ws/src/main.rs"
/// );
/// assert_eq!(
///     mapping.to_client_uri("file:///remote/ws/src/main.rs"),
///     "file:///client/ws/src/main.rs"
/// );
/// assert_eq!(mapping.to_remote_uri("untitled:Untitled-1"), "untitled:Untitled-1");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriMapping {
    client_root_uri: String,
    remote_root_uri: String,
    client_root_path: String,
    remote_root_path: String,
}

impl UriMapping {
    /// Creates a mapping between `client_root` and `remote_root`, each
    /// either a `file://` URI or a plain absolute path.
    pub fn new(client_root: impl AsRef<str>, remote_root: impl AsRef<str>) -> Self {
        let client_root_uri = normalize_root_uri(client_root.as_ref());
        let remote_root_uri = normalize_root_uri(remote_root.as_ref());
        let client_root_path =
            file_uri_to_path(&client_root_uri).unwrap_or_else(|| client_root_uri.clone());
        let remote_root_path =
            file_uri_to_path(&remote_root_uri).unwrap_or_else(|| remote_root_uri.clone());
        Self {
            client_root_uri,
            remote_root_uri,
            client_root_path,
            remote_root_path,
        }
    }

    /// The client-view root URI (normalized, no trailing slash).
    pub fn client_root_uri(&self) -> &str {
        &self.client_root_uri
    }

    /// The remote-host root URI (normalized, no trailing slash).
    pub fn remote_root_uri(&self) -> &str {
        &self.remote_root_uri
    }

    /// Rewrites a client-view URI to the remote host's view. URIs not
    /// under the client root are returned unchanged.
    pub fn to_remote_uri(&self, uri: &str) -> String {
        match strip_root(uri, &self.client_root_uri) {
            Some(rest) => join_root(&self.remote_root_uri, rest),
            None => uri.to_string(),
        }
    }

    /// Rewrites a remote-host URI to the client view. URIs not under
    /// the remote root are returned unchanged.
    pub fn to_client_uri(&self, uri: &str) -> String {
        match strip_root(uri, &self.remote_root_uri) {
            Some(rest) => join_root(&self.client_root_uri, rest),
            None => uri.to_string(),
        }
    }

    /// Rewrites every URI in an outbound (client → server) JSON value
    /// to the remote view, and any `rootPath` string from the client
    /// root path to the remote root path.
    pub fn map_client_to_remote_json(&self, value: &Value) -> Value {
        self.map_json(value, Direction::ClientToRemote)
    }

    /// Rewrites every URI in an inbound (server → client) JSON value to
    /// the client view, and any `rootPath` string back to the client
    /// root path.
    pub fn map_remote_to_client_json(&self, value: &Value) -> Value {
        self.map_json(value, Direction::RemoteToClient)
    }

    fn map_json(&self, value: &Value, direction: Direction) -> Value {
        self.walk(value, direction, None)
    }

    fn walk(&self, value: &Value, direction: Direction, key: Option<&str>) -> Value {
        match value {
            Value::String(text) => {
                let mapped = if key == Some("rootPath") {
                    self.map_root_path(text, direction)
                } else {
                    match direction {
                        Direction::ClientToRemote => self.to_remote_uri(text),
                        Direction::RemoteToClient => self.to_client_uri(text),
                    }
                };
                Value::String(mapped)
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.walk(item, direction, None))
                    .collect(),
            ),
            Value::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), self.walk(v, direction, Some(k))))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn map_root_path(&self, path: &str, direction: Direction) -> String {
        let (from, to) = match direction {
            Direction::ClientToRemote => (&self.client_root_path, &self.remote_root_path),
            Direction::RemoteToClient => (&self.remote_root_path, &self.client_root_path),
        };
        match strip_root(path, from) {
            Some(rest) => join_root(to, rest),
            None => path.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    ClientToRemote,
    RemoteToClient,
}

/// Normalizes a root given as a URI or plain path to a URI without a
/// trailing slash (the filesystem root `/` is preserved as `file://`).
fn normalize_root_uri(root: &str) -> String {
    let uri = if root.starts_with('/') {
        path_to_file_uri(root)
    } else {
        root.to_string()
    };
    let trimmed = uri.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.ends_with(':') {
        // "/" was encoded to "file://" above; trimming stripped it to
        // "file:". Both spellings denote the root — keep "file://".
        "file://".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns `Some(rest)` when `value` equals `root` (`rest == ""`) or
/// sits under it at a `/` boundary (`rest` starts with `/`).
fn strip_root<'a>(value: &'a str, root: &'a str) -> Option<&'a str> {
    if value == root {
        return Some("");
    }
    if root == "/" && value.starts_with('/') {
        return Some(value);
    }
    if value.len() > root.len()
        && value.starts_with(root)
        && value.as_bytes().get(root.len()) == Some(&b'/')
    {
        return Some(&value[root.len()..]);
    }
    None
}

fn join_root(root: &str, rest: &str) -> String {
    if rest.is_empty() {
        return root.to_string();
    }
    if let Some(stripped) = root.strip_suffix('/') {
        // Only the degenerate "/" (or "file://") root keeps its slash.
        format!("{stripped}/{rest}", rest = rest.trim_start_matches('/'))
    } else {
        format!("{root}{rest}")
    }
}

/// Converts a filesystem path to a `file://` URI, percent-encoding every
/// byte outside the unreserved set and `/`.
///
/// ```
/// use kestrel_lsp::remote::path_to_file_uri;
/// assert_eq!(path_to_file_uri("/my proj/a.rs"), "file:///my%20proj/a.rs");
/// ```
pub fn path_to_file_uri(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len() + 8);
    out.push_str("file://");
    for &byte in path.as_bytes() {
        let unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0xF) as usize] as char);
        }
    }
    out
}

/// Converts a `file://` URI back to a filesystem path, percent-decoding
/// `%XX` sequences. `file://localhost/...` loses the host; another host
/// becomes a `//host/...` path. Returns `None` for non-file URIs.
///
/// ```
/// use kestrel_lsp::remote::file_uri_to_path;
/// assert_eq!(file_uri_to_path("file:///my%20proj/a.rs"), Some("/my proj/a.rs".to_string()));
/// assert_eq!(file_uri_to_path("untitled:Untitled-1"), None);
/// ```
pub fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else if rest.is_empty() {
        String::new()
    } else {
        format!("//{rest}")
    };
    Some(percent_decode(&path))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some((hi << 4) | lo),
                _ => None,
            }
        } else {
            None
        };
        match decoded {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Stateful UTF-8 chunker for outbound bytes: concatenating every
/// [`push`](Utf8ChunkEncoder::push) result plus
/// [`finish`](Utf8ChunkEncoder::finish) equals
/// `String::from_utf8_lossy(all_input)`, but a multi-byte character
/// split across chunks is held for the next push instead of being
/// mangled into U+FFFD.
#[derive(Debug, Default)]
pub struct Utf8ChunkEncoder {
    /// Bytes of an incomplete multi-byte sequence held for the next chunk.
    pending: Vec<u8>,
}

impl Utf8ChunkEncoder {
    /// Creates an encoder holding nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes currently held (an incomplete trailing character).
    pub fn buffered_len(&self) -> usize {
        self.pending.len()
    }

    /// Encodes `chunk`, returning the text that is safe to emit now
    /// (empty when the chunk only extends a held character).
    pub fn push(&mut self, chunk: &[u8]) -> String {
        let mut joined_storage: Vec<u8>;
        let mut rest: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            joined_storage = std::mem::take(&mut self.pending);
            joined_storage.extend_from_slice(chunk);
            &joined_storage
        };
        let mut out = String::new();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&rest[..valid_up_to]));
                    match err.error_len() {
                        Some(len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid_up_to + len..];
                        }
                        None => {
                            self.pending.extend_from_slice(&rest[valid_up_to..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// Flushes any held partial character as U+FFFD.
    pub fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned()
    }
}

/// Shared pipe state between the transport halves (synchronous `poll`
/// impls) and the pump task (async side). Lock holds are always brief
/// and never span an await.
struct Shared {
    state: Mutex<SharedState>,
}

#[derive(Default)]
struct SharedState {
    /// Inbound bytes ready for the reader half.
    buf: VecDeque<u8>,
    /// The daemon ended the stream normally (`Exit`, or channel EOF).
    eof: bool,
    /// The stream failed (daemon `Error` or channel failure).
    error: Option<String>,
    /// Reader half is parked waiting for bytes/EOF.
    read_waker: Option<Waker>,
    /// Writer half is parked in `poll_flush`.
    flush_waker: Option<Waker>,
    /// Writer half is parked on the outbound buffer cap.
    write_waker: Option<Waker>,
    /// Bytes handed to the pump but not yet sent over the channel.
    inflight_bytes: usize,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedState::default()),
        }
    }

    fn push_inbound(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let waker = {
            let mut state = self.state.lock().unwrap();
            state.buf.extend(bytes.iter().copied());
            state.read_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn set_eof(&self) {
        let waker = {
            let mut state = self.state.lock().unwrap();
            state.eof = true;
            state.read_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn set_error(&self, message: String) {
        let wakers = {
            let mut state = self.state.lock().unwrap();
            state.error = Some(message);
            (
                state.read_waker.take(),
                state.flush_waker.take(),
                state.write_waker.take(),
            )
        };
        for waker in [wakers.0, wakers.1, wakers.2].into_iter().flatten() {
            waker.wake();
        }
    }

    fn add_inflight(&self, n: usize) {
        self.state.lock().unwrap().inflight_bytes += n;
    }

    fn sub_inflight(&self, n: usize) {
        let wakers = {
            let mut state = self.state.lock().unwrap();
            state.inflight_bytes = state.inflight_bytes.saturating_sub(n);
            if state.inflight_bytes == 0 {
                (state.flush_waker.take(), state.write_waker.take())
            } else {
                (None, state.write_waker.take())
            }
        };
        for waker in [wakers.0, wakers.1].into_iter().flatten() {
            waker.wake();
        }
    }

    fn inflight(&self) -> usize {
        self.state.lock().unwrap().inflight_bytes
    }

    fn is_terminal(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.eof || state.error.is_some()
    }
}

/// A byte pipe to a language server running on the remote host,
/// implementing `AsyncRead` + `AsyncWrite` so it can be split and handed
/// to [`LspClient::new`](crate::LspClient::new) exactly like a local
/// stdio pipe.
///
/// Must be created inside a Tokio runtime (the pump task is spawned by
/// [`connect`](RemoteLspTransport::connect)). Dropping the transport
/// (both halves of a `tokio::io::split`) sends `LspClose` after any
/// already-queued outbound data.
pub struct RemoteLspTransport<C> {
    shared: Arc<Shared>,
    out_tx: mpsc::UnboundedSender<String>,
    shutdown: Arc<Notify>,
    encoder: Utf8ChunkEncoder,
    mapper: Option<Arc<UriMapping>>,
    /// Outbound bytes not yet forming a complete LSP frame (mapping path).
    in_frame: Vec<u8>,
    /// Complete mapped frames waiting to be queued to the pump.
    out_frames: VecDeque<u8>,
    passthrough_out: bool,
    write_closed: bool,
    _pump: tokio::task::JoinHandle<()>,
    // `PhantomData<fn() -> C>` keeps the transport `Unpin` for any `C`
    // (the channel type itself lives in the pump task).
    _channel: std::marker::PhantomData<fn() -> C>,
}

impl<C: RemoteLspChannel> RemoteLspTransport<C> {
    /// Sends `LspSpawn` for `options` under `session_id` over `channel`
    /// and waits for the daemon's `LspSpawned` acknowledgement, then
    /// starts the byte pump.
    ///
    /// # Errors
    ///
    /// [`RemoteTransportError::Remote`] when the daemon rejects the
    /// spawn, [`RemoteTransportError::Exited`]/`Closed` when the stream
    /// ends first, [`RemoteTransportError::Channel`] when sending
    /// fails. Responses for other ids are skipped during the handshake
    /// (a demux adapter should already filter them). Wrap the call in a
    /// timeout if the daemon might never answer.
    pub async fn connect(
        channel: C,
        session_id: u64,
        options: RemoteLspOptions,
    ) -> Result<Self, RemoteTransportError> {
        let RemoteLspOptions {
            program,
            args,
            cwd,
            env,
            uri_mapping,
        } = options;
        let channel = channel;
        channel
            .send_request(Request::LspSpawn {
                id: session_id,
                program,
                args,
                cwd,
                env,
            })
            .await?;
        loop {
            match channel.next_response().await? {
                Some(Response::LspSpawned { id }) if id == session_id => break,
                Some(Response::Error { id, code, message }) if id == session_id => {
                    return Err(RemoteTransportError::Remote { code, message });
                }
                Some(Response::Exit { id, code }) if id == session_id => {
                    return Err(RemoteTransportError::Exited(code));
                }
                Some(_) => continue,
                None => {
                    return Err(RemoteTransportError::Closed(
                        "channel closed during lsp spawn".to_string(),
                    ));
                }
            }
        }

        let shared = Arc::new(Shared::new());
        let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
        let shutdown = Arc::new(Notify::new());
        let mapper = uri_mapping.map(Arc::new);
        let pump = tokio::spawn(run_pump(
            channel,
            session_id,
            Arc::clone(&shared),
            out_rx,
            Arc::clone(&shutdown),
            mapper.clone(),
        ));
        Ok(Self {
            shared,
            out_tx,
            shutdown,
            encoder: Utf8ChunkEncoder::new(),
            passthrough_out: mapper.is_none(),
            mapper,
            in_frame: Vec::new(),
            out_frames: VecDeque::new(),
            write_closed: false,
            _pump: pump,
            _channel: std::marker::PhantomData,
        })
    }
}

impl<C> RemoteLspTransport<C> {
    /// Queues one already-encoded text chunk for the pump and accounts
    /// its bytes as in-flight until the pump hands it to the channel.
    fn queue_text(&self, text: String) {
        if text.is_empty() {
            return;
        }
        self.shared.add_inflight(text.len());
        if self.out_tx.send(text).is_err() {
            // Pump is gone (terminal state); the accounting is moot
            // because `poll_flush` also unblocks on the terminal flag.
            self.shared.sub_inflight(usize::MAX);
        }
    }

    /// Moves mapped outbound bytes through the UTF-8 chunker into the
    /// pump queue.
    fn drain_out_frames(&mut self) {
        if self.out_frames.is_empty() {
            return;
        }
        let bytes: Vec<u8> = self.out_frames.drain(..).collect();
        let text = self.encoder.push(&bytes);
        self.queue_text(text);
    }

    fn buffered_out_bytes(&self) -> usize {
        self.in_frame.len() + self.out_frames.len() + self.shared.inflight()
    }
}

impl<C> Drop for RemoteLspTransport<C> {
    fn drop(&mut self) {
        // Wake any parked halves (they are being dropped too, but a
        // `select` on the pump reads this first), then ask the pump to
        // drain queued data and send `LspClose`. `notify_one` stores a
        // permit when the pump is not currently waiting, so the signal
        // is not lost.
        self.shutdown.notify_one();
    }
}

impl<C> AsyncRead for RemoteLspTransport<C> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut state = self.shared.state.lock().unwrap();
        if !state.buf.is_empty() {
            let n = state.buf.len().min(buf.remaining());
            let bytes: Vec<u8> = state.buf.drain(..n).collect();
            buf.put_slice(&bytes);
            return Poll::Ready(Ok(()));
        }
        if let Some(error) = &state.error {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                error.clone(),
            )));
        }
        if state.eof {
            return Poll::Ready(Ok(()));
        }
        state.read_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl<C> AsyncWrite for RemoteLspTransport<C> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.write_closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "remote lsp transport is shut down",
            )));
        }
        if this.shared.is_terminal() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "remote lsp session has ended",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.buffered_out_bytes() >= MAX_BUFFERED_OUT_BYTES {
            let mut state = this.shared.state.lock().unwrap();
            state.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }

        if this.mapper.is_some() && !this.passthrough_out {
            this.in_frame.extend_from_slice(buf);
            let mapper = Arc::clone(this.mapper.as_ref().unwrap());
            loop {
                match decode_message(&this.in_frame) {
                    Ok(Some((body, used))) => {
                        let raw: Vec<u8> = this.in_frame.drain(..used).collect();
                        match serde_json::from_slice::<Value>(body.as_bytes()) {
                            Ok(value) => {
                                let mapped = mapper.map_client_to_remote_json(&value);
                                this.out_frames
                                    .extend(encode_bytes(mapped.to_string().as_bytes()));
                            }
                            Err(_) => this.out_frames.extend(raw),
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        // Malformed framing: fail open — forward the
                        // buffered bytes untouched and never translate
                        // again on this connection.
                        this.passthrough_out = true;
                        let drained = std::mem::take(&mut this.in_frame);
                        this.out_frames.extend(drained);
                        break;
                    }
                }
            }
            this.drain_out_frames();
        } else {
            let text = this.encoder.push(buf);
            this.queue_text(text);
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.mapper.is_some() && !this.passthrough_out {
            this.drain_out_frames();
        }
        // A held partial character must not strand bytes the caller
        // believes are flushed; emit it lossily (see module docs).
        let tail = this.encoder.finish();
        this.queue_text(tail);

        let mut state = this.shared.state.lock().unwrap();
        if state.error.is_some() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                state.error.clone().unwrap_or_default(),
            )));
        }
        if state.inflight_bytes == 0 || state.eof {
            return Poll::Ready(Ok(()));
        }
        state.flush_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.as_mut().get_mut().write_closed = true;
        self.poll_flush(cx)
    }
}

/// The pump task: owns the channel and moves bytes both ways for one
/// session until the daemon ends the stream or the transport is dropped.
async fn run_pump<C: RemoteLspChannel>(
    channel: C,
    session_id: u64,
    shared: Arc<Shared>,
    mut out_rx: mpsc::UnboundedReceiver<String>,
    shutdown: Arc<Notify>,
    in_mapper: Option<Arc<UriMapping>>,
) {
    let mut recv_fut = Box::pin(channel.next_response());
    let mut frame_buf: Vec<u8> = Vec::new();
    let mut passthrough = in_mapper.is_none();

    // Inbound bytes waiting for EOF/error are flushed raw (unmapped)
    // so the client reader observes the same truncation a local pipe
    // would produce.
    macro_rules! flush_raw {
        () => {
            if !frame_buf.is_empty() {
                let raw: Vec<u8> = frame_buf.drain(..).collect();
                shared.push_inbound(&raw);
            }
        };
    }

    'pump: loop {
        tokio::select! {
            biased;
            _ = shutdown.notified() => {
                // Transport dropped: send everything already queued,
                // then ask the daemon to close the session.
                while let Ok(data) = out_rx.try_recv() {
                    let len = data.len();
                    let _ = channel
                        .send_request(Request::LspData { id: session_id, data })
                        .await;
                    shared.sub_inflight(len);
                }
                let _ = channel
                    .send_request(Request::LspClose { id: session_id })
                    .await;
                break 'pump;
            }
            outgoing = out_rx.recv() => {
                match outgoing {
                    Some(data) => {
                        let len = data.len();
                        match channel
                            .send_request(Request::LspData { id: session_id, data })
                            .await
                        {
                            Ok(()) => shared.sub_inflight(len),
                            Err(e) => {
                                flush_raw!();
                                shared.set_error(e.to_string());
                                break 'pump;
                            }
                        }
                    }
                    None => break 'pump,
                }
            }
            response = &mut recv_fut => {
                match response {
                    Err(e) => {
                        flush_raw!();
                        shared.set_error(e.to_string());
                        break 'pump;
                    }
                    Ok(None) => {
                        flush_raw!();
                        shared.set_eof();
                        break 'pump;
                    }
                    Ok(Some(resp)) => {
                        recv_fut = Box::pin(channel.next_response());
                        match resp {
                            Response::LspData { id, data } if id == session_id => {
                                if passthrough {
                                    shared.push_inbound(data.as_bytes());
                                } else {
                                    frame_buf.extend_from_slice(data.as_bytes());
                                    let mapper = in_mapper.as_ref().unwrap();
                                    let mut emit: Vec<u8> = Vec::new();
                                    loop {
                                        match decode_message(&frame_buf) {
                                            Ok(Some((body, used))) => {
                                                let raw: Vec<u8> =
                                                    frame_buf.drain(..used).collect();
                                                match serde_json::from_slice::<Value>(
                                                    body.as_bytes(),
                                                ) {
                                                    Ok(value) => {
                                                        let mapped =
                                                            mapper.map_remote_to_client_json(&value);
                                                        emit.extend(encode_bytes(
                                                            mapped.to_string().as_bytes(),
                                                        ));
                                                    }
                                                    Err(_) => emit.extend(raw),
                                                }
                                            }
                                            Ok(None) => break,
                                            Err(_) => {
                                                passthrough = true;
                                                emit.append(&mut frame_buf);
                                                break;
                                            }
                                        }
                                    }
                                    shared.push_inbound(&emit);
                                }
                            }
                            Response::Exit { id, .. } if id == session_id => {
                                flush_raw!();
                                shared.set_eof();
                                break 'pump;
                            }
                            Response::Error {
                                id,
                                code,
                                message,
                            } if id == session_id => {
                                flush_raw!();
                                shared.set_error(format!("{code}: {message}"));
                                break 'pump;
                            }
                            _ => {
                                // Other sessions' traffic (a demux
                                // adapter should filter these) and
                                // duplicate spawn acks: not ours to read.
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{initialize_params, LspClient, LspHandler, Notification, ServerRequest};
    use crate::transport::{encode_message, FrameDecoder};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::io::{split, AsyncReadExt, AsyncWriteExt};

    // -- UriMapping -----------------------------------------------------

    #[test]
    fn uri_mapping_rewrites_under_root_only() {
        let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
        assert_eq!(mapping.client_root_uri(), "file:///client/ws");
        assert_eq!(mapping.remote_root_uri(), "file:///remote/ws");
        assert_eq!(
            mapping.to_remote_uri("file:///client/ws"),
            "file:///remote/ws"
        );
        assert_eq!(
            mapping.to_remote_uri("file:///client/ws/src/a.rs"),
            "file:///remote/ws/src/a.rs"
        );
        // Boundary: `ws2` is not under `ws`.
        assert_eq!(
            mapping.to_remote_uri("file:///client/ws2/a.rs"),
            "file:///client/ws2/a.rs"
        );
        assert_eq!(
            mapping.to_remote_uri("file:///elsewhere/a.rs"),
            "file:///elsewhere/a.rs"
        );
        assert_eq!(
            mapping.to_remote_uri("untitled:Untitled-1"),
            "untitled:Untitled-1"
        );
        assert_eq!(
            mapping.to_client_uri("file:///remote/ws/a.rs"),
            "file:///client/ws/a.rs"
        );
        // Trailing slashes on construction are normalized away.
        let slashed = UriMapping::new("file:///client/ws/", "/remote/ws/");
        assert_eq!(
            slashed.to_remote_uri("file:///client/ws/a.rs"),
            "file:///remote/ws/a.rs"
        );
    }

    #[test]
    fn uri_mapping_json_rewrites_nested_uris_and_root_path() {
        let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
        let outbound = json!({
            "rootUri": "file:///client/ws",
            "rootPath": "/client/ws",
            "workspaceFolders": [{ "uri": "file:///client/ws", "name": "ws" }],
            "textDocument": { "uri": "file:///client/ws/src/a.rs" },
            "locations": [{ "uri": "file:///remote/ws/already.rs" }],
            "text": "mention file:///client/ws inside prose stays a plain string value",
            "count": 3,
        });
        let mapped = mapping.map_client_to_remote_json(&outbound);
        assert_eq!(mapped["rootUri"], "file:///remote/ws");
        assert_eq!(mapped["rootPath"], "/remote/ws");
        assert_eq!(mapped["workspaceFolders"][0]["uri"], "file:///remote/ws");
        assert_eq!(mapped["textDocument"]["uri"], "file:///remote/ws/src/a.rs");
        // Already-remote URIs are untouched outbound…
        assert_eq!(
            mapped["locations"][0]["uri"],
            "file:///remote/ws/already.rs"
        );
        // …and plain prose is not a URI prefix match.
        assert_eq!(
            mapped["text"],
            "mention file:///client/ws inside prose stays a plain string value"
        );
        assert_eq!(mapped["count"], 3);

        let inbound = json!({
            "uri": "file:///remote/ws/src/a.rs",
            "diagnostics": [{ "message": "file:///remote/ws prose" }],
        });
        let back = mapping.map_remote_to_client_json(&inbound);
        assert_eq!(back["uri"], "file:///client/ws/src/a.rs");
        assert_eq!(back["diagnostics"][0]["message"], "file:///remote/ws prose");
    }

    #[test]
    fn options_from_launch_plan_carry_command_args_and_root() {
        use crate::registry::{LaunchPlan, ServerRegistry};
        use kestrel_syntax::Language;
        use std::path::Path;

        let registry = ServerRegistry::builtin();
        let plan: LaunchPlan = registry
            .for_language(Language::Rust)
            .unwrap()
            .build_launch(None, Some(Path::new("/remote/ws")))
            .unwrap();
        let options = RemoteLspOptions::from_launch_plan(&plan, None);
        assert_eq!(options.program, plan.command);
        assert_eq!(options.args, plan.args);
        assert_eq!(options.cwd.as_deref(), Some("/remote/ws"));
        assert!(options.env.is_empty());
        assert!(options.uri_mapping.is_none());
    }

    #[test]
    fn path_uri_conversions_roundtrip_and_encode() {
        assert_eq!(
            path_to_file_uri("/my proj/café.rs"),
            "file:///my%20proj/caf%C3%A9.rs"
        );
        assert_eq!(
            file_uri_to_path("file:///my%20proj/caf%C3%A9.rs"),
            Some("/my proj/café.rs".to_string())
        );
        assert_eq!(
            file_uri_to_path("file://localhost/ws/a.rs"),
            Some("/ws/a.rs".to_string())
        );
        assert_eq!(file_uri_to_path("https://example.com/a"), None);
        // A literal '%' in a path survives the round trip.
        let path = "/100%/a%b.rs";
        assert_eq!(
            file_uri_to_path(&path_to_file_uri(path)),
            Some(path.to_string())
        );
    }

    mod prop_tests {
        use super::*;
        use tear_pbt::prelude::*;

        fn printable_string(max_len: usize) -> Gen<String> {
            gens::string_of(gens::char_range(' '..='~'), 0..=max_len)
        }

        #[test]
        fn uri_mapping_roundtrips_any_suffix_under_root() {
            property(printable_string(40), |_cx, suffix: String| {
                // Spaces and friends are fine: URI *values* here are
                // already-encoded strings; mapping is pure prefix work.
                let mapping = UriMapping::new("file:///client/ws", "/remote/host/ws");
                let client_uri = format!("file:///client/ws/{suffix}");
                let remote_uri = mapping.to_remote_uri(&client_uri);
                prop_assert_eq!(&remote_uri, &format!("file:///remote/host/ws/{suffix}"));
                prop_assert_eq!(mapping.to_client_uri(&remote_uri), client_uri);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn uri_mapping_leaves_foreign_values_unchanged() {
            property(printable_string(60), |_cx, text: String| {
                let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
                // Values not starting at a root boundary never change.
                if !text.starts_with("file:///client/ws") && !text.starts_with("file:///remote/ws")
                {
                    prop_assert_eq!(mapping.to_remote_uri(&text), text.clone());
                    prop_assert_eq!(mapping.to_client_uri(&text), text);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn path_roundtrips_through_file_uri() {
            property(
                gens::string_of(gens::char_range(' '..='~'), 1..=40),
                |_cx, path: String| {
                    let full = format!("/{path}");
                    prop_assert_eq!(file_uri_to_path(&path_to_file_uri(&full)), Some(full));
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn json_mapping_outbound_is_idempotent() {
            property(printable_string(120), |_cx, text: String| {
                // `serde_json::Value` has no `Arbitrary` impl; parsed
                // text is the value generator (most inputs fail to
                // parse and trivially satisfy the property).
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
                    let once = mapping.map_client_to_remote_json(&value);
                    let twice = mapping.map_client_to_remote_json(&once);
                    prop_assert_eq!(&once, &twice);
                    let once_in = mapping.map_remote_to_client_json(&value);
                    let twice_in = mapping.map_remote_to_client_json(&once_in);
                    prop_assert_eq!(&once_in, &twice_in);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn encoder_matches_lossy_for_any_split() {
            property(
                gens::tuple((
                    gens::bytes_len(0..256),
                    gens::vec(gens::usize_range(0..=255), 0..8),
                )),
                |_cx, (bytes, splits): (Vec<u8>, Vec<usize>)| {
                    let mut points: Vec<usize> =
                        splits.into_iter().map(|p| p.min(bytes.len())).collect();
                    points.sort_unstable();
                    points.dedup();
                    let mut encoder = Utf8ChunkEncoder::new();
                    let mut out = String::new();
                    let mut last = 0;
                    for point in points {
                        out.push_str(&encoder.push(&bytes[last..point]));
                        last = point;
                    }
                    out.push_str(&encoder.push(&bytes[last..]));
                    out.push_str(&encoder.finish());
                    prop_assert_eq!(out, String::from_utf8_lossy(&bytes).into_owned());
                    prop_assert_eq!(encoder.buffered_len(), 0);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }

    // -- Utf8ChunkEncoder ------------------------------------------------

    #[test]
    fn encoder_holds_split_multibyte_characters() {
        let mut encoder = Utf8ChunkEncoder::new();
        let text = "aé✓b";
        let mut out = String::new();
        for byte in text.as_bytes() {
            out.push_str(&encoder.push(&[*byte]));
        }
        out.push_str(&encoder.finish());
        assert_eq!(out, text);
    }

    #[test]
    fn encoder_replaces_invalid_sequences_like_lossy() {
        for input in [
            &[0xFFu8][..],
            &[0x80, 0x80][..],
            b"a\xffb",
            b"\xc3\x28",
            b"\xf0\x9f\x98",
            b"\xed\xa0\x80ok",
        ] {
            let mut encoder = Utf8ChunkEncoder::new();
            let mut out = encoder.push(input);
            out.push_str(&encoder.finish());
            assert_eq!(
                out,
                String::from_utf8_lossy(input).into_owned(),
                "input: {input:?}"
            );
        }
    }

    // -- Transport over an in-memory fake daemon --------------------------

    #[derive(Default)]
    struct RecordingHandler {
        notifications: StdMutex<Vec<Notification>>,
    }

    impl LspHandler for RecordingHandler {
        fn on_notification(&self, notification: &Notification) {
            self.notifications
                .lock()
                .unwrap()
                .push(notification.clone());
        }

        fn on_server_request(
            &self,
            request: &ServerRequest,
        ) -> Result<Option<Value>, crate::LspError> {
            match request.method.as_str() {
                "window/workDoneProgress/create" => Ok(Some(Value::Null)),
                _ => Err(crate::rpc_method_not_found(request.method.clone())),
            }
        }
    }

    /// In-memory [`RemoteLspChannel`] whose peer is a spawned fake
    /// daemon task; `log` records what the "server process" observed.
    struct FakeChannel {
        req_tx: mpsc::UnboundedSender<Request>,
        resp_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Response>>,
    }

    impl RemoteLspChannel for FakeChannel {
        async fn send_request(&self, req: Request) -> Result<(), RemoteTransportError> {
            self.req_tx
                .send(req)
                .map_err(|_| RemoteTransportError::Closed("fake daemon gone".to_string()))
        }

        async fn next_response(&self) -> Result<Option<Response>, RemoteTransportError> {
            Ok(self.resp_rx.lock().await.recv().await)
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum FakeMode {
        /// Stateful fake LSP server (initialize/didOpen/hover/shutdown).
        Lsp,
        /// Echo every `LspData` chunk straight back.
        Echo,
        /// Answer the spawn itself with a terminal `Error`.
        RejectSpawn,
    }

    fn fake_channel(mode: FakeMode) -> (FakeChannel, Arc<StdMutex<Vec<String>>>) {
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<Request>();
        let (resp_tx, resp_rx) = mpsc::unbounded_channel::<Response>();
        let log = Arc::new(StdMutex::new(Vec::<String>::new()));
        let task_log = Arc::clone(&log);
        tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let mut root_uri = Value::Null;
            let mut open_uri = Value::Null;
            while let Some(req) = req_rx.recv().await {
                match req {
                    Request::LspSpawn {
                        id,
                        program,
                        args,
                        cwd,
                        env,
                    } => {
                        task_log.lock().unwrap().push(format!(
                            "spawn {program} {:?} cwd={cwd:?} env={}",
                            args,
                            env.len()
                        ));
                        if mode == FakeMode::RejectSpawn {
                            let _ = resp_tx.send(Response::Error {
                                id,
                                code: ErrorCode::Io,
                                message: "no such program on host".to_string(),
                            });
                        } else {
                            let _ = resp_tx.send(Response::LspSpawned { id });
                        }
                    }
                    Request::LspData { id, data } => {
                        if mode == FakeMode::Echo {
                            let _ = resp_tx.send(Response::LspData { id, data });
                            continue;
                        }
                        if let Ok(bodies) = decoder.feed(data.as_bytes()) {
                            for body in bodies {
                                let Ok(value) = serde_json::from_slice::<Value>(&body) else {
                                    continue;
                                };
                                task_log.lock().unwrap().push(format!("msg {value}"));
                                let method = value["method"].as_str().unwrap_or("").to_string();
                                let reply =
                                    |resp_tx: &mpsc::UnboundedSender<Response>, result: Value| {
                                        let framed = encode_bytes(
                                            serde_json::to_vec(&json!({
                                                "jsonrpc": "2.0",
                                                "id": value["id"],
                                                "result": result,
                                            }))
                                            .unwrap()
                                            .as_slice(),
                                        );
                                        let _ = resp_tx.send(Response::LspData {
                                            id,
                                            data: String::from_utf8_lossy(&framed).into_owned(),
                                        });
                                    };
                                match method.as_str() {
                                    "initialize" => {
                                        let params = &value["params"];
                                        root_uri = params
                                            .get("workspaceFolders")
                                            .and_then(|f| f.get(0))
                                            .map(|f| f["uri"].clone())
                                            .unwrap_or_else(|| params["rootUri"].clone());
                                        reply(
                                            &resp_tx,
                                            json!({
                                                "capabilities": {
                                                    "textDocumentSync": {
                                                        "openClose": true,
                                                        "change": 2,
                                                        "save": { "includeText": true },
                                                    },
                                                    "hoverProvider": true,
                                                },
                                                "serverInfo": { "name": "fake-lsp" },
                                            }),
                                        );
                                    }
                                    "textDocument/didOpen" => {
                                        open_uri = value["params"]["textDocument"]["uri"].clone();
                                        let framed = encode_bytes(
                                            serde_json::to_vec(&json!({
                                                "jsonrpc": "2.0",
                                                "method": "textDocument/publishDiagnostics",
                                                "params": {
                                                    "uri": open_uri,
                                                    "diagnostics": [{
                                                        "range": {
                                                            "start": { "line": 0, "character": 0 },
                                                            "end": { "line": 0, "character": 1 },
                                                        },
                                                        "severity": 1,
                                                        "message": "remote diag",
                                                    }],
                                                },
                                            }))
                                            .unwrap()
                                            .as_slice(),
                                        );
                                        let _ = resp_tx.send(Response::LspData {
                                            id,
                                            data: String::from_utf8_lossy(&framed).into_owned(),
                                        });
                                    }
                                    "textDocument/hover" => {
                                        reply(
                                            &resp_tx,
                                            json!({
                                                "uri": value["params"]["textDocument"]["uri"],
                                                "openUri": open_uri,
                                                "rootUri": root_uri,
                                            }),
                                        );
                                    }
                                    "shutdown" => reply(&resp_tx, Value::Null),
                                    _ => {}
                                }
                            }
                        }
                    }
                    Request::LspClose { id } => {
                        task_log.lock().unwrap().push("lsp-close".to_string());
                        let _ = resp_tx.send(Response::Exit { id, code: 0 });
                    }
                    _ => {}
                }
            }
        });
        (
            FakeChannel {
                req_tx,
                resp_rx: tokio::sync::Mutex::new(resp_rx),
            },
            log,
        )
    }

    async fn wait_for_log(log: &StdMutex<Vec<String>>, needle: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if log.lock().unwrap().iter().any(|line| line.contains(needle)) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "log never gained {needle:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn connect_surfaces_daemon_spawn_rejection() {
        let (channel, _log) = fake_channel(FakeMode::RejectSpawn);
        let err = match RemoteLspTransport::connect(
            channel,
            9,
            RemoteLspOptions::new("/nonexistent/lsp"),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("connect unexpectedly succeeded"),
        };
        assert!(
            matches!(
                err,
                RemoteTransportError::Remote {
                    code: ErrorCode::Io,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn remote_transport_drives_lsp_client_with_uri_mapping() {
        let (channel, log) = fake_channel(FakeMode::Lsp);
        let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
        let transport = RemoteLspTransport::connect(
            channel,
            42,
            RemoteLspOptions::new("fake-lsp")
                .args(vec!["--stdio".to_string()])
                .cwd("/remote/ws")
                .uri_mapping(mapping),
        )
        .await
        .unwrap();
        wait_for_log(&log, "spawn fake-lsp").await;
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("cwd=Some(\"/remote/ws\")")),
            "spawn reached daemon with cwd: {:?}",
            log.lock().unwrap()
        );

        let handler = Arc::new(RecordingHandler::default());
        let (reader, writer) = split(transport);
        let client = LspClient::new(reader, writer, handler.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.initialize(
                initialize_params(
                    Some(vec![lsp_types::WorkspaceFolder {
                        uri: "file:///client/ws".parse().unwrap(),
                        name: "ws".to_string(),
                    }]),
                    crate::default_client_capabilities(),
                ),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("initialize timed out")
        .unwrap();
        assert_eq!(result.server_info.unwrap().name, "fake-lsp");
        // The server saw the root translated to the remote view.
        wait_for_log(&log, "file:///remote/ws").await;

        let client_uri = "file:///client/ws/src/main.rs";
        client
            .did_open(client_uri, "rust", 1, "fn main() {}\n".to_string())
            .await
            .unwrap();
        // The server saw `didOpen` with the remote URI…
        wait_for_log(&log, "file:///remote/ws/src/main.rs").await;
        // …and the diagnostics notification came back in client view.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let diags: Vec<Notification> = handler
                .notifications
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.method == "textDocument/publishDiagnostics")
                .cloned()
                .collect();
            if let Some(diag) = diags.first() {
                assert_eq!(diag.params["uri"], client_uri);
                assert_eq!(diag.params["diagnostics"][0]["message"], "remote diag");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no diagnostics notification"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Hover result URIs (request echo + server-observed values) all
        // arrive translated back to the client view.
        let hover = client
            .request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": client_uri },
                    "position": { "line": 0, "character": 0 },
                }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(hover["uri"], client_uri);
        assert_eq!(hover["openUri"], client_uri);
        assert_eq!(hover["rootUri"], "file:///client/ws");

        client.shutdown(Duration::from_secs(5)).await.unwrap();
        client.close().await;
        // Dropping happened via client close + split-half drops below;
        // the transport sends LspClose once its last half is gone.
        drop(client);
        wait_for_log(&log, "lsp-close").await;
    }

    #[tokio::test]
    async fn split_frame_and_split_character_survive_the_pipe() {
        let (channel, _log) = fake_channel(FakeMode::Echo);
        let transport = RemoteLspTransport::connect(channel, 5, RemoteLspOptions::new("echo"))
            .await
            .unwrap();
        let (mut reader, mut writer) = split(transport);

        // One frame split inside the multi-byte 'é' (2 bytes), written
        // in two writes with no flush between (flush is only contracted
        // at character boundaries), plus a second coalesced frame.
        let frame1 = encode_message("{\"text\":\"café\"}");
        let split_at = frame1.windows(2).position(|w| w == "é".as_bytes()).unwrap() + 1;
        let mut frame2 = encode_message("{\"n\":2}");
        writer.write_all(&frame1[..split_at]).await.unwrap();
        frame2.splice(0..0, frame1[split_at..].iter().copied());
        writer.write_all(&frame2).await.unwrap();
        writer.flush().await.unwrap();

        let expected_len = frame1.len() + encode_message("{\"n\":2}").len();
        let mut got = vec![0u8; expected_len];
        tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut got))
            .await
            .expect("echo timed out")
            .unwrap();
        let mut expected = frame1.clone();
        expected.extend_from_slice(&encode_message("{\"n\":2}"));
        assert_eq!(got, expected);
    }

    #[tokio::test]
    async fn transport_without_mapping_is_byte_transparent() {
        let (channel, log) = fake_channel(FakeMode::Lsp);
        let transport = RemoteLspTransport::connect(channel, 11, RemoteLspOptions::new("fake-lsp"))
            .await
            .unwrap();
        let handler = Arc::new(RecordingHandler::default());
        let (reader, writer) = split(transport);
        let client = LspClient::new(reader, writer, handler);
        client
            .initialize(
                initialize_params(
                    Some(vec![lsp_types::WorkspaceFolder {
                        uri: "file:///remote/ws".parse().unwrap(),
                        name: "ws".to_string(),
                    }]),
                    crate::default_client_capabilities(),
                ),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        // No translation layer: the server observes exactly the URI
        // the client sent (see the mapping test for the contrast).
        client
            .did_open("file:///remote/ws/a.rs", "rust", 1, "x".to_string())
            .await
            .unwrap();
        wait_for_log(&log, "\"file:///remote/ws/a.rs\"").await;
        client.shutdown(Duration::from_secs(5)).await.unwrap();
        client.close().await;
    }
}
