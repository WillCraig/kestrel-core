//! PTY sessions for the daemon: interactive terminals on the host streamed
//! to the client as protocol v1 `PtyOpened` / `PtyOutput` / `Exit` frames.
//!
//! A session runs one child process attached to a pseudo-terminal
//! ([portable-pty], MIT). [`PtyManager`] multiplexes any number of sessions
//! onto the daemon's response channel: every session reports
//! [`Response::PtyOpened`] (or a terminal [`Response::Error`] when it cannot
//! start), then [`Response::PtyOutput`] chunks, then exactly one terminal
//! frame — [`Response::Exit`] with the child's exit code, or
//! [`Response::Error`] with [`ErrorCode::Cancelled`] when the client
//! cancelled the session via `Cancel`.
//!
//! [portable-pty]: https://crates.io/crates/portable-pty
//!
//! # Exit codes
//!
//! `Exit.code` is the child's exit code. A child killed by a signal reports
//! the shell convention `128 + signo` (protocol v1's `Exit` carries no
//! signal field), matching the daemon's `Exec` reporting. portable-pty
//! exposes signals by name only, so the name is mapped by
//! [`signal_number`] (description and `SIG…` forms for the POSIX-stable
//! signals 1–15, plus portable-pty's numeric `"Signal {n}"` fallback,
//! whose number is the child's real signo); an unrecognised name falls
//! back to portable-pty's own exit code (1 for signalled children).
//!
//! # Backpressure and batching
//!
//! Output flows child → kernel PTY buffer → reader thread → batcher thread
//! → the manager's bounded response channel → the daemon's wire writer.
//! Every hop after the kernel buffer is a bounded `sync_channel`, so a
//! slow client stalls the batcher, which stalls the reader, which lets the
//! kernel buffer fill until the child itself blocks on write — memory use
//! stays bounded no matter how much the child produces, and one flooding
//! session cannot unboundedly consume daemon memory. The batcher coalesces
//! raw reads into frames of up to [`PtyConfig::batch_max_bytes`] bytes,
//! waiting at most [`PtyConfig::batch_window`] for a partial batch to fill,
//! so interactive echo stays immediate while bulk output is not shipped as
//! one frame per read.
//!
//! The manager's response channel must be drained by another thread (the
//! daemon's wire writer does this); sends block while the bounded channel
//! is full and report failure only once the receiver is dropped.
//!
//! Input flows the other way through a bounded per-session queue drained
//! by a writer thread. Protocol v1 has no input-credit message, so
//! [`PtyManager::input`] fails fast with [`PtyError::InputQueueFull`]
//! instead of blocking the daemon's control loop; the daemon drops that
//! chunk (keystrokes and ordinary pastes never approach the default
//! 64-frame queue — the writer drains into the kernel line buffer as fast
//! as the child reads).
//!
//! # Termination
//!
//! [`PtyManager::close`] (wire `PtyClose`) and
//! [`PtyManager::shutdown`] (the client went away) ask the session's waiter
//! thread to terminate the child — SIGHUP first with a grace period, then
//! SIGKILL, per portable-pty's `kill` — and the stream still ends with its
//! terminal `Exit` frame. [`PtyManager::cancel`] (wire `Cancel`) does the
//! same but ends the stream with `ErrorCode::Cancelled`. Dropping the
//! manager shuts every session down.
//!
//! A grandchild that inherits the PTY slave after the session leader exits
//! can keep the master readable past the leader's exit; the terminal frame
//! then waits for that grandchild to close the slave or produce EOF, the
//! same caveat as `std::process::Command::output` pipes.
//!
//! Root restriction (issue #102): a manager built with
//! [`PtyManager::with_config_and_roots`] resolves every session cwd
//! through the [`RootSet`](crate::roots::RootSet); a cwd outside every
//! root fails the open with [`PtyError::Forbidden`] before any PTY is
//! allocated. Like `Exec`, containment is not a sandbox — the session
//! program itself is arbitrary — but it stops a misrouted client from
//! opening a terminal in an unconfigured directory.
//!
//! # Example
//!
//! ```rust
//! use kestrel_remote::pty::PtyManager;
//! use kestrel_remote_proto::Response;
//! use std::sync::mpsc::sync_channel;
//! use std::time::Duration;
//!
//! #[cfg(unix)]
//! fn main() {
//!     let (tx, rx) = sync_channel(64);
//!     let manager = PtyManager::new(tx);
//!     manager
//!         .open(
//!             1,
//!             Some("/bin/sh"),
//!             &["-c".to_string(), "echo hello-pty".to_string()],
//!             None,
//!             &[],
//!             80,
//!             24,
//!         )
//!         .unwrap();
//!     let mut saw_hello = false;
//!     loop {
//!         match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
//!             Response::PtyOutput { data, .. } => saw_hello |= data.contains("hello-pty"),
//!             Response::Exit { code: 0, .. } => break,
//!             Response::PtyOpened { .. } => {}
//!             other => panic!("unexpected frame: {other:?}"),
//!         }
//!     }
//!     assert!(saw_hello);
//! }
//!
//! #[cfg(not(unix))]
//! fn main() {}
//! ```

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{EnvEntry, ErrorCode, Request, Response};
use portable_pty::{CommandBuilder, MasterPty, PtySize};

use crate::roots::RootSet;

/// Bytes read from the PTY master per syscall (the default
/// [`PtyConfig::reader_chunk_bytes`]).
const DEFAULT_READ_CHUNK: usize = 8 * 1024;
/// Waiter poll interval while a child runs. `try_wait` polling is what lets
/// a waiter that blocks in `wait()` also notice a termination request;
/// 2 ms keeps exit-reporting latency negligible.
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// How long a blocked channel send waits before re-checking whether the
/// receiver has gone away.
const SEND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Why a session is being terminated, as recorded in its kill flag.
/// Ordered so `fetch_max` can upgrade close/shutdown → cancel but never
/// downgrade.
const KILL_NONE: u8 = 0;
/// `PtyClose` or daemon shutdown: terminate the child, still report `Exit`.
const KILL_CLOSE: u8 = 1;
/// Client `Cancel`: terminate the child, report `ErrorCode::Cancelled`.
const KILL_CANCEL: u8 = 2;

/// Incremental UTF-8 decoder for PTY output, which may contain arbitrary
/// bytes and may split a multi-byte character across reads.
///
/// The concatenation of every [`push`](LossyUtf8Decoder::push) result plus
/// [`finish`](LossyUtf8Decoder::finish) equals
/// `String::from_utf8_lossy(whole_input)`: valid text passes through,
/// invalid sequences become U+FFFD, and an incomplete trailing sequence is
/// held until the next chunk (or flushed as U+FFFD at end of input).
#[derive(Debug, Default)]
pub struct LossyUtf8Decoder {
    /// Bytes of an incomplete multi-byte sequence at the end of the input
    /// seen so far. Always a strict prefix of some valid character.
    pending: Vec<u8>,
}

impl LossyUtf8Decoder {
    /// Creates an empty decoder. See the [type](LossyUtf8Decoder) docs for
    /// the decoding guarantees.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes the next chunk of bytes. Returns an empty string when the
    /// chunk only extends (so far) the pending incomplete sequence.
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
                        // Definitely-invalid sequence: emit one replacement
                        // char and resume after it, like `from_utf8_lossy`.
                        Some(len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid_up_to + len..];
                        }
                        // Input ends inside a multi-byte character: carry
                        // the bytes over to the next chunk.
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

    /// Flushes any pending incomplete sequence at end of input. A truncated
    /// character becomes U+FFFD, matching `String::from_utf8_lossy`.
    pub fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned()
    }
}

/// Coalesces raw PTY output bytes into `PtyOutput` frame texts of at most
/// roughly [`max_bytes`](OutputBatcher::max_bytes) bytes (a single push may
/// overshoot by less than the pushed chunk), decoding UTF-8 with a
/// [`LossyUtf8Decoder`] so characters split across a batch boundary are
/// held for the next batch instead of being mangled.
///
/// Concatenating every returned `String` plus [`finish`](OutputBatcher::finish)
/// equals `String::from_utf8_lossy(all_pushed_bytes)` for any push/flush
/// interleaving.
#[derive(Debug)]
pub struct OutputBatcher {
    decoder: LossyUtf8Decoder,
    buf: Vec<u8>,
    max_bytes: usize,
}

