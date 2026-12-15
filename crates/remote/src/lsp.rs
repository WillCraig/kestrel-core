//! Language-server sessions for the daemon: processes spawned on the
//! host whose stdio is piped to the client as protocol v1 `LspSpawned` /
//! `LspData` / `Exit` frames.
//!
//! The daemon is deliberately LSP-agnostic: it never parses the framed
//! JSON-RPC inside the pipe (the client-side `kestrel-lsp` transport owns
//! framing and URI translation). What it guarantees is the session
//! contract of protocol v1:
//!
//! * `LspSpawn` is answered by exactly one [`Response::LspSpawned`] (or a
//!   terminal [`Response::Error`] when the program cannot start, the id
//!   is already running, or the session cap is hit).
//! * The server's stdout arrives as [`Response::LspData`] chunks in
//!   order; the server's stderr is drained and discarded (protocol v1
//!   has no channel for it, and a server that fills its stderr pipe must
//!   not deadlock — operators debugging a server read the daemon's host
//!   logs instead).
//! * The stream ends with exactly one terminal frame: [`Response::Exit`]
//!   with the server's exit code, or [`Response::Error`] with
//!   [`ErrorCode::Cancelled`] when the client cancelled the session via
//!   `Cancel`. The id may be reused once the terminal frame was sent.
//!
//! # Termination
//!
//! [`LspManager::close`] (wire `LspClose`) and [`LspManager::shutdown`]
//! (the client went away) first close the server's stdin — the polite
//! EOF most servers treat as "client gone, exit now" — then escalate to
//! killing the child after [`LspConfig::shutdown_grace`]. A well-behaved
//! client sends LSP `shutdown`/`exit` itself before `LspClose`, in which
//! case the server exits on its own and the grace escalation never
//! fires. [`LspManager::cancel`] does the same but ends the stream with
//! `ErrorCode::Cancelled`.
//!
//! Exit codes follow the shell convention: a server killed by a signal
//! reports `128 + signo` on Unix (protocol v1's `Exit` carries no signal
//! field), and `Exit.code` is `-1` when no code is available.
//!
//! # Backpressure
//!
//! Every hop is a bounded `sync_channel` (child stdout → reader thread →
//! aggregator thread → the manager's bounded response channel → the
//! daemon's wire writer), so a slow client stalls the reader, which
//! lets the pipe fill until the server itself blocks on write — daemon
//! memory stays bounded no matter how much a server floods. Input flows
//! through a bounded per-session queue drained by a writer thread;
//! [`LspManager::write_data`] fails fast with
//! [`LspError::InputQueueFull`] instead of blocking the daemon's control
//! loop (the chunk is dropped; LSP clients queue requests themselves).
//!
//! Output is flushed per read, with no batching window: LSP latency is
//! request/response latency, and a coalescing delay would tax every
//! hover. Multi-byte UTF-8 split across reads is held by the shared
//! lossy decoder ([`crate::pty::LossyUtf8Decoder`]) so a split character
//! is never mangled into replacement characters.
//!
//! # Example
//!
//! ```rust
//! use kestrel_remote::lsp::LspManager;
//! use kestrel_remote_proto::{EnvEntry, Response};
//! use std::sync::mpsc::sync_channel;
//! use std::time::Duration;
//!
//! #[cfg(unix)]
//! fn main() {
//!     let (tx, rx) = sync_channel(64);
//!     let manager = LspManager::new(tx);
//!     manager
//!         .spawn(
//!             1,
//!             "/bin/sh",
//!             &["-c".to_string(), "printf 'Content-Length: 2\\r\\n\\r\\n{}'".to_string()],
//!             None,
//!             &[EnvEntry {
//!                 key: "KESTREL_MARK".to_string(),
//!                 value: "1".to_string(),
//!             }],
//!         )
//!         .unwrap();
//!     let mut saw_data = false;
//!     loop {
//!         match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
//!             Response::LspData { data, .. } => saw_data |= data.contains("{}"),
//!             Response::Exit { code: 0, .. } => break,
//!             Response::LspSpawned { .. } => {}
//!             other => panic!("unexpected frame: {other:?}"),
//!         }
//!     }
//!     assert!(saw_data);
//! }
//!
//! #[cfg(not(unix))]
//! fn main() {}
//! ```

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{EnvEntry, ErrorCode, Request, Response};

use crate::pty::LossyUtf8Decoder;
use crate::roots::RootSet;

/// Waiter poll interval while a child runs; 2 ms keeps exit-reporting
/// latency negligible (mirrors the PTY waiter).
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// Writer-thread poll interval while checking the kill flag. Short
/// enough that stdin EOF reaches a closing server promptly.
const WRITER_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// How long a blocked channel send waits before re-checking whether the
/// receiver has gone away.
const SEND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Why a session is being terminated, as recorded in its kill flag.
/// Ordered so `fetch_max` can upgrade close/shutdown → cancel but never
/// downgrade.
const KILL_NONE: u8 = 0;
/// `LspClose` or daemon shutdown: terminate the child, still report `Exit`.
const KILL_CLOSE: u8 = 1;
/// Client `Cancel`: terminate the child, report `ErrorCode::Cancelled`.
const KILL_CANCEL: u8 = 2;

