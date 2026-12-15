//! Protocol v1 message set.
//!
//! Every message carries a request `id`. For one-shot requests the response
//! echoes it; for streamed operations (exec output, PTY, LSP pipe, watch,
//! search) every chunk repeats the opening request's id and the stream
//! ends with exactly one terminal [`Response::Exit`] or [`Response::Error`]
//! bearing the same id. Session follow-ups (`PtyInput`, `PtyResize`,
//! `LspData`, closes) reuse the session id — the opening request's id — in
//! their own `id` field. [`Request::Cancel`] is the one two-id message: its
//! own `id` correlates the `Ack`, and `target` names the operation to abort.
//!
//! Payload strings are UTF-8 text: terminal and LSP traffic is text in
//! practice, and file contents in v1 are text files. Non-UTF-8 file bytes
//! are rejected by the daemon with [`crate::ErrorCode::InvalidInput`]; a
//! binary-safe payload encoding is a protocol-major-2 concern behind the
//! same framing.
//!
//! This module still houses the whole message set: protocol v2 (issue
//! #515) added its variants to these same enums rather than forking the
//! types, gated by [`Request::minimum_protocol`] plus the
//! [`Capability::FsMutate`] capability, so a v1-negotiated session
//! carries exactly the v1 wire set and existing peers keep compiling
//! against one `Request`/`Response` pair. The v2 variants are marked
//! as such on each variant.

pub mod error;
pub mod fs;
pub mod handshake;
pub mod search;

pub use error::ErrorCode;
pub use fs::{FsEntry, FsKind, FsStat, WatchEvent};
pub use handshake::{
    negotiate_capabilities, negotiate_protocol, Capabilities, Capability, NegotiationError,
};
pub use search::SearchHit;

use serde::{Deserialize, Serialize};

/// One `KEY=value` environment assignment for a spawned process.
///
/// Order is preserved on the wire; a repeated key's last value wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvEntry {
    /// Variable name.
    pub key: String,
    /// Variable value.
    pub value: String,
}