impl OutputBatcher {
    /// Creates a batcher flushing at `max_bytes` raw bytes (clamped to at
    /// least 1 so a zero config cannot spin).
    pub fn new(max_bytes: usize) -> Self {
        Self {
            decoder: LossyUtf8Decoder::new(),
            buf: Vec::new(),
            max_bytes: max_bytes.max(1),
        }
    }

    /// The raw-byte threshold at which [`push`](OutputBatcher::push)
    /// flushes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Raw bytes buffered but not yet decoded into a frame.
    pub fn pending_bytes(&self) -> usize {
        self.buf.len()
    }

    /// Appends `chunk`, returning a frame's text when the batch reaches
    /// [`max_bytes`](OutputBatcher::max_bytes). Returns `None` while the
    /// batch is still filling, or when the flushed bytes so far decode to
    /// nothing (a split character held by the decoder).
    pub fn push(&mut self, chunk: &[u8]) -> Option<String> {
        self.buf.extend_from_slice(chunk);
        if self.buf.len() >= self.max_bytes {
            self.flush()
        } else {
            None
        }
    }

    /// Decodes and returns whatever is buffered now (`None` when empty or
    /// when the bytes form only a split character so far).
    pub fn flush(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        let text = self.decoder.push(&std::mem::take(&mut self.buf));
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }

    /// Flushes the last partial batch and the decoder's held bytes.
    /// Returns `None` when nothing remains to report.
    pub fn finish(&mut self) -> Option<String> {
        let mut out = self.flush().unwrap_or_default();
        out.push_str(&self.decoder.finish());
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

/// Why a PTY operation failed. [`error_code`](PtyError::error_code) maps
/// each variant onto the wire `ErrorCode` used in terminal `Error` frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyError {
    /// Terminal width or height was zero; both must be at least 1.
    InvalidSize {
        /// The offending width in columns.
        cols: u16,
        /// The offending height in rows.
        rows: u16,
    },
    /// A session with this id is already in flight.
    DuplicateId(u64),
    /// The manager already runs [`PtyConfig::max_sessions`] sessions.
    TooManySessions {
        /// The configured maximum that was hit.
        max: usize,
    },
    /// No live session has this id (unknown, already terminated, or still
    /// opening).
    NotFound(u64),
    /// The session's bounded input queue is full; the chunk was not queued.
    InputQueueFull(u64),
    /// Allocating the PTY or spawning its child failed.
    SpawnFailed(String),
    /// Resizing the PTY failed.
    ResizeFailed(String),
    /// The requested cwd resolves outside every daemon root (the
    /// [`RootSet`] restriction, issue #102); nothing was spawned. The
    /// payload is the [`ForbiddenPath`](crate::roots::ForbiddenPath)
    /// diagnostic.
    Forbidden(String),
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PtyError::InvalidSize { cols, rows } => {
                write!(
                    f,
                    "invalid terminal size {cols}x{rows}: both must be at least 1"
                )
            }
            PtyError::DuplicateId(id) => write!(f, "pty session id {id} is already running"),
            PtyError::TooManySessions { max } => {
                write!(f, "too many pty sessions (max {max})")
            }
            PtyError::NotFound(id) => write!(f, "no pty session with id {id}"),
            PtyError::InputQueueFull(id) => {
                write!(f, "pty session {id} input queue is full")
            }
            PtyError::SpawnFailed(message) => write!(f, "failed to start pty session: {message}"),
            PtyError::ResizeFailed(message) => write!(f, "failed to resize pty: {message}"),
            PtyError::Forbidden(message) => write!(f, "forbidden: {message}"),
        }
    }
}

impl std::error::Error for PtyError {}

impl PtyError {
    /// The wire [`ErrorCode`] a daemon reports for this failure.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            PtyError::InvalidSize { .. } | PtyError::DuplicateId(_) => ErrorCode::InvalidInput,
            PtyError::NotFound(_) => ErrorCode::NotFound,
            PtyError::SpawnFailed(_) | PtyError::ResizeFailed(_) => ErrorCode::Io,
            PtyError::Forbidden(_) => ErrorCode::Forbidden,
            // No wire code fits resource exhaustion or a full input queue;
            // both are daemon-side conditions, reported as Internal.
            PtyError::TooManySessions { .. } | PtyError::InputQueueFull(_) => ErrorCode::Internal,
        }
    }

    /// The terminal [`Response::Error`] frame carrying this failure for
    /// session `id`.
    pub fn to_response(&self, id: u64) -> Response {
        Response::Error {
            id,
            code: self.error_code(),
            message: self.to_string(),
        }
    }
}

/// Validates a terminal size from the wire: both dimensions must be at
/// least 1 (a zero winsize would make the child's terminal unusable).
///
/// # Example
///
/// ```
/// use kestrel_remote::pty::validate_size;
/// assert!(validate_size(80, 24).is_ok());
/// assert!(validate_size(0, 24).is_err());
/// ```
pub fn validate_size(cols: u16, rows: u16) -> Result<(), PtyError> {
    if cols == 0 || rows == 0 {
        Err(PtyError::InvalidSize { cols, rows })
    } else {
        Ok(())
    }
}

/// The POSIX signal number for a signal *name* as reported by
/// portable-pty, or `None` when the name is not recognised.
///
/// portable-pty derives the name with `strsignal`, whose spelling varies
/// by platform (including composite forms like `"SIGHUP: Hangup"`), so
/// matching is by case-insensitive substring on the canonical `SIG…`
/// name or the description keyword, plus portable-pty's own
/// `"Signal {n}"` fallback when `strsignal` returns null (the number
/// there is the child's real signo, so it is trusted verbatim). The
/// name forms are limited to signals 1–15, whose numbers agree on
/// Linux and macOS — e.g. SIGUSR1 is 10 on Linux but 30 on macOS, so
/// its *name* forms stay deliberately unmapped (the numeric
/// `"Signal 30"` form still works).
pub fn signal_number(name: &str) -> Option<i32> {
    if let Some(rest) = name.strip_prefix("Signal ") {
        return rest
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|n| (1..=64).contains(n));
    }
    // Spellings vary by platform and are sometimes composite
    // ("SIGHUP: Hangup", "Hangup (SIGHUP)", ...), so match canonical
    // SIG... tokens and description keywords as case-insensitive
    // substrings. The stable 1-15 set has no substring collisions
    // between distinct signals.
    let upper = name.to_ascii_uppercase();
    const CANONICAL: [(&str, i32); 14] = [
        ("SIGHUP", 1),
        ("SIGINT", 2),
        ("SIGQUIT", 3),
        ("SIGILL", 4),
        ("SIGTRAP", 5),
        ("SIGABRT", 6),
        ("SIGIOT", 6),
        ("SIGBUS", 7),
        ("SIGFPE", 8),
        ("SIGKILL", 9),
        ("SIGSEGV", 11),
        ("SIGPIPE", 13),
        ("SIGALRM", 14),
        ("SIGTERM", 15),
    ];
    for (token, number) in CANONICAL {
        if upper.contains(token) {
            return Some(number);
        }
    }
    const DESCRIPTION: [(&str, i32); 13] = [
        ("HANGUP", 1),
        ("INTERRUPT", 2),
        ("QUIT", 3),
        ("ILLEGAL", 4),
        ("TRAP", 5),
        ("ABORT", 6),
        ("BUS ERROR", 7),
        ("FLOATING", 8),
        ("KILLED", 9),
        ("SEGMENTATION", 11),
        ("BROKEN PIPE", 13),
        ("ALARM", 14),
        ("TERMINATED", 15),
    ];
    for (token, number) in DESCRIPTION {
        if upper.contains(token) {
            return Some(number);
        }
    }
    None
}

/// Maps a portable-pty child status onto the wire `Exit.code`: the exit
/// code normally, or `128 + signo` for a signal-killed child (see the
/// module docs).
pub fn exit_code_for_status(status: &portable_pty::ExitStatus) -> i32 {
    #[cfg(test)]
    eprintln!(
        "exit_code_for_status: signal={:?} exit_code={}",
        status.signal(),
        status.exit_code()
    );
    match status.signal() {
        None => i32::try_from(status.exit_code()).unwrap_or(-1),
        Some(name) => match signal_number(name) {
            Some(signo) => 128 + signo,
            None => i32::try_from(status.exit_code()).unwrap_or(-1),
        },
    }
}