/// Why an LSP session operation failed. [`error_code`](LspError::error_code)
/// maps each variant onto the wire `ErrorCode` used in terminal `Error`
/// frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspError {
    /// A session with this id is already in flight.
    DuplicateId(u64),
    /// The manager already runs [`LspConfig::max_sessions`] sessions.
    TooManySessions {
        /// The configured maximum that was hit.
        max: usize,
    },
    /// No live session has this id (unknown, already terminated, or still
    /// opening).
    NotFound(u64),
    /// The session's bounded input queue is full; the chunk was not queued.
    InputQueueFull(u64),
    /// Spawning the server process failed (missing program, empty program
    /// name, or the child died before its pipes could be taken).
    SpawnFailed(String),
    /// The requested working directory resolves outside every
    /// configured daemon root (nothing is spawned).
    Forbidden(String),
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LspError::DuplicateId(id) => {
                write!(f, "lsp session id {id} is already running")
            }
            LspError::TooManySessions { max } => {
                write!(f, "too many lsp sessions (max {max})")
            }
            LspError::NotFound(id) => write!(f, "no lsp session with id {id}"),
            LspError::InputQueueFull(id) => {
                write!(f, "lsp session {id} input queue is full")
            }
            LspError::SpawnFailed(message) => {
                write!(f, "failed to start language server: {message}")
            }
            LspError::Forbidden(message) => {
                write!(f, "language server cwd forbidden: {message}")
            }
        }
    }
}

impl std::error::Error for LspError {}

impl LspError {
    /// The wire [`ErrorCode`] a daemon reports for this failure.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            LspError::DuplicateId(_) => ErrorCode::InvalidInput,
            LspError::NotFound(_) => ErrorCode::NotFound,
            LspError::SpawnFailed(_) => ErrorCode::Io,
            LspError::Forbidden(_) => ErrorCode::Forbidden,
            // No wire code fits resource exhaustion or a full input
            // queue; both are daemon-side conditions, reported Internal.
            LspError::TooManySessions { .. } | LspError::InputQueueFull(_) => ErrorCode::Internal,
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

/// Tunables for an [`LspManager`]. Zero capacities are clamped to 1 by
/// [`LspManager::with_config`].
#[derive(Debug, Clone)]
pub struct LspConfig {
    /// Maximum simultaneous sessions; further spawns fail with
    /// [`LspError::TooManySessions`].
    pub max_sessions: usize,
    /// Bytes per stdout read syscall.
    pub reader_chunk_bytes: usize,
    /// Reader→aggregator queue, in read chunks. When full the reader
    /// blocks, propagating backpressure to the server's stdout pipe.
    pub reader_queue_capacity: usize,
    /// Per-session input queue, in `LspData` frames. When full,
    /// [`LspManager::write_data`] returns [`LspError::InputQueueFull`].
    pub input_queue_capacity: usize,
    /// Grace between closing the server's stdin and killing the child
    /// when the session is asked to terminate.
    pub shutdown_grace: Duration,
    /// After the child exits, how long to keep draining its stdout
    /// before ending the stream anyway (a grandchild holding the pipe
    /// open must not hang the session forever).
    pub exit_drain_grace: Duration,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            max_sessions: 16,
            reader_chunk_bytes: 8 * 1024,
            reader_queue_capacity: 32,
            input_queue_capacity: 64,
            shutdown_grace: Duration::from_secs(2),
            exit_drain_grace: Duration::from_secs(1),
        }
    }
}

impl LspConfig {
    /// Clamps every capacity to at least 1 (a zero-capacity
    /// `sync_channel` is a rendezvous channel, which would deadlock the
    /// reader/aggregator split and the writer queue semantics).
    fn sanitized(mut self) -> Self {
        self.max_sessions = self.max_sessions.max(1);
        self.reader_chunk_bytes = self.reader_chunk_bytes.max(1);
        self.reader_queue_capacity = self.reader_queue_capacity.max(1);
        self.input_queue_capacity = self.input_queue_capacity.max(1);
        self
    }
}

/// Messages feeding one session's aggregator thread: raw reads from the
/// reader thread, EOF when the server's stdout closes, and the child's
/// exit code from the waiter thread. The aggregator emits the terminal
/// frame only after every `LspData` chunk that preceded EOF (or the
/// drain grace expired), so output is never reordered after `Exit`.
enum SessionMsg {
    Data(Vec<u8>),
    Eof,
    Exited(i32),
}

/// Registry entry: a session being spawned (its id and slot are already
/// reserved so concurrent spawns cannot double-book it) or a live
/// session.
enum SessionState {
    Opening,
    Live(SessionHandle),
}

/// Handles a caller needs after spawn: signalling termination and
/// queueing input.
struct SessionHandle {
    kill_flag: Arc<AtomicU8>,
    input_tx: SyncSender<String>,
}

/// Owns every language-server session and multiplexes their frames onto
/// one bounded response channel.
///
/// The channel must be bounded and drained by another thread (the
/// daemon's wire writer does this); sends block while the bounded
/// channel is full and report failure only once the receiver is dropped.
/// All methods are safe to call concurrently; the daemon calls them from
/// its single control thread.
pub struct LspManager {
    tx: SyncSender<Response>,
    config: LspConfig,
    /// Daemon `--root` restriction, when configured: spawn cwds are
    /// resolved through it (and spawned in the resolved path),
    /// exactly like Exec/PTY. `None` preserves the raw-cwd behaviour
    /// for library users.
    roots: Option<Arc<RootSet>>,
    sessions: Arc<Mutex<HashMap<u64, SessionState>>>,
}