/// Which output stream an [`Response::Output`] chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Client-to-daemon messages. See the module docs for id and streaming
/// semantics; per-variant docs spell out the expected response stream.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::Request;
/// let req = Request::Exec {
///     id: 7,
///     program: "cargo".into(),
///     args: vec!["build".into()],
///     cwd: None,
///     env: vec![],
///     stdin: None,
///     timeout_ms: None,
/// };
/// assert_eq!(req.id(), 7);
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Opens a session; must be the first message on a connection.
    ///
    /// Answered by [`Response::Pong`] on success, or a terminal
    /// [`Response::Error`] with [`ErrorCode::UnsupportedProtocol`] when
    /// [`negotiate_protocol`] rejects the client's major.
    Hello {
        /// Request id correlating the `Pong`.
        id: u64,
        /// Client's protocol major (see [`crate::PROTOCOL_VERSION`]).
        protocol: u32,
        /// Client implementation version string, for logging/diagnostics.
        version: String,
        /// Features the client can use this session.
        capabilities: Capabilities,
        /// Optional shared-secret daemon token, checked by a daemon
        /// started with `--require-token` before any capability is
        /// granted (see `kestrel-remote`'s `--help`). Additive in
        /// protocol v1/v2: older daemons ignore the unknown field and
        /// older clients simply never send it; a token-requiring
        /// daemon refuses a Hello without the field (or with a wrong
        /// token) with `Forbidden` and closes the session. The token
        /// is a bearer secret, not encryption — over a plaintext
        /// carrier it crosses the wire readable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth_token: Option<String>,
    },
    /// Runs a command, streaming [`Response::Output`] chunks.
    ///
    /// Terminated by [`Response::Exit`] with the process exit code, or
    /// [`Response::Error`] if the process could not be started/finished,
    /// was cancelled, or exceeded `timeout_ms`
    /// ([`ErrorCode::Timeout`]).
    Exec {
        /// Request id; echoed by every response for this execution.
        id: u64,
        /// Program to run (name or path), resolved by the daemon.
        program: String,
        /// Arguments, excluding the program name.
        args: Vec<String>,
        /// Working directory; `None` means the daemon's project root.
        cwd: Option<String>,
        /// Extra environment assignments layered on the daemon's environment.
        #[serde(default)]
        env: Vec<EnvEntry>,
        /// Complete stdin payload: the daemon writes it to the child's
        /// stdin and then closes the pipe (EOF). `None` leaves stdin at
        /// EOF immediately. This is how puzzle input reaches a remote
        /// Advent of Code solution. Additive in protocol v1: older
        /// daemons ignore unknown fields (input then reads as EOF).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdin: Option<String>,
        /// Wall-clock deadline in milliseconds from spawn. On expiry
        /// the daemon terminates the child and ends the stream with
        /// `Error { code: timeout }`. `None` means no deadline (the
        /// client can still `Cancel`). Additive in protocol v1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Aborts an in-flight operation.
    ///
    /// Answered by [`Response::Ack`] carrying this message's own `id`; the
    /// targeted operation ends with [`Response::Error`] code
    /// [`ErrorCode::Cancelled`] (unless it already finished, in which case
    /// its own terminal message stands). Cancelling an unknown or finished
    /// id is not an error.
    Cancel {
        /// This message's own request id, echoed by the `Ack`.
        id: u64,
        /// Id of the operation to abort.
        target: u64,
    },
    /// Opens an interactive terminal session on the daemon.
    ///
    /// Answered by [`Response::PtyOpened`], then [`Response::PtyOutput`]
    /// chunks until [`Response::Exit`] (shell/command exit) or
    /// [`Response::Error`]. `id` becomes the session id for
    /// `PtyInput`/`PtyResize`/`PtyClose`.
    PtyOpen {
        /// Session id for the new terminal.
        id: u64,
        /// Command to run in the terminal; `None` runs the user's shell.
        command: Option<String>,
        /// Arguments for `command`.
        args: Vec<String>,
        /// Working directory; `None` means the daemon's project root.
        cwd: Option<String>,
        /// Extra environment assignments.
        #[serde(default)]
        env: Vec<EnvEntry>,
        /// Initial terminal width in columns; must be 1 or more.
        cols: u16,
        /// Initial terminal height in rows; must be 1 or more.
        rows: u16,
    },
    /// Writes input bytes to a PTY session. No direct reply.
    PtyInput {
        /// PTY session id (the `PtyOpen` id).
        id: u64,
        /// Input text, exactly as typed/pasted.
        data: String,
    },
    /// Resizes a PTY session. No direct reply.
    PtyResize {
        /// PTY session id (the `PtyOpen` id).
        id: u64,
        /// New width in columns; must be 1 or more.
        cols: u16,
        /// New height in rows; must be 1 or more.
        rows: u16,
    },
    /// Asks a PTY session to terminate; the stream ends with `Exit`.
    PtyClose {
        /// PTY session id (the `PtyOpen` id).
        id: u64,
    },
    /// Spawns a language server and pipes its stdio through the session.
    ///
    /// Answered by [`Response::LspSpawned`], then [`Response::LspData`]
    /// chunks carrying the server's stdout (complete LSP-over-stdio bytes,
    /// framing included) until [`Response::Exit`] or [`Response::Error`].
    LspSpawn {
        /// Session id for the language server process.
        id: u64,
        /// Server program (name or path).
        program: String,
        /// Arguments, excluding the program name.
        args: Vec<String>,
        /// Working directory; `None` means the daemon's project root.
        cwd: Option<String>,
        /// Extra environment assignments.
        #[serde(default)]
        env: Vec<EnvEntry>,
    },
    /// Writes bytes to a language server's stdin. No direct reply.
    LspData {
        /// LSP session id (the `LspSpawn` id).
        id: u64,
        /// Raw bytes for the server process's stdin.
        data: String,
    },
    /// Asks a language server session to terminate; stream ends with `Exit`.
    LspClose {
        /// LSP session id (the `LspSpawn` id).
        id: u64,
    },
    /// Reads a remote text file, optionally from an offset.
    ///
    /// Answered by exactly one [`Response::FsReadResult`].
    FsRead {
        /// Request id echoed by the result.
        id: u64,
        /// Path to read.
        path: String,
        /// Byte offset to start from; `None` reads from the start.
        #[serde(default)]
        offset: Option<u64>,
        /// Maximum bytes to return; `None` reads to end of file.
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    /// Writes a remote text file, creating or truncating it.
    ///
    /// Answered by [`Response::Ack`] on success. With `atomic`, the daemon
    /// writes a sibling temp file and renames it over the target.
    FsWrite {
        /// Request id echoed by the `Ack`.
        id: u64,
        /// Path to write.
        path: String,
        /// Full new contents (the file is replaced, not appended).
        data: String,
        /// Replace the file atomically (temp file + rename) when true.
        #[serde(default)]
        atomic: bool,
    },
    /// Lists one directory (not recursive).
    ///
    /// Answered by exactly one [`Response::FsListResult`].
    FsList {
        /// Request id echoed by the result.
        id: u64,
        /// Directory to list.
        path: String,
        /// Include dotfiles when true.
        #[serde(default)]
        include_hidden: bool,
    },
    /// Stats one path without following symlinks.
    ///
    /// Answered by exactly one [`Response::FsStatResult`].
    FsStat {
        /// Request id echoed by the result.
        id: u64,
        /// Path to stat.
        path: String,
    },
    /// Subscribes to changes under a path.
    ///
    /// Streams [`Response::FsWatchEvent`] until the client cancels (via
    /// `Cancel`) or the daemon fails, ending with `Exit`/`Error`.
    FsWatch {
        /// Subscription id; echoed by every event.
        id: u64,
        /// Path (file or directory) to watch.
        path: String,
        /// Watch descendants too when true.
        #[serde(default)]
        recursive: bool,
    },
    /// Protocol v2: duplicates a regular file on the host, without
    /// shipping its bytes to the client (the AoC "new day" template
    /// copy: yesterday's solution becomes today's starting point
    /// server-side). Answered by [`Response::Ack`] on success.
    ///
    /// The source must be an existing regular file (a symlink source is
    /// followed and its target's bytes copied); directories are
    /// refused — use `FsRename` to move a tree. The destination's
    /// parent must already exist (no implicit directories; create them
    /// with `FsCreateDir` first). With `overwrite: false` an existing
    /// destination fails with [`ErrorCode::AlreadyExists`]; with
    /// `true` an existing regular file is replaced. Copying is
    /// byte-exact (binary-safe, unlike the text-only `FsRead`/`FsWrite`
    /// payloads). Requires negotiated protocol ≥ 2 and
    /// [`Capability::FsMutate`].
    FsCopy {
        /// Request id echoed by the `Ack`.
        id: u64,
        /// Existing regular-file path to duplicate.
        path: String,
        /// New path for the copy.
        #[serde(default)]
        to: String,
        /// Replace an existing destination file when true.
        #[serde(default)]
        overwrite: bool,
    },
    /// Protocol v2: moves `path` to `to` on the host (files and
    /// directories). Answered by [`Response::Ack`] on success.
    ///
    /// Both parents must already exist. With `overwrite: false` any
    /// existing destination fails with [`ErrorCode::AlreadyExists`].
    /// With `overwrite: true` the daemon follows the usual rename
    /// rules: a file replaces a file, a directory replaces an *empty*
    /// directory, and kind mismatches (file onto a directory,
    /// directory onto a file, directory onto a non-empty directory)
    /// fail. Moving a directory into itself fails. Requires negotiated
    /// protocol ≥ 2 and [`Capability::FsMutate`].
    FsRename {
        /// Request id echoed by the `Ack`.
        id: u64,
        /// Existing path to move.
        path: String,
        /// Destination path.
        #[serde(default)]
        to: String,
        /// Replace an existing destination (subject to the kind rules
        /// above) when true.
        #[serde(default)]
        overwrite: bool,
    },
    /// Protocol v2: creates a directory on the host. Answered by
    /// [`Response::Ack`] on success.
    ///
    /// With `all: false` this is a single `mkdir`: the parent must
    /// exist and the path must not (an existing path fails with
    /// [`ErrorCode::AlreadyExists`]). With `all: true` it is
    /// `mkdir -p`: missing parents are created and an already-existing
    /// directory is success. Requires negotiated protocol ≥ 2 and
    /// [`Capability::FsMutate`].
    FsCreateDir {
        /// Request id echoed by the `Ack`.
        id: u64,
        /// Directory to create.
        path: String,
        /// Create missing parents too (`mkdir -p`) when true.
        #[serde(default)]
        all: bool,
    },
    /// Protocol v2: removes one file, symlink, or *empty* directory on
    /// the host. Answered by [`Response::Ack`] on success. A non-empty
    /// directory fails (remove its contents first). Requires negotiated
    /// protocol ≥ 2 and [`Capability::FsMutate`].
    FsRemove {
        /// Request id echoed by the `Ack`.
        id: u64,
        /// Path to remove.
        path: String,
    },
    /// Runs a host-side text search under `root`.
    ///
    /// Streams [`Response::SearchResult`] hits until `Exit` (code 0; hit
    /// count is not reported) or `Error`. `regex: false` is a literal
    /// substring match.
    Search {
        /// Request id echoed by every hit.
        id: u64,
        /// Directory (or file) to search under.
        root: String,
        /// Literal text or regular expression, per `regex`.
        pattern: String,
        /// Treat `pattern` as a regular expression when true.
        #[serde(default)]
        regex: bool,
        /// Match case-sensitively when true.
        #[serde(default)]
        case_sensitive: bool,
        /// Optional glob filter on file names/paths.
        #[serde(default)]
        glob: Option<String>,
        /// Stop after this many hits; `None` means unbounded.
        #[serde(default)]
        max_results: Option<usize>,
    },
}

impl Request {
    /// The correlation id responses to this message will carry.
    ///
    /// For `Cancel` this is its own id (the `Ack` id), not `target`.
    pub fn id(&self) -> u64 {
        match self {
            Request::Hello { id, .. }
            | Request::Exec { id, .. }
            | Request::Cancel { id, .. }
            | Request::PtyOpen { id, .. }
            | Request::PtyInput { id, .. }
            | Request::PtyResize { id, .. }
            | Request::PtyClose { id }
            | Request::LspSpawn { id, .. }
            | Request::LspData { id, .. }
            | Request::LspClose { id }
            | Request::FsRead { id, .. }
            | Request::FsWrite { id, .. }
            | Request::FsList { id, .. }
            | Request::FsStat { id, .. }
            | Request::FsWatch { id, .. }
            | Request::FsCopy { id, .. }
            | Request::FsRename { id, .. }
            | Request::FsCreateDir { id, .. }
            | Request::FsRemove { id, .. }
            | Request::Search { id, .. } => *id,
        }
    }

    /// The lowest negotiated protocol major that may carry this
    /// request. Everything is protocol 1 except the v2
    /// filesystem-mutation operations (`FsCopy`, `FsRename`,
    /// `FsCreateDir`, `FsRemove`), which return 2: a daemon must
    /// refuse them on a session negotiated below that major (a
    /// v1-negotiated client must never be served — or sent — frames
    /// its decoder cannot read; see the crate docs). Paired with
    /// [`Request::required_capability`]: the v2 operations need
    /// negotiated protocol ≥ 2 *and* [`Capability::FsMutate`].
    pub fn minimum_protocol(&self) -> u32 {
        match self {
            Request::FsCopy { .. }
            | Request::FsRename { .. }
            | Request::FsCreateDir { .. }
            | Request::FsRemove { .. } => 2,
            _ => 1,
        }
    }

    /// The capability a daemon must have negotiated to accept this request,
    /// or `None` for `Hello`/`Cancel`, which are always available.
    pub fn required_capability(&self) -> Option<Capability> {
        match self {
            Request::Hello { .. } | Request::Cancel { .. } => None,
            Request::Exec { .. } => Some(Capability::Exec),
            Request::PtyOpen { .. }
            | Request::PtyInput { .. }
            | Request::PtyResize { .. }
            | Request::PtyClose { .. } => Some(Capability::Pty),
            Request::LspSpawn { .. } | Request::LspData { .. } | Request::LspClose { .. } => {
                Some(Capability::Lsp)
            }
            Request::FsRead { .. } | Request::FsList { .. } | Request::FsStat { .. } => {
                Some(Capability::FsRead)
            }
            Request::FsWrite { .. } => Some(Capability::FsWrite),
            Request::FsWatch { .. } => Some(Capability::FsWatch),
            Request::FsCopy { .. }
            | Request::FsRename { .. }
            | Request::FsCreateDir { .. }
            | Request::FsRemove { .. } => Some(Capability::FsMutate),
            Request::Search { .. } => Some(Capability::Search),
        }
    }
}

/// Daemon-to-client messages. Streamed responses repeat the originating
/// request's id and terminate with exactly one [`Response::Exit`] or
/// [`Response::Error`] for that id; unary requests get exactly one terminal
/// reply. [`Response::is_terminal`] encodes the distinction.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{Response, Stream};
/// let chunk = Response::Output { id: 7, stream: Stream::Stdout, data: "hi\n".into() };
/// let done = Response::Exit { id: 7, code: 0 };
/// assert!(!chunk.is_terminal() && done.is_terminal());
/// assert_eq!(chunk.id(), done.id());
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Handshake accepted; `protocol` is the negotiated major and
    /// `capabilities` the negotiated (intersection) set for the session.
    Pong {
        /// Id of the `Hello` being answered.
        id: u64,
        /// Negotiated protocol major.
        protocol: u32,
        /// Daemon implementation version string.
        version: String,
        /// Capabilities enabled for this session.
        #[serde(default)]
        capabilities: Capabilities,
    },
    /// Terminal success for `FsWrite`, the protocol-v2 filesystem
    /// mutations (`FsCopy`/`FsRename`/`FsCreateDir`/`FsRemove`), and
    /// `Cancel`.
    Ack {
        /// Id of the completed request.
        id: u64,
    },
    /// One chunk of an `Exec` process's output.
    Output {
        /// Id of the `Exec` request.
        id: u64,
        /// Which stream produced the chunk.
        stream: Stream,
        /// Chunk text (not line-buffered; may split lines arbitrarily).
        data: String,
    },
    /// Terminal message for streamed operations: the process/session ended
    /// with this exit code.
    Exit {
        /// Id of the originating request/session.
        id: u64,
        /// Process exit code (0 = success by convention). A process
        /// terminated by a signal reports the shell convention
        /// `128 + signo` (e.g. 137 for SIGKILL).
        code: i32,
    },
    /// Terminal failure for any request.
    Error {
        /// Id of the originating request/session.
        id: u64,
        /// Machine-readable failure reason.
        #[serde(default)]
        code: ErrorCode,
        /// Human-readable detail for logs/UI.
        message: String,
    },
    /// A PTY session has started; output follows.
    PtyOpened {
        /// PTY session id.
        id: u64,
    },
    /// One chunk of PTY output.
    PtyOutput {
        /// PTY session id.
        id: u64,
        /// Output text.
        data: String,
    },
    /// A language server process has started; its stdout follows as data.
    LspSpawned {
        /// LSP session id.
        id: u64,
    },
    /// Bytes from a language server's stdout.
    LspData {
        /// LSP session id.
        id: u64,
        /// Raw stdout bytes from the server process.
        data: String,
    },
    /// Terminal answer to `FsRead`.
    FsReadResult {
        /// Id of the `FsRead` request.
        id: u64,
        /// Path that was read.
        path: String,
        /// File contents (or the requested slice of them).
        data: String,
        /// True when the read reached end of file (not cut by `max_bytes`).
        eof: bool,
    },
    /// Terminal answer to `FsList`.
    FsListResult {
        /// Id of the `FsList` request.
        id: u64,
        /// Directory that was listed.
        path: String,
        /// Entries in the directory (order unspecified).
        entries: Vec<FsEntry>,
    },
    /// Terminal answer to `FsStat`.
    FsStatResult {
        /// Id of the `FsStat` request.
        id: u64,
        /// Metadata for the statted path.
        stat: FsStat,
    },
    /// One change from an `FsWatch` subscription.
    FsWatchEvent {
        /// Subscription id.
        id: u64,
        /// What changed.
        event: WatchEvent,
    },
    /// One hit from a `Search` request.
    SearchResult {
        /// Id of the `Search` request.
        id: u64,
        /// The matching line.
        hit: SearchHit,
    },
}