/// Resolves the program a session runs: the explicit `command` when given,
/// otherwise the user's shell — `SHELL` from the request's `env` entries
/// (last wins, matching how the daemon layers them) when non-empty, else
/// the daemon's own `SHELL`, else `/bin/sh`.
fn resolve_program(command: Option<&str>, env: &[EnvEntry]) -> String {
    if let Some(command) = command {
        return command.to_string();
    }
    let from_request = env
        .iter()
        .rev()
        .find(|entry| entry.key == "SHELL" && !entry.value.is_empty())
        .map(|entry| entry.value.clone());
    from_request
        .or_else(|| {
            std::env::var("SHELL")
                .ok()
                .filter(|shell| !shell.is_empty())
        })
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// Builds the [`CommandBuilder`] for a session: resolved program and args,
/// working directory, then the request's `env` layered over the inherited
/// environment, and finally `TERM=xterm-256color` when neither the
/// inherited nor the request environment sets `TERM` (a PTY session with
/// no TERM gets silently degraded behaviour from most programs).
///
/// The builder captures the daemon's environment at construction, exactly
/// like `std::process::Command` inherits it.
pub fn build_command(
    command: Option<&str>,
    args: &[String],
    cwd: Option<&str>,
    env: &[EnvEntry],
) -> CommandBuilder {
    let mut builder = CommandBuilder::new(resolve_program(command, env));
    builder.args(args.iter());
    if let Some(cwd) = cwd {
        builder.cwd(cwd);
    }
    for entry in env {
        builder.env(&entry.key, &entry.value);
    }
    if builder.get_env("TERM").is_none() {
        builder.env("TERM", "xterm-256color");
    }
    builder
}

/// Tunables for a [`PtyManager`]: session cap, output batching and the
/// bounded queues that make backpressure real. Zero capacities are clamped
/// to 1 by [`PtyManager::with_config`]; a zero `batch_window` disables the
/// coalescing wait (batches flush as soon as queued reads are drained).
#[derive(Debug, Clone)]
pub struct PtyConfig {
    /// Maximum simultaneous sessions; further opens fail with
    /// [`PtyError::TooManySessions`].
    pub max_sessions: usize,
    /// Raw output bytes at which the batcher flushes a `PtyOutput` frame.
    pub batch_max_bytes: usize,
    /// How long the batcher may wait for more reads to fill a partial
    /// batch before flushing it anyway. Bounds the added echo latency.
    pub batch_window: Duration,
    /// Bytes per PTY-master read syscall.
    pub reader_chunk_bytes: usize,
    /// Reader→batcher queue, in read chunks. When full the reader thread
    /// blocks, propagating backpressure to the kernel PTY buffer.
    pub reader_queue_capacity: usize,
    /// Per-session input queue, in `PtyInput` frames. When full,
    /// [`PtyManager::input`] returns [`PtyError::InputQueueFull`].
    pub input_queue_capacity: usize,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            max_sessions: 32,
            batch_max_bytes: 16 * 1024,
            batch_window: Duration::from_millis(2),
            reader_chunk_bytes: DEFAULT_READ_CHUNK,
            reader_queue_capacity: 32,
            input_queue_capacity: 64,
        }
    }
}

impl PtyConfig {
    /// Clamps every capacity to at least 1 (a zero-capacity sync_channel
    /// is a rendezvous channel, which would deadlock the reader/batcher
    /// split and starve the writer queue semantics).
    fn sanitized(mut self) -> Self {
        self.max_sessions = self.max_sessions.max(1);
        self.batch_max_bytes = self.batch_max_bytes.max(1);
        self.reader_chunk_bytes = self.reader_chunk_bytes.max(1);
        self.reader_queue_capacity = self.reader_queue_capacity.max(1);
        self.input_queue_capacity = self.input_queue_capacity.max(1);
        self
    }
}

/// Messages feeding one session's batcher thread: raw reads from the
/// reader thread, EOF when the master reaches end-of-file, and the child's
/// exit code from the waiter thread. The batcher emits the terminal frame
/// only after *both* EOF and the exit are known, so every `PtyOutput`
/// precedes it.
enum BatchMsg {
    Data(Vec<u8>),
    Eof,
    Exited(i32),
}

/// Registry entry: a session being spawned (its id and slot are already
/// reserved so concurrent opens cannot double-book it) or a live session.
enum SessionState {
    Opening,
    Live(SessionHandle),
}

/// Handles a caller needs after spawn: signalling termination, resizing
/// the master, and queueing input.
struct SessionHandle {
    kill_flag: Arc<AtomicU8>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    input_tx: SyncSender<String>,
}

/// Owns every PTY session and multiplexes their frames onto one bounded
/// response channel.
///
/// The channel should be bounded (the daemon uses 64 frames) and drained
/// by a dedicated thread; see the module docs for the backpressure
/// contract. All methods are safe to call concurrently; the daemon calls
/// them from its single control thread.
pub struct PtyManager {
    tx: SyncSender<Response>,
    config: PtyConfig,
    /// `None` is unrestricted; `Some` restricts every session cwd to
    /// the daemon roots (see the module docs).
    roots: Option<Arc<RootSet>>,
    sessions: Arc<Mutex<HashMap<u64, SessionState>>>,
}

impl PtyManager {
    /// Creates a manager with the [`default`](PtyConfig::default)
    /// configuration reporting frames on `tx`.
    ///
    /// If the receiving end is dropped, reports are silently discarded and
    /// session threads wind down (children are terminated via the kill
    /// flags — dropping the manager also shuts sessions down).
    pub fn new(tx: SyncSender<Response>) -> Self {
        Self::with_config(tx, PtyConfig::default())
    }

    /// Creates a manager with an explicit `config` (sanitized per
    /// [`PtyConfig::sanitized`]).
    pub fn with_config(tx: SyncSender<Response>, config: PtyConfig) -> Self {
        Self {
            tx,
            config: config.sanitized(),
            roots: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a manager with an explicit `config` that additionally
    /// restricts every session cwd to `roots` (issue #102): a missing
    /// cwd is the first root, a relative cwd resolves against it, and a
    /// cwd outside every root fails the open with
    /// [`PtyError::Forbidden`] without spawning anything.
    pub fn with_config_and_roots(
        tx: SyncSender<Response>,
        config: PtyConfig,
        roots: Arc<RootSet>,
    ) -> Self {
        Self {
            tx,
            config: config.sanitized(),
            roots: Some(roots),
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The roots this manager restricts cwds to, or `None` when
    /// unrestricted.
    #[must_use]
    pub fn roots(&self) -> Option<&RootSet> {
        self.roots.as_deref()
    }

    /// The manager's (sanitized) configuration.
    pub fn config(&self) -> &PtyConfig {
        &self.config
    }

    /// Number of live sessions (spawned, terminal frame not yet sent). A
    /// session still being spawned is not counted.
    pub fn running_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|state| matches!(state, SessionState::Live(_)))
            .count()
    }

    /// Whether a live session with this id exists.
    pub fn contains(&self, id: u64) -> bool {
        matches!(
            self.sessions.lock().unwrap().get(&id),
            Some(SessionState::Live(_))
        )
    }

    /// Opens a session: allocates a PTY of `cols`×`rows`, spawns the
    /// command (the user's shell when `command` is `None`) with `args`,
    /// `cwd` and layered `env`, and starts streaming.
    ///
    /// Outcomes are reported both here and on the response channel:
    /// [`Response::PtyOpened`] followed by output on success, or a
    /// terminal [`Response::Error`] ([`PtyError::error_code`]) when the
    /// size is invalid ([`ErrorCode::InvalidInput`]), the id is already
    /// running ([`ErrorCode::InvalidInput`]), the session cap is hit
    /// ([`ErrorCode::Internal`]), or the PTY/spawn fails
    /// ([`ErrorCode::Io`]). An id may be reused once its terminal frame
    /// has been sent.
    // The parameters mirror the wire `PtyOpen` fields one-to-one (and the
    // shape of `ExecManager::spawn`), so no bundle type earns its keep.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &self,
        id: u64,
        command: Option<&str>,
        args: &[String],
        cwd: Option<&str>,
        env: &[EnvEntry],
        cols: u16,
        rows: u16,
    ) -> Result<(), PtyError> {
        if let Err(err) = validate_size(cols, rows) {
            send_response(&self.tx, err.to_response(id));
            return Err(err);
        }
        // Root restriction before any state is reserved: a forbidden
        // cwd spawns nothing and leaves the id reusable.
        let cwd_string: Option<String> = match &self.roots {
            Some(roots) => match roots.resolve_cwd(cwd) {
                // Roots come from CLI strings and the wire cwd is text,
                // so lossy conversion only ever affects a $HOME with
                // invalid UTF-8 — still a usable directory either way.
                Ok(dir) => Some(dir.to_string_lossy().into_owned()),
                Err(forbidden) => {
                    let err = PtyError::Forbidden(forbidden.to_string());
                    send_response(&self.tx, err.to_response(id));
                    return Err(err);
                }
            },
            None => cwd.map(str::to_string),
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.contains_key(&id) {
                let err = PtyError::DuplicateId(id);
                drop(sessions);
                send_response(&self.tx, err.to_response(id));
                return Err(err);
            }
            if sessions.len() >= self.config.max_sessions {
                let err = PtyError::TooManySessions {
                    max: self.config.max_sessions,
                };
                drop(sessions);
                send_response(&self.tx, err.to_response(id));
                return Err(err);
            }
            sessions.insert(id, SessionState::Opening);
        }
        let torn_down = |manager: &Self, err: PtyError| {
            manager.sessions.lock().unwrap().remove(&id);
            send_response(&manager.tx, err.to_response(id));
            err
        };

        let pty_system = portable_pty::native_pty_system();
        let pair = match pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(pair) => pair,
            Err(err) => {
                return Err(torn_down(
                    self,
                    PtyError::SpawnFailed(format!("openpty failed: {err}")),
                ));
            }
        };
        let portable_pty::PtyPair { master, slave } = pair;
        let builder = build_command(command, args, cwd_string.as_deref(), env);
        let mut child = match slave.spawn_command(builder) {
            Ok(child) => child,
            Err(err) => {
                return Err(torn_down(
                    self,
                    PtyError::SpawnFailed(format!(
                        "failed to start {:?}: {err}",
                        resolve_program(command, env)
                    )),
                ));
            }
        };
        // The slave end must be dropped in the parent, or the master never
        // reaches EOF when the child (and its descendants) exit.
        drop(slave);

        let reader = match master.try_clone_reader() {
            Ok(reader) => reader,
            Err(err) => {
                let _ = child.kill();
                return Err(torn_down(
                    self,
                    PtyError::SpawnFailed(format!("cloning pty reader failed: {err}")),
                ));
            }
        };
        let writer = match master.take_writer() {
            Ok(writer) => writer,
            Err(err) => {
                let _ = child.kill();
                return Err(torn_down(
                    self,
                    PtyError::SpawnFailed(format!("taking pty writer failed: {err}")),
                ));
            }
        };
        let kill_flag = Arc::new(AtomicU8::new(KILL_NONE));
        let (batch_tx, batch_rx) = sync_channel(self.config.reader_queue_capacity);
        let (input_tx, input_rx) = sync_channel(self.config.input_queue_capacity);
        let master = Arc::new(Mutex::new(master));
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.insert(
                id,
                SessionState::Live(SessionHandle {
                    kill_flag: Arc::clone(&kill_flag),
                    master: Arc::clone(&master),
                    input_tx,
                }),
            );
        }