impl LspManager {
    /// Creates a manager with the [`default`](LspConfig::default)
    /// configuration reporting frames on `tx`.
    ///
    /// If the receiving end is dropped, reports are silently discarded
    /// and session threads wind down (children are terminated via the
    /// kill flags — dropping the manager also shuts sessions down).
    pub fn new(tx: SyncSender<Response>) -> Self {
        Self::with_config(tx, LspConfig::default())
    }

    /// Creates a manager with an explicit `config` (sanitized per
    /// [`LspConfig::sanitized`]).
    pub fn with_config(tx: SyncSender<Response>, config: LspConfig) -> Self {
        Self {
            tx,
            config: config.sanitized(),
            roots: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a manager confined to `roots` (the daemon's `--root`
    /// set): every spawn cwd is resolved through the root set and
    /// the server spawns in the resolved path; a cwd resolving
    /// outside every root fails with [`LspError::Forbidden`] before
    /// anything is spawned. Mirrors
    /// [`PtyManager::with_config_and_roots`](crate::pty::PtyManager::with_config_and_roots).
    pub fn with_config_and_roots(
        tx: SyncSender<Response>,
        config: LspConfig,
        roots: Arc<RootSet>,
    ) -> Self {
        Self {
            tx,
            config: config.sanitized(),
            roots: Some(roots),
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The manager's (sanitized) configuration.
    pub fn config(&self) -> &LspConfig {
        &self.config
    }

    /// Number of live sessions (spawned, terminal frame not yet sent).
    /// A session still being spawned is not counted.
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

    /// Spawns a language server: `program` with `args`, in `cwd` (the
    /// daemon's working directory when `None`, or the first root
    /// when the manager was built with
    /// [`with_config_and_roots`](Self::with_config_and_roots)), with
    /// `env` layered over the daemon's inherited environment, and
    /// starts piping its stdout to the client.
    ///
    /// Outcomes are reported both here and on the response channel:
    /// [`Response::LspSpawned`] followed by `LspData` chunks on success,
    /// or a terminal [`Response::Error`] ([`LspError::error_code`]) when
    /// the program is empty or cannot start ([`ErrorCode::Io`]), the id
    /// is already running ([`ErrorCode::InvalidInput`]), the session
    /// cap is hit ([`ErrorCode::Internal`]), or — with roots
    /// configured — the cwd resolves outside every root
    /// ([`ErrorCode::Forbidden`], nothing spawned, the id is not
    /// consumed). An id may be reused once its terminal frame has
    /// been sent.
    pub fn spawn(
        &self,
        id: u64,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &[EnvEntry],
    ) -> Result<(), LspError> {
        if program.is_empty() {
            let err = LspError::SpawnFailed("empty program".to_string());
            send_response(&self.tx, err.to_response(id));
            return Err(err);
        }
        // Root restriction first (like Exec/PTY): resolve the cwd
        // and spawn in the resolved path — never the raw client
        // string, whose kernel resolution (daemon cwd, symlinks)
        // would diverge from the checked path. A forbidden cwd
        // spawns nothing and does not consume the id.
        let cwd_dir: Option<PathBuf> = match &self.roots {
            Some(roots) => match roots.resolve_cwd(cwd) {
                Ok(dir) => Some(dir),
                Err(forbidden) => {
                    let err = LspError::Forbidden(forbidden.to_string());
                    send_response(&self.tx, err.to_response(id));
                    return Err(err);
                }
            },
            None => cwd.map(PathBuf::from),
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.contains_key(&id) {
                let err = LspError::DuplicateId(id);
                drop(sessions);
                send_response(&self.tx, err.to_response(id));
                return Err(err);
            }
            if sessions.len() >= self.config.max_sessions {
                let err = LspError::TooManySessions {
                    max: self.config.max_sessions,
                };
                drop(sessions);
                send_response(&self.tx, err.to_response(id));
                return Err(err);
            }
            sessions.insert(id, SessionState::Opening);
        }
        let torn_down = |manager: &Self, err: LspError| {
            manager.sessions.lock().unwrap().remove(&id);
            send_response(&manager.tx, err.to_response(id));
            err
        };

        let mut command = Command::new(program);
        command.args(args);
        if let Some(dir) = &cwd_dir {
            command.current_dir(dir);
        }
        for entry in env {
            command.env(&entry.key, &entry.value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Err(torn_down(
                    self,
                    LspError::SpawnFailed(format!("failed to start {program:?}: {err}")),
                ));
            }
        };
        let (Some(stdin), Some(stdout_sink), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err(torn_down(
                self,
                LspError::SpawnFailed("child stdio pipes unavailable".to_string()),
            ));
        };
        let mut stdout = stdout_sink;

        let kill_flag = Arc::new(AtomicU8::new(KILL_NONE));
        let (agg_tx, agg_rx) = sync_channel(self.config.reader_queue_capacity);
        let (input_tx, input_rx) = sync_channel(self.config.input_queue_capacity);
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.insert(
                id,
                SessionState::Live(SessionHandle {
                    kill_flag: Arc::clone(&kill_flag),
                    input_tx,
                }),
            );
        }

        if !send_response(&self.tx, Response::LspSpawned { id }) {
            // Nobody is listening any more; still spawn the threads so
            // the child is reaped (and terminated promptly via the flag).
            kill_flag.store(KILL_CLOSE, Ordering::SeqCst);
        }

        // Writer thread: drains the bounded input queue into the
        // child's stdin. Closing the session drops `stdin`, delivering
        // the EOF that asks a polite server to exit (see the module
        // docs); queued input behind a close request is dropped with it.
        {
            let flag = Arc::clone(&kill_flag);
            thread::spawn(move || {
                let mut stdin = stdin;
                loop {
                    if flag.load(Ordering::SeqCst) != KILL_NONE {
                        break;
                    }
                    match input_rx.recv_timeout(WRITER_POLL_INTERVAL) {
                        Ok(data) => {
                            if stdin.write_all(data.as_bytes()).is_err() || stdin.flush().is_err() {
                                break;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        }

        // Drain (and discard) stderr so a chatty server cannot fill its
        // pipe and deadlock against us.
        thread::spawn(move || {
            let mut stderr = stderr;
            let _ = io::copy(&mut stderr, &mut io::sink());
        });

        // Reader thread: blocks sending into the bounded aggregator
        // queue, which is what propagates backpressure to the server.
        {
            let reader_tx = agg_tx.clone();
            let chunk_size = self.config.reader_chunk_bytes;
            thread::spawn(move || {
                let mut buf = vec![0u8; chunk_size];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => {
                            let _ = reader_tx.send(SessionMsg::Eof);
                            break;
                        }
                        Ok(n) => {
                            if reader_tx.send(SessionMsg::Data(buf[..n].to_vec())).is_err() {
                                break; // aggregator gone; nothing left to report to
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            let _ = reader_tx.send(SessionMsg::Eof);
                            break;
                        }
                    }
                }
            });
        }

        // Waiter thread: polls the child, escalates a requested
        // termination from stdin-EOF to kill after the grace period,
        // and reports the exit code to the aggregator.
        {
            let waiter_tx = agg_tx.clone();
            let flag = Arc::clone(&kill_flag);
            let grace = self.config.shutdown_grace;
            thread::spawn(move || {
                let code = wait_for_child(child, &flag, grace);
                let _ = waiter_tx.send(SessionMsg::Exited(code));
            });
        }

        // Aggregator thread: forwards stdout as `LspData` frames and
        // owns the terminal frame and the registry removal.
        {
            let agg_flag = Arc::clone(&kill_flag);
            let agg_sessions = Arc::clone(&self.sessions);
            let agg_tx_resp = self.tx.clone();
            let drain_grace = self.config.exit_drain_grace;
            thread::spawn(move || {
                run_aggregator(id, agg_rx, agg_tx_resp, agg_flag, agg_sessions, drain_grace);
            });
        }
        // Dropping our handle leaves the three feeder threads as the
        // only senders, so the aggregator sees `Disconnected` once all
        // of them are done.
        drop(agg_tx);
        Ok(())
    }

    /// Queues input bytes for a session's writer thread (the raw bytes
    /// of a wire `LspData`, LSP framing included).
    ///
    /// Fails fast instead of blocking the caller: [`LspError::NotFound`]
    /// when no live session has `id`, [`LspError::InputQueueFull`] when
    /// the bounded input queue is full (the chunk is dropped). Empty
    /// input is a no-op success for a live session.
    pub fn write_data(&self, id: u64, data: &str) -> Result<(), LspError> {
        let input_tx = {
            let sessions = self.sessions.lock().unwrap();
            match sessions.get(&id) {
                Some(SessionState::Live(handle)) => handle.input_tx.clone(),
                _ => return Err(LspError::NotFound(id)),
            }
        };
        if data.is_empty() {
            return Ok(());
        }
        match input_tx.try_send(data.to_string()) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(LspError::InputQueueFull(id)),
            Err(TrySendError::Disconnected(_)) => Err(LspError::NotFound(id)),
        }
    }

    /// Asks a session to terminate (wire `LspClose`). The server's
    /// stdin is closed; it is killed if it does not exit within the
    /// shutdown grace; the stream ends with [`Response::Exit`]. Returns
    /// `false` when no live session has `id`.
    pub fn close(&self, id: u64) -> bool {
        self.signal(id, KILL_CLOSE)
    }

    /// Aborts a session (wire `Cancel` targeting it): the server is
    /// terminated as by [`close`](LspManager::close) and the stream ends
    /// with [`Response::Error`]`/`[`ErrorCode::Cancelled`], unless the
    /// server already finished on its own, in which case its `Exit`
    /// stands. Returns `false` when no live session has `id`.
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

    /// Handles one wire request when it is an LSP request (`LspSpawn`,
    /// `LspData`, `LspClose`), returning `true`. Other requests return
    /// `false` for the caller's own dispatch. Errors from data/close
    /// against unknown sessions have no wire reply by design (protocol
    /// v1 gives those messages no response) and are dropped here; call
    /// the typed methods directly to observe them. `Cancel` targeting an
    /// LSP session is routed by the caller through
    /// [`cancel`](LspManager::cancel) before acknowledging.
    pub fn handle(&self, req: &Request) -> bool {
        match req {
            Request::LspSpawn {
                id,
                program,
                args,
                cwd,
                env,
            } => {
                let _ = self.spawn(*id, program, args, cwd.as_deref(), env);
                true
            }
            Request::LspData { id, data } => {
                let _ = self.write_data(*id, data);
                true
            }
            Request::LspClose { id } => {
                self.close(*id);
                true
            }
            _ => false,
        }
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        // Never leak survivors when the daemon goes away.
        self.shutdown();
    }
}

/// Maps a child [`ExitStatus`] onto the wire `Exit.code`: the exit code
/// normally, or `128 + signo` for a signal-killed child on Unix.
fn exit_code_for_status(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signo) = status.signal() {
            return 128 + signo;
        }
    }
    status.code().unwrap_or(-1)
}

/// The waiter thread's loop: poll the child until it exits, escalating
/// a requested termination once the grace period (during which the
/// writer thread holds stdin closed) expires.
fn wait_for_child(mut child: Child, kill_flag: &AtomicU8, grace: Duration) -> i32 {
    let mut kill_deadline: Option<Instant> = None;
    loop {
        if kill_flag.load(Ordering::SeqCst) != KILL_NONE {
            let deadline = *kill_deadline.get_or_insert_with(|| Instant::now() + grace);
            if Instant::now() >= deadline {
                // SIGKILL on Unix. Errors mean the child is already
                // gone; `try_wait` below reaps it either way. Repeated
                // calls are harmless (the child is dying).
                let _ = child.kill();
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => return exit_code_for_status(status),
            Ok(None) => thread::sleep(POLL_INTERVAL),
            // Unreachable in practice; keep the mapping total so the
            // aggregator still terminates the stream.
            Err(_) => return -1,
        }
    }
}

/// Sends one frame, blocking while the bounded channel is full.
/// Returns `false` only when the receiver has been dropped. (Mirrors
/// `pty::send_response`; duplicated so the two session managers stay
/// independently changeable.)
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

/// The aggregator thread's loop: forward stdout as `LspData` frames
/// (lossy-decoded so split characters survive), and once the child has
/// exited and stdout reached EOF — or the post-exit drain grace expires
/// because a grandchild still holds the pipe — flush the decoder, send
/// exactly one terminal frame, and unregister the session.
fn run_aggregator(
    id: u64,
    rx: Receiver<SessionMsg>,
    tx: SyncSender<Response>,
    kill_flag: Arc<AtomicU8>,
    sessions: Arc<Mutex<HashMap<u64, SessionState>>>,
    drain_grace: Duration,
) {
    let mut decoder = LossyUtf8Decoder::new();
    let mut saw_eof = false;
    let mut exit_code: Option<i32> = None;
    let mut drain_deadline: Option<Instant> = None;
    let mut output_dead = false;

    while !(saw_eof && exit_code.is_some()) {
        if let Some(deadline) = drain_deadline {
            if Instant::now() >= deadline {
                break;
            }
        }
        // Poll in short slices so the drain deadline is honoured even
        // when no further feeder message arrives.
        let wait = match drain_deadline {
            Some(deadline) => deadline.saturating_duration_since(Instant::now()),
            None => Duration::from_millis(50),
        }
        .min(Duration::from_millis(50));
        match rx.recv_timeout(wait) {
            Ok(SessionMsg::Data(bytes)) => {
                let text = decoder.push(&bytes);
                if !text.is_empty() && !send_response(&tx, Response::LspData { id, data: text }) {
                    output_dead = true;
                    break;
                }
            }
            Ok(SessionMsg::Eof) => saw_eof = true,
            Ok(SessionMsg::Exited(code)) => {
                exit_code = Some(code);
                drain_deadline = Some(Instant::now() + drain_grace);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            // Both feeders are gone without reporting (thread panic);
            // fall through to the terminal sequence with what we have.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if output_dead {
        // The consumer is gone; make sure the child is terminated so
        // its waiter reaps it, then just unregister.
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
    let tail = decoder.finish();
    // Unregister before sending the terminal frame so a client that
    // reuses this id as soon as it sees the frame always succeeds, and
    // that frame still precedes the new session's output (causality
    // runs through the client receiving the terminal frame first).
    sessions.lock().unwrap().remove(&id);
    if !tail.is_empty() && !send_response(&tx, Response::LspData { id, data: tail }) {
        return;
    }
    let _ = send_response(&tx, terminal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// A minimal fake language server (python3, present on every macOS
    /// and Linux host the daemon targets): speaks real LSP framing,
    /// answers `initialize` with hover+full-sync capabilities, emits a
    /// `publishDiagnostics` notification on `didOpen`, echoes the URIs
    /// and environment it actually observes in the `hover` result, and
    /// exits 0 on `exit` or stdin EOF.
    #[cfg(unix)]
    const FAKE_LSP_SERVER: &str = r#"#!/usr/bin/env python3
import json, os, sys

def read_msg():
    headers = {}
    line = sys.stdin.buffer.readline()
    if not line:
        return None
    while line not in (b"\r\n", b"\n", b""):
        stripped = line.strip()
        if b":" in stripped:
            key, value = stripped.split(b":", 1)
            headers[key.lower()] = value.strip()
        line = sys.stdin.buffer.readline()
        if not line:
            return None
    length = int(headers.get(b"content-length", b"0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body) if body else {}

def send(obj):
    payload = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(payload) + payload)
    sys.stdout.buffer.flush()

root_uri = None
open_uri = None
while True:
    message = read_msg()
    if message is None:
        break
    method = message.get("method")
    msg_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        root_uri = params.get("rootUri")
        folders = params.get("workspaceFolders") or []
        if folders:
            root_uri = folders[0].get("uri")
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "capabilities": {"textDocumentSync": 1, "hoverProvider": True},
                "serverInfo": {"name": "fake-lsp", "version": "1.0"},
            },
        })
    elif method == "textDocument/didOpen":
        open_uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": open_uri,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 0},
                              "end": {"line": 0, "character": 1}},
                    "severity": 1,
                    "message": "fake diagnostic",
                }],
            },
        })
    elif method == "textDocument/hover":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "contents": {"kind": "plaintext", "value": "fake hover"},
                "rootUri": root_uri,
                "openUri": open_uri,
                "envMark": os.environ.get("KESTREL_LSP_MARK"),
                "cwd": os.getcwd(),
            },
        })
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": msg_id, "result": None})
    elif method == "exit":
        break
"#;