impl Response {
    /// The id of the request/session this message belongs to.
    pub fn id(&self) -> u64 {
        match self {
            Response::Pong { id, .. }
            | Response::Ack { id, .. }
            | Response::Output { id, .. }
            | Response::Exit { id, .. }
            | Response::Error { id, .. }
            | Response::PtyOpened { id, .. }
            | Response::PtyOutput { id, .. }
            | Response::LspSpawned { id, .. }
            | Response::LspData { id, .. }
            | Response::FsReadResult { id, .. }
            | Response::FsListResult { id, .. }
            | Response::FsStatResult { id, .. }
            | Response::FsWatchEvent { id, .. }
            | Response::SearchResult { id, .. } => *id,
        }
    }

    /// Whether this message is the last one for its request id.
    ///
    /// `Exit`/`Error` terminate any stream; `Pong`, `Ack` and the `Fs*Result`
    /// messages terminate their unary requests. Chunk/event messages and the
    /// `PtyOpened`/`LspSpawned` handshake replies are not terminal: more
    /// messages for the same id follow.
    pub fn is_terminal(&self) -> bool {
        match self {
            Response::Exit { .. } | Response::Error { .. } => true,
            Response::Pong { .. }
            | Response::Ack { .. }
            | Response::FsReadResult { .. }
            | Response::FsListResult { .. }
            | Response::FsStatResult { .. } => true,
            Response::Output { .. }
            | Response::PtyOpened { .. }
            | Response::PtyOutput { .. }
            | Response::LspSpawned { .. }
            | Response::LspData { .. }
            | Response::FsWatchEvent { .. }
            | Response::SearchResult { .. } => false,
        }
    }
}