        if !send_response(&self.tx, Response::PtyOpened { id }) {
            // Nobody is listening any more; still spawn the threads so the
            // child is reaped (and killed promptly via the flag).
            kill_flag.store(KILL_CLOSE, Ordering::SeqCst);
        }

        // Writer thread: drains the bounded input queue into the master.
        thread::spawn(move || {
            let mut writer = writer;
            while let Ok(data) = input_rx.recv() {
                if writer.write_all(data.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        // Reader thread: blocks sending into the bounded batcher queue,
        // which is what propagates backpressure to the child.
        let reader_tx = batch_tx.clone();
        let chunk_size = self.config.reader_chunk_bytes;
        thread::spawn(move || {
            let mut reader = reader;
            let mut buf = vec![0u8; chunk_size];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = reader_tx.send(BatchMsg::Eof);
                        break;
                    }
                    Ok(n) => {
                        if reader_tx.send(BatchMsg::Data(buf[..n].to_vec())).is_err() {
                            break; // batcher gone; nothing left to report to
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    // EIO (slave closed) and everything else mean no more
                    // output will ever arrive.
                    Err(_) => {
                        let _ = reader_tx.send(BatchMsg::Eof);
                        break;
                    }
                }
            }
        });

        // Waiter thread: polls the child, terminates it when asked, and
        // reports the exit code to the batcher.
        let waiter_tx = batch_tx.clone();
        let waiter_flag = Arc::clone(&kill_flag);
        thread::spawn(move || {
            let mut child = child;
            let mut last_kill: Option<Instant> = None;
            let code = loop {
                if waiter_flag.load(Ordering::SeqCst) != KILL_NONE {
                    let due = last_kill.is_none_or(|at| at.elapsed() >= Duration::from_millis(200));
                    if due {
                        // portable-pty's kill: SIGHUP, a grace period, then
                        // SIGKILL (unix). Errors mean the child is already
                        // gone; try_wait below reaps it either way.
                        let _ = child.kill();
                        last_kill = Some(Instant::now());
                    }
                }
                match child.try_wait() {
                    Ok(Some(status)) => break exit_code_for_status(&status),
                    Ok(None) => thread::sleep(POLL_INTERVAL),
                    // Unreachable in practice; keep the mapping total so
                    // the batcher still terminates the stream.
                    Err(_) => break -1,
                }
            };
            let _ = waiter_tx.send(BatchMsg::Exited(code));
        });

        // Batcher thread: coalesces reads into frames and owns the
        // terminal frame and the registry removal.
        let batcher_flag = Arc::clone(&kill_flag);
        let batcher_tx = self.tx.clone();
        let batcher_sessions = Arc::clone(&self.sessions);
        let config = self.config.clone();
        thread::spawn(move || {
            run_batcher(
                id,
                batch_rx,
                batcher_tx,
                batcher_flag,
                batcher_sessions,
                &config,
            );
        });
        Ok(())
    }

    /// Queues input bytes for a session's writer thread.
    ///
    /// Fails fast instead of blocking the caller: [`PtyError::NotFound`]
    /// when no live session has `id`, [`PtyError::InputQueueFull`] when
    /// the bounded input queue is full (the chunk is dropped). Empty input
    /// is a no-op success for a live session.
    pub fn input(&self, id: u64, data: &str) -> Result<(), PtyError> {
        let input_tx = {
            let sessions = self.sessions.lock().unwrap();
            match sessions.get(&id) {
                Some(SessionState::Live(handle)) => handle.input_tx.clone(),
                _ => return Err(PtyError::NotFound(id)),
            }
        };
        if data.is_empty() {
            return Ok(());
        }
        match input_tx.try_send(data.to_string()) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(PtyError::InputQueueFull(id)),
            Err(TrySendError::Disconnected(_)) => Err(PtyError::NotFound(id)),
        }
    }

    /// Resizes a session's PTY (the child learns via SIGWINCH).
    ///
    /// Fails with [`PtyError::InvalidSize`] for a zero dimension, before
    /// touching any session.
    pub fn resize(&self, id: u64, cols: u16, rows: u16) -> Result<(), PtyError> {
        validate_size(cols, rows)?;
        let master = {
            let sessions = self.sessions.lock().unwrap();
            match sessions.get(&id) {
                Some(SessionState::Live(handle)) => Arc::clone(&handle.master),
                _ => return Err(PtyError::NotFound(id)),
            }
        };
        let result = master
            .lock()
            .unwrap()
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| PtyError::ResizeFailed(format!("{err}")));
        result
    }

    /// Asks a session to terminate (wire `PtyClose`). The child is
    /// terminated by its waiter and the stream ends with
    /// [`Response::Exit`]. Returns `false` when no live session has `id`.
    pub fn close(&self, id: u64) -> bool {
        self.signal(id, KILL_CLOSE)
    }

    /// Aborts a session (wire `Cancel` targeting it): the child is
    /// terminated and the stream ends with
    /// [`Response::Error`]`/`[`ErrorCode::Cancelled`], unless the child
    /// already finished on its own, in which case its `Exit` stands.
    /// Returns `false` when no live session has `id`.
    pub fn cancel(&self, id: u64) -> bool {
        self.signal(id, KILL_CANCEL)
    }