    #[cfg(unix)]
    fn write_fake_server(dir: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("fake-lsp-server.py");
        std::fs::write(&path, FAKE_LSP_SERVER).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[cfg(unix)]
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("kestrel-lsp-{tag}-{}-{nonce}", std::process::id()))
    }

    fn frame(value: &Value) -> String {
        let body = value.to_string();
        format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
    }

    /// Frames received for one session plus the reassembled server
    /// stdout and the JSON messages decoded from it so far.
    #[derive(Default)]
    struct Session {
        frames: Vec<Response>,
        text: String,
    }

    impl Session {
        fn messages(&self) -> Vec<Value> {
            parse_messages(&self.text)
        }

        fn terminal(&self) -> bool {
            self.frames.last().is_some_and(Response::is_terminal)
        }
    }

    fn parse_messages(text: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(end) = rest.find("\r\n\r\n") {
            let header = &rest[..end];
            let Some(len_line) = header
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
            else {
                break;
            };
            let Ok(len) = len_line.split(':').nth(1).unwrap().trim().parse::<usize>() else {
                break;
            };
            let body_start = end + 4;
            if rest.len() < body_start + len {
                break;
            }
            match serde_json::from_str(&rest[body_start..body_start + len]) {
                Ok(value) => out.push(value),
                Err(_) => break,
            }
            rest = &rest[body_start + len..];
        }
        out
    }

    fn pump_until(
        rx: &Receiver<Response>,
        session: &mut Session,
        id: u64,
        done: impl Fn(&Session) -> bool,
    ) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(session) {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for session {id}; frames={:?} text={:?}",
                session.frames,
                session.text
            );
            match rx.recv_timeout(deadline - now) {
                Ok(frame) if frame.id() == id => {
                    if let Response::LspData { data, .. } = &frame {
                        session.text.push_str(data);
                    }
                    session.frames.push(frame);
                }
                Ok(_) => {}
                Err(err) => panic!(
                    "waiting for session {id}: {err}; frames={:?}",
                    session.frames
                ),
            }
        }
    }

    fn recv_one(rx: &Receiver<Response>) -> Response {
        rx.recv_timeout(TIMEOUT)
            .expect("timed out waiting for an lsp frame")
    }

    #[test]
    fn config_is_sanitized() {
        let (tx, _rx) = sync_channel(1);
        let manager = LspManager::with_config(
            tx,
            LspConfig {
                max_sessions: 0,
                reader_chunk_bytes: 0,
                reader_queue_capacity: 0,
                input_queue_capacity: 0,
                shutdown_grace: Duration::ZERO,
                exit_drain_grace: Duration::ZERO,
            },
        );
        let config = manager.config();
        assert_eq!(config.max_sessions, 1);
        assert_eq!(config.reader_chunk_bytes, 1);
        assert_eq!(config.reader_queue_capacity, 1);
        assert_eq!(config.input_queue_capacity, 1);
    }

    #[test]
    fn unknown_session_operations_fail_cleanly() {
        let (tx, _rx) = sync_channel(4);
        let manager = LspManager::new(tx);
        assert_eq!(manager.write_data(9, "x"), Err(LspError::NotFound(9)));
        assert!(!manager.close(9));
        assert!(!manager.cancel(9));
        assert!(!manager.contains(9));
        assert_eq!(manager.running_count(), 0);
        // Non-LSP requests are not this manager's business.
        assert!(!manager.handle(&Request::Exec {
            id: 1,
            program: "ls".to_string(),
            args: vec![],
            cwd: None,
            env: vec![],
            stdin: None,
            timeout_ms: None,
        }));
        assert_eq!(
            LspError::DuplicateId(1).error_code(),
            ErrorCode::InvalidInput
        );
        assert_eq!(LspError::NotFound(1).error_code(), ErrorCode::NotFound);
        assert_eq!(
            LspError::SpawnFailed("x".into()).error_code(),
            ErrorCode::Io
        );
    }

    #[test]
    fn empty_program_is_a_terminal_spawn_error() {
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        assert!(matches!(
            manager.spawn(3, "", &[], None, &[]),
            Err(LspError::SpawnFailed(_))
        ));
        assert!(matches!(
            recv_one(&rx),
            Response::Error {
                id: 3,
                code: ErrorCode::Io,
                ..
            }
        ));
        assert_eq!(manager.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn fake_server_handshake_didopen_hover_and_clean_exit() {
        let dir = temp_dir("handshake");
        let program = write_fake_server(&dir);
        let root_uri = format!("file://{}", dir.display());
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        manager
            .spawn(
                1,
                &program,
                &[],
                Some(dir.to_str().unwrap()),
                &[EnvEntry {
                    key: "KESTREL_LSP_MARK".to_string(),
                    value: "from-request-env".to_string(),
                }],
            )
            .unwrap();
        assert!(manager.contains(1));

        let mut session = Session::default();
        pump_until(&rx, &mut session, 1, |s| {
            matches!(s.frames.first(), Some(Response::LspSpawned { id: 1 }))
        });

        // initialize -> result with the server's capabilities.
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "processId": null,
                        "rootUri": root_uri,
                        "capabilities": {},
                        "workspaceFolders": [{ "uri": root_uri, "name": "ws" }],
                    },
                })),
            )
            .unwrap();
        pump_until(&rx, &mut session, 1, |s| {
            s.messages().iter().any(|m| m["id"] == 1)
        });
        let init = session
            .messages()
            .into_iter()
            .find(|m| m["id"] == 1)
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "fake-lsp");
        assert_eq!(init["result"]["capabilities"]["hoverProvider"], true);

        // initialized + didOpen -> publishDiagnostics notification
        // carrying the exact URI the client opened.
        let open_uri = format!("{root_uri}/src/main.rs");
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "method": "initialized", "params": {},
                })),
            )
            .unwrap();
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "method": "textDocument/didOpen",
                    "params": { "textDocument": {
                        "uri": open_uri, "languageId": "rust",
                        "version": 1, "text": "fn main() {}\n",
                    } },
                })),
            )
            .unwrap();
        pump_until(&rx, &mut session, 1, |s| {
            s.messages()
                .iter()
                .any(|m| m["method"] == "textDocument/publishDiagnostics")
        });
        let diag = session
            .messages()
            .into_iter()
            .find(|m| m["method"] == "textDocument/publishDiagnostics")
            .unwrap();
        assert_eq!(diag["params"]["uri"], open_uri);
        assert_eq!(
            diag["params"]["diagnostics"][0]["message"],
            "fake diagnostic"
        );

        // hover -> the server echoes what it observed: rootUri from
        // initialize, the opened URI, the request env, and its cwd —
        // proving spawn args/env/cwd reached the process.
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover",
                    "params": {
                        "textDocument": { "uri": open_uri },
                        "position": { "line": 0, "character": 0 },
                    },
                })),
            )
            .unwrap();
        pump_until(&rx, &mut session, 1, |s| {
            s.messages().iter().any(|m| m["id"] == 2)
        });
        let hover = session
            .messages()
            .into_iter()
            .find(|m| m["id"] == 2)
            .unwrap();
        assert_eq!(hover["result"]["rootUri"], root_uri);
        assert_eq!(hover["result"]["openUri"], open_uri);
        assert_eq!(hover["result"]["envMark"], "from-request-env");
        // `getcwd()` resolves symlinks (macOS reports /private/var/…),
        // so compare against the canonicalized directory.
        assert_eq!(
            hover["result"]["cwd"].as_str().unwrap(),
            std::fs::canonicalize(&dir).unwrap().to_str().unwrap()
        );

        // shutdown + exit -> the server exits itself; LspClose then
        // ends the stream with Exit 0 and exactly one terminal frame.
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null,
                })),
            )
            .unwrap();
        manager
            .write_data(
                1,
                &frame(&json!({
                    "jsonrpc": "2.0", "method": "exit",
                })),
            )
            .unwrap();
        assert!(manager.close(1));
        pump_until(&rx, &mut session, 1, Session::terminal);
        assert!(matches!(
            session.frames.last(),
            Some(Response::Exit { id: 1, code: 0 })
        ));
        assert_eq!(
            session.frames.iter().filter(|f| f.is_terminal()).count(),
            1,
            "exactly one terminal frame: {:?}",
            session.frames
        );
        assert_eq!(manager.running_count(), 0);
        assert_eq!(manager.write_data(1, "x"), Err(LspError::NotFound(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_failure_error_is_reported_and_id_is_reusable() {
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        let err = manager
            .spawn(5, "/nonexistent/kestrel-no-lsp-server", &[], None, &[])
            .unwrap_err();
        assert!(matches!(err, LspError::SpawnFailed(_)), "{err:?}");
        assert!(matches!(
            recv_one(&rx),
            Response::Error {
                id: 5,
                code: ErrorCode::Io,
                ..
            }
        ));
        // The failed spawn leaves no session behind: the id reopens.
        let dir = temp_dir("reuse");
        let program = write_fake_server(&dir);
        manager.spawn(5, &program, &[], None, &[]).unwrap();
        assert!(manager.close(5));
        let mut session = Session::default();
        pump_until(&rx, &mut session, 5, Session::terminal);
        assert!(matches!(
            session.frames.last(),
            Some(Response::Exit { id: 5, .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_cwd_outside_roots_is_forbidden_and_relative_cwd_resolves_under_root() {
        // Regression: the daemon gated LspSpawn cwds against --root
        // but spawned with the raw client string, so "." landed in
        // the daemon's cwd and symlink tricks escaped. The manager
        // now resolves and spawns in the resolved path.
        let base = temp_dir("lsp-roots");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let roots = Arc::new(RootSet::new([root.clone()]).unwrap());
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::with_config_and_roots(tx, LspConfig::default(), roots);

        let err = manager
            .spawn(7, "/bin/pwd", &[], Some(outside.to_str().unwrap()), &[])
            .unwrap_err();
        assert!(matches!(err, LspError::Forbidden(_)), "{err:?}");
        assert!(matches!(
            recv_one(&rx),
            Response::Error {
                id: 7,
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        assert_eq!(manager.running_count(), 0);

        // The id was not consumed; a relative cwd resolves under
        // the root (here "." is the root itself, not the daemon's
        // process cwd).
        manager.spawn(7, "/bin/pwd", &[], Some("."), &[]).unwrap();
        let mut session = Session::default();
        pump_until(&rx, &mut session, 7, Session::terminal);
        let data: String = session
            .frames
            .iter()
            .filter_map(|f| match f {
                Response::LspData { data, .. } => Some(data.as_str()),
                _ => None,
            })
            .collect();
        let expected = std::fs::canonicalize(&root).unwrap();
        assert!(
            data.contains(expected.to_str().unwrap()),
            "pwd output {data:?} must contain root {}",
            expected.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_id_is_rejected_without_disturbing_the_session() {
        let dir = temp_dir("dup");
        let program = write_fake_server(&dir);
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        manager.spawn(1, &program, &[], None, &[]).unwrap();
        assert_eq!(
            manager.spawn(1, &program, &[], None, &[]),
            Err(LspError::DuplicateId(1))
        );
        let mut session = Session::default();
        // Drain until the terminal Error for the *attempted* open; the
        // live session must survive it (its stdout stays pipeable).
        pump_until(&rx, &mut session, 1, |s| {
            s.frames.iter().any(|f| {
                matches!(
                    f,
                    Response::Error {
                        code: ErrorCode::InvalidInput,
                        ..
                    }
                )
            })
        });
        assert!(manager.contains(1));
        assert!(manager.close(1));
        // Not `Session::terminal`: the duplicate-spawn Error above is
        // also terminal-typed, so wait specifically for the live
        // session's Exit.
        pump_until(&rx, &mut session, 1, |s| {
            s.frames
                .iter()
                .any(|f| matches!(f, Response::Exit { id: 1, .. }))
        });
        assert!(matches!(
            session.frames.last(),
            Some(Response::Exit { id: 1, .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn close_terminates_a_silent_server_with_exit() {
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        manager
            .spawn(1, "/bin/sleep", &["30".to_string()], None, &[])
            .unwrap();
        let opened = recv_one(&rx);
        assert!(matches!(opened, Response::LspSpawned { id: 1 }));
        assert!(manager.close(1));
        let mut session = Session::default();
        pump_until(&rx, &mut session, 1, Session::terminal);
        // EOF on stdin does not stop `sleep`; the grace escalation
        // kills it: SIGKILL reports 137.
        assert!(
            matches!(
                session.frames.last(),
                Some(Response::Exit { id: 1, code: 137 })
            ),
            "{:?}",
            session.frames.last()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_ends_the_stream_with_cancelled_error() {
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        manager
            .spawn(1, "/bin/sleep", &["30".to_string()], None, &[])
            .unwrap();
        assert!(manager.cancel(1));
        let mut session = Session::default();
        pump_until(&rx, &mut session, 1, Session::terminal);
        assert!(matches!(
            session.frames.last(),
            Some(Response::Error {
                id: 1,
                code: ErrorCode::Cancelled,
                ..
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn handle_routes_lsp_requests_only() {
        let dir = temp_dir("handle");
        let program = write_fake_server(&dir);
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::new(tx);
        assert!(manager.handle(&Request::LspSpawn {
            id: 3,
            program: program.clone(),
            args: vec![],
            cwd: None,
            env: vec![],
        }));
        assert!(manager.handle(&Request::LspData {
            id: 3,
            data: frame(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "rootUri": null, "capabilities": {} },
            })),
        }));
        let mut session = Session::default();
        pump_until(&rx, &mut session, 3, |s| {
            s.messages().iter().any(|m| m["id"] == 1)
        });
        assert!(manager.handle(&Request::LspClose { id: 3 }));
        pump_until(&rx, &mut session, 3, Session::terminal);
        assert!(matches!(
            session.frames.last(),
            Some(Response::Exit { id: 3, .. })
        ));
        // Data to the finished session is handled (dropped) too.
        assert!(manager.handle(&Request::LspData {
            id: 3,
            data: "late".to_string(),
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn session_cap_is_enforced() {
        let (tx, rx) = sync_channel(64);
        let manager = LspManager::with_config(
            tx,
            LspConfig {
                max_sessions: 1,
                ..LspConfig::default()
            },
        );
        manager
            .spawn(1, "/bin/sleep", &["30".to_string()], None, &[])
            .unwrap();
        assert_eq!(
            manager.spawn(2, "/bin/sleep", &["30".to_string()], None, &[]),
            Err(LspError::TooManySessions { max: 1 })
        );
        assert!(matches!(recv_one(&rx), Response::LspSpawned { id: 1 }));
        assert!(matches!(
            recv_one(&rx),
            Response::Error {
                id: 2,
                code: ErrorCode::Internal,
                ..
            }
        ));
        assert!(manager.close(1));
        let mut session = Session::default();
        pump_until(&rx, &mut session, 1, Session::terminal);
    }
}