    fn signal(&self, id: u64, flag: u8) -> bool {
        let sessions = self.sessions.lock().unwrap();
        match sessions.get(&id) {
            Some(SessionState::Live(handle)) => {
                handle.kill_flag.fetch_max(flag, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Asks every live session to terminate. Idempotent. Sessions still
    /// report their terminal `Exit` frames (a session already cancelled
    /// by the client keeps its `Cancelled` ending).
    pub fn shutdown(&self) {
        for state in self.sessions.lock().unwrap().values() {
            if let SessionState::Live(handle) = state {
                handle.kill_flag.fetch_max(KILL_CLOSE, Ordering::SeqCst);
            }
        }
    }

    /// Handles one wire request when it is a PTY request (`PtyOpen`,
    /// `PtyInput`, `PtyResize`, `PtyClose`), returning `true`. Other
    /// requests return `false` for the caller's own dispatch. Errors from
    /// input/resize/close against unknown sessions have no wire reply by
    /// design (protocol v1 gives those messages no response) and are
    /// dropped here; call the typed methods directly to observe them.
    /// `Cancel` targeting a PTY session is routed by the caller through
    /// [`cancel`](PtyManager::cancel) before acknowledging.
    pub fn handle(&self, req: &Request) -> bool {
        match req {
            Request::PtyOpen {
                id,
                command,
                args,
                cwd,
                env,
                cols,
                rows,
            } => {
                let _ = self.open(
                    *id,
                    command.as_deref(),
                    args,
                    cwd.as_deref(),
                    env,
                    *cols,
                    *rows,
                );
                true
            }
            Request::PtyInput { id, data } => {
                let _ = self.input(*id, data);
                true
            }
            Request::PtyResize { id, cols, rows } => {
                let _ = self.resize(*id, *cols, *rows);
                true
            }
            Request::PtyClose { id } => {
                self.close(*id);
                true
            }
            _ => false,
        }
    }
}

impl Drop for PtyManager {
    fn drop(&mut self) {
        // Never leak survivors when the daemon goes away.
        self.shutdown();
    }
}

/// Sends one frame, blocking while the bounded channel is full.
/// Returns `false` only when the receiver has been dropped. (Stable std
/// has no timed `SyncSender` send, so this polls `try_send` — the first
/// attempt is the uncontended fast path.)
fn send_response(tx: &SyncSender<Response>, mut resp: Response) -> bool {
    loop {
        match tx.try_send(resp) {
            Ok(()) => return true,
            Err(TrySendError::Full(back)) => {
                resp = back;
                thread::sleep(SEND_POLL_INTERVAL);
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// The batcher thread's loop (see [`BatchMsg`]): coalesce reads, flush on
/// size or window expiry, and once both EOF and the exit code are known
/// (or the output receiver goes away) flush the decoder, send exactly one
/// terminal frame, and unregister the session.
fn run_batcher(
    id: u64,
    rx: Receiver<BatchMsg>,
    tx: SyncSender<Response>,
    kill_flag: Arc<AtomicU8>,
    sessions: Arc<Mutex<HashMap<u64, SessionState>>>,
    config: &PtyConfig,
) {
    let mut batcher = OutputBatcher::new(config.batch_max_bytes);
    let mut deadline: Option<Instant> = None;
    let mut saw_eof = false;
    let mut exit_code: Option<i32> = None;
    let mut output_dead = false;

    while !(saw_eof && exit_code.is_some()) {
        // Wait for the next message, but no longer than the current
        // partial batch's window.
        let msg = match (batcher.pending_bytes() > 0, deadline) {
            (true, Some(deadline_at)) => {
                let now = Instant::now();
                if now >= deadline_at {
                    if let Some(text) = batcher.flush() {
                        if !send_response(&tx, Response::PtyOutput { id, data: text }) {
                            output_dead = true;
                            break;
                        }
                    }
                    deadline = None;
                    continue;
                }
                match rx.recv_timeout(deadline_at - now) {
                    Ok(msg) => Some(msg),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(text) = batcher.flush() {
                            if !send_response(&tx, Response::PtyOutput { id, data: text }) {
                                output_dead = true;
                                break;
                            }
                        }
                        deadline = None;
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                }
            }
            _ => rx.recv().ok(),
        };
        match msg {
            Some(BatchMsg::Data(bytes)) => {
                if batcher.pending_bytes() == 0 {
                    deadline = Some(Instant::now() + config.batch_window);
                }
                if let Some(text) = batcher.push(&bytes) {
                    deadline = if batcher.pending_bytes() > 0 {
                        Some(Instant::now() + config.batch_window)
                    } else {
                        None
                    };
                    if !send_response(&tx, Response::PtyOutput { id, data: text }) {
                        output_dead = true;
                        break;
                    }
                }
            }
            Some(BatchMsg::Eof) => saw_eof = true,
            Some(BatchMsg::Exited(code)) => exit_code = Some(code),
            // Both feeders are gone without reporting (thread panic);
            // fall through to the terminal sequence with what we have.
            None => break,
        }
    }

    if output_dead {
        // The consumer is gone; make sure the child is terminated so its
        // waiter reaps it, then just unregister.
        kill_flag.fetch_max(KILL_CLOSE, Ordering::SeqCst);
        sessions.lock().unwrap().remove(&id);
        return;
    }

    let terminal = if kill_flag.load(Ordering::SeqCst) == KILL_CANCEL {
        Response::Error {
            id,
            code: ErrorCode::Cancelled,
            message: "cancelled by client".to_string(),
        }
    } else {
        Response::Exit {
            id,
            code: exit_code.unwrap_or(-1),
        }
    };
    let tail = batcher.finish();
    // Unregister before sending the terminal frame so a client that
    // reuses this id as soon as it sees the frame always succeeds, and
    // that frame still precedes the new session's output (causality runs
    // through the client receiving the terminal frame first).
    sessions.lock().unwrap().remove(&id);
    if let Some(text) = tail {
        if !send_response(&tx, Response::PtyOutput { id, data: text }) {
            return;
        }
    }
    let _ = send_response(&tx, terminal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tear_pbt::prelude::*;

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn losses(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    // -- LossyUtf8Decoder -------------------------------------------------

    #[test]
    fn decoder_passes_valid_text_through() {
        let mut decoder = LossyUtf8Decoder::new();
        assert_eq!(decoder.push(b"hello "), "hello ");
        assert_eq!(decoder.push("wörld ✓".as_bytes()), "wörld ✓");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn decoder_holds_split_multibyte_characters() {
        let input = "aé✓b";
        let mut decoder = LossyUtf8Decoder::new();
        let mut out = String::new();
        for byte in input.as_bytes() {
            out.push_str(&decoder.push(&[*byte]));
        }
        out.push_str(&decoder.finish());
        assert_eq!(out, input);
    }

    #[test]
    fn decoder_replaces_invalid_sequences_like_from_utf8_lossy() {
        for input in [
            &[0xFFu8][..],
            &[0x80, 0x80][..],
            b"a\xffb",
            b"\xc3\x28",
            b"\xe2\x82",       // truncated ✓ at EOF
            b"\xf0\x9f\x98",   // truncated emoji at EOF
            b"\xed\xa0\x80ok", // surrogate half: invalid
        ] {
            let mut decoder = LossyUtf8Decoder::new();
            let mut out = decoder.push(input);
            out.push_str(&decoder.finish());
            assert_eq!(out, losses(input), "input {input:02x?}");
        }
    }

    #[test]
    fn decoder_matches_one_shot_lossy_for_any_split() {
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
                let mut decoder = LossyUtf8Decoder::new();
                let mut out = String::new();
                let mut prev = 0;
                for point in points {
                    out.push_str(&decoder.push(&bytes[prev..point]));
                    prev = point;
                }
                out.push_str(&decoder.push(&bytes[prev..]));
                out.push_str(&decoder.finish());
                prop_assert_eq!(out, losses(&bytes));
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn decoder_is_identity_on_valid_utf8_fed_byte_by_byte() {
        property(gens::string().max_len(40), |_cx, text: String| {
            let mut decoder = LossyUtf8Decoder::new();
            let mut out = String::new();
            for byte in text.as_bytes() {
                out.push_str(&decoder.push(&[*byte]));
            }
            out.push_str(&decoder.finish());
            prop_assert_eq!(out, text);
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    // -- OutputBatcher ----------------------------------------------------

    #[test]
    fn batcher_flushes_at_max_bytes_and_on_flush_and_finish() {
        let mut batcher = OutputBatcher::new(4);
        assert_eq!(batcher.push(b"ab"), None);
        assert_eq!(batcher.push(b"cd"), Some("abcd".to_string()));
        assert_eq!(batcher.push(b"e"), None);
        assert_eq!(batcher.flush(), Some("e".to_string()));
        assert_eq!(batcher.flush(), None);
        assert_eq!(batcher.push(b"fg"), None);
        assert_eq!(batcher.finish(), Some("fg".to_string()));
        assert_eq!(batcher.finish(), None);
    }

    #[test]
    fn batcher_holds_split_characters_across_flushes() {
        // Flush after the first byte of '✓' (3 bytes): the decoder holds
        // the partial character instead of mangling it.
        let mut batcher = OutputBatcher::new(1024);
        let mut bytes = "a\u{2713}".as_bytes().to_vec();
        let rest = bytes.split_off(2); // "a" + first byte of ✓ | rest of ✓
        assert_eq!(batcher.push(&bytes), None);
        assert_eq!(batcher.flush(), Some("a".to_string()));
        assert_eq!(batcher.push(&rest), None);
        assert_eq!(batcher.finish(), Some("\u{2713}".to_string()));
    }

    #[test]
    fn batcher_clamps_zero_max_bytes() {
        let mut batcher = OutputBatcher::new(0);
        assert_eq!(batcher.max_bytes(), 1);
        assert_eq!(batcher.push(b"x"), Some("x".to_string()));
    }

    #[test]
    fn batcher_concat_equals_one_shot_lossy() {
        property(
            gens::tuple((
                gens::bytes_len(0..512),
                gens::usize_range(1..=63),
                gens::usize_range(1..=8),
            )),
            |_cx, (bytes, max_bytes, flush_every): (Vec<u8>, usize, usize)| {
                let mut batcher = OutputBatcher::new(max_bytes);
                let mut out = String::new();
                for (i, chunk) in bytes.chunks(7).enumerate() {
                    if let Some(text) = batcher.push(chunk) {
                        out.push_str(&text);
                    }
                    if i % flush_every == 0 {
                        if let Some(text) = batcher.flush() {
                            out.push_str(&text);
                        }
                    }
                }
                if let Some(text) = batcher.finish() {
                    out.push_str(&text);
                }
                prop_assert_eq!(out, losses(&bytes));
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    // -- pure helpers -----------------------------------------------------

    #[test]
    fn validate_size_rejects_zero_dimensions() {
        assert!(validate_size(1, 1).is_ok());
        assert!(validate_size(u16::MAX, u16::MAX).is_ok());
        assert_eq!(
            validate_size(0, 24),
            Err(PtyError::InvalidSize { cols: 0, rows: 24 })
        );
        assert_eq!(
            validate_size(80, 0),
            Err(PtyError::InvalidSize { cols: 80, rows: 0 })
        );
        assert_eq!(
            PtyError::InvalidSize { cols: 0, rows: 0 }.error_code(),
            ErrorCode::InvalidInput
        );
        assert_eq!(PtyError::NotFound(1).error_code(), ErrorCode::NotFound);
        assert_eq!(
            PtyError::SpawnFailed("x".into()).error_code(),
            ErrorCode::Io
        );
    }

    #[test]
    fn signal_numbers_match_posix_stable_names() {
        assert_eq!(signal_number("Hangup"), Some(1));
        assert_eq!(signal_number("Interrupt"), Some(2));
        assert_eq!(signal_number("Killed"), Some(9));
        assert_eq!(signal_number("Segmentation fault"), Some(11));
        assert_eq!(signal_number("Terminated"), Some(15));
        // Canonical SIG… spellings (other platforms' strsignal).
        assert_eq!(signal_number("SIGHUP"), Some(1));
        assert_eq!(signal_number("SIGTERM"), Some(15));
        assert_eq!(signal_number("SIGHUP: Hangup"), Some(1));
        assert_eq!(signal_number("Hangup (SIGHUP)"), Some(1));
        assert_eq!(signal_number("hangup"), Some(1));
        assert_eq!(signal_number("SIGTERM: Terminated"), Some(15));
        // portable-pty's numeric fallback carries the real signo.
        assert_eq!(signal_number("Signal 1"), Some(1));
        assert_eq!(signal_number("Signal 15"), Some(15));
        assert_eq!(signal_number("Signal 30"), Some(30));
        // Name forms are not stable across Linux/macOS; unmapped.
        assert_eq!(signal_number("User defined signal 1"), None);
        assert_eq!(signal_number("SIGUSR1"), None);
        assert_eq!(signal_number("Nonsense"), None);
        assert_eq!(signal_number("Signal 999"), None);
    }

    #[test]
    fn exit_code_mapping_covers_codes_and_signals() {
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_exit_code(3)),
            3
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_exit_code(0)),
            0
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("Hangup")),
            129
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("Terminated")),
            143
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("Killed")),
            137
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("SIGHUP")),
            129
        );
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("Signal 15")),
            143
        );
        // Unknown signal name: portable-pty's fallback code (1).
        assert_eq!(
            exit_code_for_status(&portable_pty::ExitStatus::with_signal("Mystery")),
            1
        );
    }

    #[test]
    fn resolve_program_prefers_explicit_then_request_shell() {
        let env = vec![EnvEntry {
            key: "SHELL".to_string(),
            value: "/bin/request-shell".to_string(),
        }];
        assert_eq!(
            resolve_program(Some("/bin/explicit"), &env),
            "/bin/explicit"
        );
        assert_eq!(resolve_program(None, &env), "/bin/request-shell");
        // An empty SHELL entry is ignored; the fallback is still a program.
        let empty = vec![EnvEntry {
            key: "SHELL".to_string(),
            value: String::new(),
        }];
        assert!(!resolve_program(None, &empty).is_empty());
    }

    #[test]
    fn build_command_layers_env_and_defaults_term() {
        let env = vec![
            EnvEntry {
                key: "TERM".to_string(),
                value: "vt100".to_string(),
            },
            EnvEntry {
                key: "KESTREL_TEST_MARKER".to_string(),
                value: "present".to_string(),
            },
        ];
        let builder = build_command(Some("/bin/sh"), &[], Some("/tmp"), &env);
        assert_eq!(builder.get_env("TERM").unwrap(), "vt100");
        assert_eq!(builder.get_env("KESTREL_TEST_MARKER").unwrap(), "present");
        assert_eq!(builder.get_cwd().unwrap(), "/tmp");
        // Without any TERM anywhere, a usable default is installed.
        let builder = build_command(Some("/bin/sh"), &[], None, &[]);
        assert!(builder.get_env("TERM").is_some());
    }

    #[test]
    fn config_is_sanitized() {
        let (tx, _rx) = sync_channel(1);
        let manager = PtyManager::with_config(
            tx,
            PtyConfig {
                max_sessions: 0,
                batch_max_bytes: 0,
                batch_window: Duration::ZERO,
                reader_chunk_bytes: 0,
                reader_queue_capacity: 0,
                input_queue_capacity: 0,
            },
        );
        let config = manager.config();
        assert_eq!(config.max_sessions, 1);
        assert_eq!(config.batch_max_bytes, 1);
        assert_eq!(config.reader_chunk_bytes, 1);
        assert_eq!(config.reader_queue_capacity, 1);
        assert_eq!(config.input_queue_capacity, 1);
        assert_eq!(config.batch_window, Duration::ZERO);
    }

    #[test]
    fn unknown_session_operations_fail_cleanly_without_a_manager() {
        // Resolution/validation paths that need no child still behave.
        let (tx, _rx) = sync_channel(4);
        let manager = PtyManager::new(tx);
        assert_eq!(manager.input(9, "x"), Err(PtyError::NotFound(9)));
        assert_eq!(manager.resize(9, 80, 24), Err(PtyError::NotFound(9)));
        assert_eq!(
            manager.resize(9, 0, 24),
            Err(PtyError::InvalidSize { cols: 0, rows: 24 })
        );
        assert!(!manager.close(9));
        assert!(!manager.cancel(9));
        assert!(!manager.contains(9));
        assert_eq!(manager.running_count(), 0);
        // Non-PTY requests are not this manager's business.
        assert!(!manager.handle(&Request::Exec {
            id: 1,
            program: "ls".to_string(),
            args: vec![],
            cwd: None,
            env: vec![],
            stdin: None,
            timeout_ms: None,
        }));
    }

    // -- behaviour over a real PTY (unix hosts: the daemon's targets) -----

    #[cfg(unix)]
    mod behaviour {
        use super::*;

        fn sh(manager: &PtyManager, id: u64) {
            manager
                .open(id, Some("/bin/sh"), &[], None, &[], 80, 24)
                .unwrap();
        }

        fn recv(rx: &Receiver<Response>) -> Response {
            rx.recv_timeout(TIMEOUT)
                .expect("timed out waiting for a pty frame")
        }

        /// Receives frames for `id` until `done` accepts the collected
        /// frames; returns everything received for that id (PtyOpened
        /// included). Panics on timeout.
        fn collect_until(
            rx: &Receiver<Response>,
            id: u64,
            mut done: impl FnMut(&[Response]) -> bool,
        ) -> Vec<Response> {
            let deadline = Instant::now() + TIMEOUT;
            let mut frames = Vec::new();
            while !done(&frames) {
                let now = Instant::now();
                assert!(now < deadline, "timed out; frames so far: {frames:?}");
                match rx.recv_timeout(deadline - now) {
                    Ok(frame) if frame.id() == id => frames.push(frame),
                    Ok(_) => {}
                    Err(err) => panic!("waiting for session {id}: {err}; frames={frames:?}"),
                }
            }
            frames
        }

        fn output_text(frames: &[Response]) -> String {
            let mut text = String::new();
            for frame in frames {
                if let Response::PtyOutput { data, .. } = frame {
                    text.push_str(data);
                }
            }
            text
        }

        fn is_terminal(frames: &[Response]) -> bool {
            frames.last().is_some_and(Response::is_terminal)
        }

        #[test]
        fn shell_echo_round_trip_then_clean_exit() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            sh(&manager, 1);
            assert!(manager.contains(1));
            manager.input(1, "echo kestrel-pty-hello\r\n").unwrap();
            // The token appears twice: once in the tty's echo of the
            // typed line, once in the command's own output.
            let frames = collect_until(&rx, 1, |frames| {
                output_text(frames).matches("kestrel-pty-hello").count() >= 2
            });
            assert!(matches!(
                frames.first(),
                Some(Response::PtyOpened { id: 1 })
            ));
            manager.input(1, "exit 0\r\n").unwrap();
            let mut all = frames;
            all.extend(collect_until(&rx, 1, is_terminal));
            assert!(matches!(
                all.last(),
                Some(Response::Exit { id: 1, code: 0 })
            ));
            // Exactly one terminal frame: nothing more for this id.
            assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        }

        #[test]
        fn open_rejects_zero_size() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            assert_eq!(
                manager.open(1, Some("/bin/sh"), &[], None, &[], 0, 24),
                Err(PtyError::InvalidSize { cols: 0, rows: 24 })
            );
            assert!(matches!(
                recv(&rx),
                Response::Error {
                    id: 1,
                    code: ErrorCode::InvalidInput,
                    ..
                }
            ));
            assert_eq!(manager.running_count(), 0);
        }

        #[test]
        fn spawn_failure_error_is_reported_and_id_is_reusable() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            let err = manager
                .open(5, Some("/nonexistent/kestrel-nope"), &[], None, &[], 80, 24)
                .unwrap_err();
            assert!(matches!(err, PtyError::SpawnFailed(_)), "{err:?}");
            assert!(matches!(recv(&rx), Response::Error { id: 5, .. }));
            // The failed open leaves no session behind: the id reopens.
            sh(&manager, 5);
            manager.input(5, "exit 0\r\n").unwrap();
            let frames = collect_until(&rx, 5, is_terminal);
            assert!(matches!(
                frames.last(),
                Some(Response::Exit { id: 5, code: 0 })
            ));
        }

        #[test]
        fn duplicate_id_is_rejected_without_disturbing_the_session() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            sh(&manager, 1);
            assert_eq!(
                manager.open(1, Some("/bin/sh"), &[], None, &[], 80, 24),
                Err(PtyError::DuplicateId(1))
            );
            // The rejection is a terminal Error for the *attempted* open;
            // drain frames until we see it, then prove session 1 lives.
            let _ = collect_until(&rx, 1, |frames| {
                frames.iter().any(|f| {
                    matches!(
                        f,
                        Response::Error {
                            id: 1,
                            code: ErrorCode::InvalidInput,
                            ..
                        }
                    )
                })
            });
            manager.input(1, "echo still-alive\n").unwrap();
            let _ = collect_until(&rx, 1, |frames| output_text(frames).contains("still-alive"));
            manager.close(1);
            let _ = collect_until(&rx, 1, is_terminal);
        }

        #[test]
        fn exit_codes_for_program_exit_and_signals() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &["-c".to_string(), "exit 7".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let frames = collect_until(&rx, 1, is_terminal);
            assert!(matches!(
                frames.last(),
                Some(Response::Exit { id: 1, code: 7 })
            ));

            manager
                .open(
                    2,
                    Some("/bin/sh"),
                    &["-c".to_string(), "kill -TERM $$".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let frames = collect_until(&rx, 2, is_terminal);
            assert!(
                matches!(frames.last(), Some(Response::Exit { id: 2, code: 143 })),
                "expected Exit 143, got {:?}",
                frames.last()
            );
        }

        #[test]
        fn resize_reaches_the_child() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            sh(&manager, 1);
            manager.resize(1, 132, 43).unwrap();
            manager.input(1, "stty size\r\n").unwrap();
            let frames = collect_until(&rx, 1, |frames| output_text(frames).contains("43 132"));
            assert!(output_text(&frames).contains("43 132"));
            manager.input(1, "exit 0\r\n").unwrap();
            let _ = collect_until(&rx, 1, is_terminal);
        }

        #[test]
        fn env_and_cwd_reach_the_child() {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("kestrel-pty-cwd-{}-{nonce}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let dir_name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &[],
                    Some(dir.to_str().unwrap()),
                    &[EnvEntry {
                        key: "KESTREL_MARK".to_string(),
                        value: "from-request-env".to_string(),
                    }],
                    80,
                    24,
                )
                .unwrap();
            manager.input(1, "echo $KESTREL_MARK; pwd\r\n").unwrap();
            let frames = collect_until(&rx, 1, |frames| {
                let text = output_text(frames);
                text.contains("from-request-env") && text.contains(&dir_name)
            });
            assert!(output_text(&frames).contains("from-request-env"));
            manager.input(1, "exit 0\r\n").unwrap();
            let _ = collect_until(&rx, 1, is_terminal);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn close_terminates_a_sleeping_child_with_exit() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sleep"),
                    &["30".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            assert!(manager.close(1));
            let frames = collect_until(&rx, 1, is_terminal);
            // SIGHUP (129) normally; SIGKILL escalation would be 137.
            assert!(
                matches!(
                    frames.last(),
                    Some(Response::Exit {
                        code: 129 | 137,
                        ..
                    })
                ),
                "{:?}",
                frames.last()
            );
        }

        #[test]
        fn cancel_ends_the_stream_with_cancelled_error() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sleep"),
                    &["30".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            assert!(manager.cancel(1));
            let frames = collect_until(&rx, 1, is_terminal);
            assert!(matches!(
                frames.last(),
                Some(Response::Error {
                    id: 1,
                    code: ErrorCode::Cancelled,
                    ..
                })
            ));
        }

        #[test]
        fn sessions_run_concurrently_and_independently() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            sh(&manager, 1);
            sh(&manager, 2);
            manager.input(1, "echo token-one\r\n").unwrap();
            manager.input(2, "echo token-two\r\n").unwrap();
            let mut text1 = String::new();
            let mut text2 = String::new();
            let deadline = Instant::now() + TIMEOUT;
            while !(text1.contains("token-one\r\n") && text2.contains("token-two\r\n")) {
                assert!(Instant::now() < deadline, "sessions did not echo in time");
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(Response::PtyOutput { id: 1, data }) => text1.push_str(&data),
                    Ok(Response::PtyOutput { id: 2, data }) => text2.push_str(&data),
                    Ok(_) => {}
                    Err(err) => panic!("{err}"),
                }
            }
            assert!(!text1.contains("token-two\r\n"));
            assert!(!text2.contains("token-one\r\n"));
            manager.close(1);
            manager.close(2);
            // Collect both terminal frames in one pass: sequential
            // per-id collection could discard session 2's Exit while
            // waiting for session 1's.
            let mut terminated = [false, false];
            let deadline = Instant::now() + TIMEOUT;
            while !terminated.iter().all(|done| *done) {
                assert!(Instant::now() < deadline, "sessions did not terminate");
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(frame) if frame.is_terminal() && frame.id() == 1 => terminated[0] = true,
                    Ok(frame) if frame.is_terminal() && frame.id() == 2 => terminated[1] = true,
                    Ok(_) => {}
                    Err(err) => panic!("{err}"),
                }
            }
        }

        #[test]
        fn id_is_reusable_after_exit() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            for code in [0u32, 5u32] {
                manager
                    .open(
                        9,
                        Some("/bin/sh"),
                        &["-c".to_string(), format!("exit {code}")],
                        None,
                        &[],
                        80,
                        24,
                    )
                    .unwrap();
                let frames = collect_until(&rx, 9, is_terminal);
                assert!(matches!(
                    frames.last(),
                    Some(Response::Exit { code: c, .. }) if *c == code as i32
                ));
            }
        }

        #[test]
        fn invalid_utf8_output_becomes_replacement_chars() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &["-c".to_string(), r"printf 'a\377b\n'".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let frames = collect_until(&rx, 1, is_terminal);
            let text = output_text(&frames);
            assert!(text.contains("a\u{FFFD}b"), "output was {text:?}");
        }

        #[test]
        fn large_output_is_delivered_intact() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &[
                        "-c".to_string(),
                        "yes abcdefghij | head -c 100000".to_string(),
                    ],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let frames = collect_until(&rx, 1, is_terminal);
            assert!(matches!(
                frames.last(),
                Some(Response::Exit { id: 1, code: 0 })
            ));
            let text = output_text(&frames).replace('\r', "");
            assert_eq!(text.len(), 100_000);
            assert!(text
                .bytes()
                .take(1000)
                .all(|b| b == b'a' || b == b'\n' || (b'b'..=b'j').contains(&b)));
        }

        #[test]
        fn shutdown_terminates_sessions_and_reports_exit() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sleep"),
                    &["30".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            manager.shutdown();
            let frames = collect_until(&rx, 1, is_terminal);
            assert!(matches!(frames.last(), Some(Response::Exit { .. })));
        }

        #[test]
        fn flooding_child_is_backpressured_by_bounded_queues() {
            // Tiny queues everywhere: the manager's channel holds 2
            // frames, the reader→batcher queue 1 chunk. A `yes` flood
            // must block inside the daemon instead of accumulating
            // unbounded output, then drain correctly once read.
            let (tx, rx) = sync_channel(2);
            let manager = PtyManager::with_config(
                tx,
                PtyConfig {
                    batch_window: Duration::ZERO,
                    reader_queue_capacity: 1,
                    ..PtyConfig::default()
                },
            );
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &["-c".to_string(), "yes flood-line".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            // Drain PtyOpened so the 2-frame channel is purely output.
            let opened = collect_until(&rx, 1, |frames| !frames.is_empty());
            assert!(matches!(opened.last(), Some(Response::PtyOpened { id: 1 })));

            thread::sleep(Duration::from_millis(500));
            // Nothing was read for 500ms: the channel can hold at most
            // its capacity, and the child is still running (blocked on
            // a full PTY, not finished).
            let mut buffered = 0usize;
            let mut held = Vec::new();
            while let Ok(frame) = rx.try_recv() {
                buffered += 1;
                held.push(frame);
            }
            assert!(
                buffered <= 2,
                "unbounded accumulation: {buffered} frames queued"
            );
            assert!(manager.contains(1));

            // Draining now lets the flood flow; close cuts it off cleanly
            // with a terminal Exit after the output received so far.
            let collector_rx = rx;
            let collected = Arc::new(Mutex::new(String::new()));
            let sink = Arc::clone(&collected);
            let drain = thread::spawn(move || {
                while let Ok(frame) = collector_rx.recv_timeout(Duration::from_secs(2)) {
                    match frame {
                        Response::PtyOutput { data, .. } => sink.lock().unwrap().push_str(&data),
                        Response::Exit { .. } | Response::Error { .. } => break,
                        _ => {}
                    }
                }
            });
            for frame in held {
                if let Response::PtyOutput { data, .. } = frame {
                    collected.lock().unwrap().push_str(&data);
                }
            }
            // Let the flood actually flow past the previously-full queues
            // before cutting it off.
            let flow_deadline = Instant::now() + TIMEOUT;
            while collected.lock().unwrap().len() < 100_000 {
                assert!(
                    Instant::now() < flow_deadline,
                    "flood did not flow once drained ({} bytes)",
                    collected.lock().unwrap().len()
                );
                thread::sleep(Duration::from_millis(10));
            }
            manager.close(1);
            drain.join().unwrap();
            let text = collected.lock().unwrap().clone();
            assert!(
                text.len() >= 100_000,
                "expected the flood to flow once drained, got {} bytes",
                text.len()
            );
        }

        #[test]
        fn full_input_queue_fails_fast_instead_of_blocking() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::with_config(
                tx,
                PtyConfig {
                    input_queue_capacity: 1,
                    ..PtyConfig::default()
                },
            );
            // `sleep` never reads stdin, so the writer thread blocks in
            // the kernel line buffer and the queue backs up behind it.
            manager
                .open(
                    1,
                    Some("/bin/sleep"),
                    &["30".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let blob = "x".repeat(8192);
            let mut saw_full = false;
            for _ in 0..1000 {
                match manager.input(1, &blob) {
                    Err(PtyError::InputQueueFull(1)) => {
                        saw_full = true;
                        break;
                    }
                    Err(err) => panic!("unexpected input error: {err:?}"),
                    Ok(()) => {}
                }
            }
            assert!(saw_full, "input queue never reported full");
            manager.close(1);
            let _ = collect_until(&rx, 1, is_terminal);
        }

        #[test]
        fn handle_routes_pty_requests_only() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            assert!(manager.handle(&Request::PtyOpen {
                id: 3,
                command: Some("/bin/sh".to_string()),
                args: vec![],
                cwd: None,
                env: vec![],
                cols: 80,
                rows: 24,
            }));
            assert!(manager.handle(&Request::PtyInput {
                id: 3,
                data: "echo routed\r\n".to_string(),
            }));
            let _ = collect_until(&rx, 3, |frames| output_text(frames).contains("routed"));
            assert!(manager.handle(&Request::PtyResize {
                id: 3,
                cols: 100,
                rows: 30,
            }));
            assert!(manager.handle(&Request::PtyClose { id: 3 }));
            let _ = collect_until(&rx, 3, is_terminal);
            // Input to the finished session is handled (dropped) too.
            assert!(manager.handle(&Request::PtyInput {
                id: 3,
                data: "late".to_string(),
            }));
        }

        #[test]
        fn session_cap_is_enforced() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::with_config(
                tx,
                PtyConfig {
                    max_sessions: 1,
                    ..PtyConfig::default()
                },
            );
            sh(&manager, 1);
            assert_eq!(
                manager.open(2, Some("/bin/sh"), &[], None, &[], 80, 24),
                Err(PtyError::TooManySessions { max: 1 })
            );
            match recv(&rx) {
                Response::PtyOpened { id: 1 } => {}
                other => panic!("expected PtyOpened for session 1 first, got {other:?}"),
            }
            match recv(&rx) {
                Response::Error {
                    id: 2,
                    code: ErrorCode::Internal,
                    ..
                } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
            manager.close(1);
            let _ = collect_until(&rx, 1, is_terminal);
        }

        #[test]
        fn exited_session_is_unregistered() {
            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::new(tx);
            manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &["-c".to_string(), "exit 0".to_string()],
                    None,
                    &[],
                    80,
                    24,
                )
                .unwrap();
            let _ = collect_until(&rx, 1, is_terminal);
            // The terminal frame was sent after unregistration, so the
            // registry is already clean here.
            assert_eq!(manager.running_count(), 0);
            assert!(!manager.contains(1));
            assert_eq!(manager.input(1, "x"), Err(PtyError::NotFound(1)));
        }

        #[test]
        fn cwd_outside_roots_is_forbidden_and_inside_opens() {
            use crate::roots::RootSet;
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir()
                .join(format!("kestrel-pty-roots-{}-{nonce}", std::process::id()));
            let root = base.join("root");
            let outside = base.join("outside");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let roots = Arc::new(RootSet::new([root.clone()]).unwrap());

            let (tx, rx) = sync_channel(64);
            let manager = PtyManager::with_config_and_roots(tx, PtyConfig::default(), roots);
            let err = manager
                .open(
                    1,
                    Some("/bin/sh"),
                    &[],
                    Some(outside.to_str().unwrap()),
                    &[],
                    80,
                    24,
                )
                .unwrap_err();
            assert!(matches!(err, PtyError::Forbidden(_)), "{err:?}");
            assert!(matches!(
                recv(&rx),
                Response::Error {
                    id: 1,
                    code: ErrorCode::Forbidden,
                    ..
                }
            ));
            assert_eq!(manager.running_count(), 0);

            // Inside the root (here: the root itself via a missing cwd)
            // opens normally and the id is reusable.
            manager
                .open(1, Some("/bin/sh"), &[], None, &[], 80, 24)
                .unwrap();
            manager.input(1, "exit 0\r\n").unwrap();
            let frames = collect_until(&rx, 1, is_terminal);
            assert!(matches!(
                frames.last(),
                Some(Response::Exit { id: 1, code: 0 })
            ));
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
