//! SSH byte carrier C ABI for the Swift shell (wave 2B).
//!
//! Design: `docs/remote-security-design.md` in the shell repo, §2. The
//! carrier sits *below* the frame layer, behind the shell's existing
//! `RemoteFrameChannel` seam: framed protocol bytes ride one russh
//! session channel that `exec`s `kestrel-remote --stdio`, and neither
//! side's handshake/framing code changes. Unlike [`crate::remote`]
//! (a pure frame bridge that performs no I/O), this module owns the
//! connection: a dedicated runtime thread runs a current-thread tokio
//! runtime, connects with public-key auth, resolves the daemon path,
//! execs the daemon, fires `ready`, then pumps raw bytes both ways.
//! Daemon stderr is never forwarded as data: a bounded tail (16 KiB,
//! mirroring `DaemonChannel`) is folded into the terminal close
//! reason so "daemon exited at startup" is diagnosable.
//!
//! # Host keys
//!
//! The carrier never auto-accepts a host key in core. Two modes:
//!
//! - **Pinned** (`expected_fingerprint` non-null at open): the
//!   presented key is compared in-core against the pin the shell
//!   already verified. Match accepts silently; mismatch is a hard
//!   [`KestrelRemoteSshFailureKind::HostKeyChanged`] failure and the
//!   prompt callback is never invoked.
//! - **Unknown host** (no pin): the handshake pauses (up to
//!   [`HOST_KEY_PROMPT_TIMEOUT_SECS`]) while the shell presents its
//!   trust sheet; [`kestrel_remote_ssh_host_key_decide`] answers.
//!   Expiry is a rejection (fail closed), which also covers the app
//!   being backgrounded mid-prompt: the deadline passes while the
//!   process is suspended and the connect fails on resume.
//!
//! # Threading contract
//!
//! - `open` returns immediately; the runtime thread does the work.
//! - Callbacks run on the carrier runtime thread. Their byte/string
//!   arguments are valid only for the call: the shell copies before
//!   returning (same contract as `KestrelRemoteEventCallback`).
//! - Callbacks must not block and must not call
//!   [`kestrel_remote_ssh_close`] on the same handle. Re-entrant
//!   `send`/`decide` from a callback is safe (`send` is a bounded
//!   try-send; `decide` only completes a oneshot-style slot).
//! - `send` and `host_key_decide` are callable from any thread.
//!   `close` is callable from any thread *except* a carrier callback
//!   thread. Callbacks are never invoked after `close` returns.
//! - Exactly one terminal `close` callback fires per handle. A null
//!   reason means the shell itself closed the handle (clean local
//!   shutdown); every other path carries a human-readable reason,
//!   also available from [`kestrel_remote_ssh_last_error`], with the
//!   typed [`KestrelRemoteSshFailureKind`] from
//!   [`kestrel_remote_ssh_failure_kind`].
//! - Everything passed to `open` is copied (host, username, identity
//!   PEM, passphrase, paths, roots). The PEM is parsed once via
//!   `Identity::from_openssh` and the buffer dropped; it is never
//!   retained or logged. `send` copies its bytes into the bounded
//!   queue (copy-or-lose: after `send` returns the caller may reuse
//!   its buffer).

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use kestrel_remote::client::{
    daemon_path as resolve_daemon_path, daemon_start_command, BootstrapConfig, ConnectionConfig,
    Error as ClientError, HostKeyVerifier, Identity, SshConnection, DEFAULT_CONNECT_TIMEOUT,
};
use russh::keys::{HashAlg, PublicKey};
use russh::ChannelMsg;

use crate::{
    guard, guard_status, optional_string, required_string, string_out, KestrelStatus, KestrelString,
};

/// How long an unknown-host-key prompt may wait for the shell's
/// decision before the connect fails closed (design §2.5.3).
pub const HOST_KEY_PROMPT_TIMEOUT_SECS: u64 = 120;

/// Bounded outbound queue depth (frames), mirroring the git
/// transport's 64-deep bridges. A full queue reports
/// [`KestrelStatus::WouldBlock`]; it never blocks the caller.
const SEND_QUEUE_CAPACITY: usize = 64;

/// Bounded daemon-stderr tail folded into the close reason,
/// mirroring `DaemonChannel`'s `MAX_DIAGNOSTIC_STDERR`.
const MAX_DIAGNOSTIC_STDERR: usize = 16 * 1024;

/// Upper bound `close` waits for the runtime thread to retire. The
/// runtime is designed to exit promptly on shutdown in every phase
/// (connect/probe/exec/pump all race the shutdown signal), so this
/// bound is a backstop against a wedged peer, never the plan.
const CLOSE_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Receives inbound carrier bytes (daemon stdout) on the runtime
/// thread. `data`/`len` are valid only for the call.
pub type KestrelRemoteSshDataCallback = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>;

/// Fires once the session channel is exec'ing the daemon and queued
/// frames will flow.
pub type KestrelRemoteSshReadyCallback = Option<unsafe extern "C" fn(*mut c_void)>;

/// Fires exactly once when the carrier reaches its terminal state.
/// `reason` is a NUL-terminated string valid only for the call, or
/// null when the shell closed the handle itself.
pub type KestrelRemoteSshCloseCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

/// Presents an unknown host key for a trust decision. Invoked on the
/// runtime thread during the handshake; the shell must answer with
/// [`kestrel_remote_ssh_host_key_decide`] (from any thread) within
/// [`HOST_KEY_PROMPT_TIMEOUT_SECS`]. `fingerprint_sha256_b64` carries
/// no `SHA256:` prefix and no `=` padding; `key_type` is the OpenSSH
/// algorithm name (e.g. `ssh-ed25519`).
pub type KestrelRemoteSshHostKeyCallback = Option<
    unsafe extern "C" fn(*mut c_void, u64, *const c_char, u16, *const c_char, *const c_char),
>;

/// Typed terminal-failure classification for a carrier handle.
/// Read with [`kestrel_remote_ssh_failure_kind`]; `NoFailure` while
/// the carrier is live or closed cleanly by the shell. Discriminants
/// are part of the C ABI: append only. (Variant names share the C
/// namespace, so `NoFailure` rather than a colliding `None`.)
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelRemoteSshFailureKind {
    /// No failure (live, or locally closed).
    NoFailure = 0,
    /// The server rejected the public key.
    AuthFailed = 1,
    /// A pinned host key did not match the presented key. Hard
    /// failure: never auto-trusted, never prompted.
    HostKeyChanged = 2,
    /// The user (or a racing close) rejected an unknown host key.
    HostKeyRejected = 3,
    /// No host-key decision arrived within the prompt timeout.
    HostKeyPromptTimeout = 4,
    /// The connect/handshake exceeded its timeout.
    Timeout = 5,
    /// The host could not be reached (TCP/russh transport failure).
    Unreachable = 6,
    /// The daemon channel ended (exit status and/or stderr tail in
    /// the close reason).
    DaemonExited = 7,
    /// Anything else (including a null handle passed to the getter).
    Other = 8,
}

impl KestrelRemoteSshFailureKind {
    fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::NoFailure,
            1 => Self::AuthFailed,
            2 => Self::HostKeyChanged,
            3 => Self::HostKeyRejected,
            4 => Self::HostKeyPromptTimeout,
            5 => Self::Timeout,
            6 => Self::Unreachable,
            7 => Self::DaemonExited,
            8 => Self::Other,
            _ => return None,
        })
    }
}

/// Opaque carrier handle created by [`kestrel_remote_ssh_open`] and
/// released by [`kestrel_remote_ssh_close`]; never construct or
/// inspect one directly.
pub struct KestrelRemoteSsh {
    shared: Arc<Shared>,
    send_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// The four callback slots plus their caller-owned user-data pointers
/// (stored as addresses so the set is `Send` — the shell keeps the
/// pointees alive until `close` returns, per the module contract).
#[derive(Clone, Copy, Default)]
struct CallbackSet {
    host_key: KestrelRemoteSshHostKeyCallback,
    host_key_user_data: usize,
    data: KestrelRemoteSshDataCallback,
    data_user_data: usize,
    ready: KestrelRemoteSshReadyCallback,
    ready_user_data: usize,
    close: KestrelRemoteSshCloseCallback,
    close_user_data: usize,
}

/// State shared between the FFI entry points (any thread), the russh
/// handshake (verifier), and the runtime thread.
struct Shared {
    callbacks: CallbackSet,
    /// Shell `close` has begun: data/ready/host-key callbacks stop.
    closed: AtomicBool,
    /// The terminal close callback has fired (exactly-once guard).
    close_fired: AtomicBool,
    /// Serializes callback invocation against `close`'s drain, so a
    /// callback in flight when `close` runs finishes before `close`
    /// returns, and none can start afterwards.
    callback_lock: Mutex<()>,
    last_error: Mutex<String>,
    failure_kind: AtomicI32,
    /// Normalized expected fingerprint (bare base64, no padding), or
    /// `None` for first-use prompting.
    pinned: Option<String>,
    prompt_timeout: Duration,
    /// Pending unknown-host decisions: request id → answer slot.
    pending_prompts: Mutex<HashMap<u64, mpsc::Sender<bool>>>,
    next_request_id: AtomicU64,
    host: String,
    port: u16,
}

impl Shared {
    fn new(
        callbacks: CallbackSet,
        pinned: Option<String>,
        prompt_timeout: Duration,
        host: String,
        port: u16,
    ) -> Self {
        Shared {
            callbacks,
            closed: AtomicBool::new(false),
            close_fired: AtomicBool::new(false),
            callback_lock: Mutex::new(()),
            last_error: Mutex::new(String::new()),
            failure_kind: AtomicI32::new(KestrelRemoteSshFailureKind::NoFailure as i32),
            pinned,
            prompt_timeout,
            pending_prompts: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            host,
            port,
        }
    }

    /// Records the first failure only: the verifier often classifies
    /// a rejection precisely (changed/timeout) before the generic
    /// connect error reaches the runtime thread.
    fn set_failure(&self, kind: KestrelRemoteSshFailureKind, message: String) {
        let none = KestrelRemoteSshFailureKind::NoFailure as i32;
        if self
            .failure_kind
            .compare_exchange(none, kind as i32, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if let Ok(mut slot) = self.last_error.lock() {
                *slot = message;
            }
        }
    }

    fn failure_kind(&self) -> KestrelRemoteSshFailureKind {
        KestrelRemoteSshFailureKind::from_i32(self.failure_kind.load(Ordering::SeqCst))
            .unwrap_or(KestrelRemoteSshFailureKind::Other)
    }

    fn last_error(&self) -> String {
        self.last_error
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Answers a pending prompt. Returns false when the id is unknown
    /// (already decided, timed out, or never issued).
    fn decide(&self, request_id: u64, trusted: bool) -> bool {
        let sender = self
            .pending_prompts
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&request_id));
        match sender {
            Some(sender) => sender.send(trusted).is_ok(),
            None => false,
        }
    }

    fn remove_pending(&self, request_id: u64) {
        if let Ok(mut pending) = self.pending_prompts.lock() {
            pending.remove(&request_id);
        }
    }

    /// Drops every pending prompt slot, unblocking a verifier that is
    /// waiting on `close`.
    fn cancel_pending_prompts(&self) {
        if let Ok(mut pending) = self.pending_prompts.lock() {
            pending.clear();
        }
    }

    fn invoke_data(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(callback) = self.callbacks.data else {
            return;
        };
        let _guard = self.callback_lock.lock();
        if self.closed.load(Ordering::SeqCst) || self.close_fired.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: the shell guarantees `user_data` stays valid until
        // close returns; `bytes` outlives the call.
        unsafe {
            callback(
                self.callbacks.data_user_data as *mut c_void,
                bytes.as_ptr(),
                bytes.len(),
            )
        }
    }

    fn invoke_ready(&self) {
        let Some(callback) = self.callbacks.ready else {
            return;
        };
        let _guard = self.callback_lock.lock();
        if self.closed.load(Ordering::SeqCst) || self.close_fired.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: user-data validity is the caller's contract (above).
        unsafe { callback(self.callbacks.ready_user_data as *mut c_void) }
    }

    /// Invokes the host-key callback. Returns false when suppressed
    /// (closed already, or no callback registered) so the verifier
    /// rejects without waiting.
    fn invoke_host_key(&self, request_id: u64, fingerprint_b64: &str, key_type: &str) -> bool {
        let Some(callback) = self.callbacks.host_key else {
            return false;
        };
        let Ok(host_c) = CString::new(self.host.as_str()) else {
            return false;
        };
        let Ok(fingerprint_c) = CString::new(fingerprint_b64) else {
            return false;
        };
        let Ok(key_type_c) = CString::new(key_type) else {
            return false;
        };
        let _guard = self.callback_lock.lock();
        if self.closed.load(Ordering::SeqCst) || self.close_fired.load(Ordering::SeqCst) {
            return false;
        }
        // SAFETY: user-data validity is the caller's contract; the
        // CStrings outlive the call.
        unsafe {
            callback(
                self.callbacks.host_key_user_data as *mut c_void,
                request_id,
                host_c.as_ptr(),
                self.port,
                fingerprint_c.as_ptr(),
                key_type_c.as_ptr(),
            )
        };
        true
    }

    /// Fires the terminal close callback exactly once. Unlike the
    /// other callbacks this one is *expected* on the local-close
    /// path (with a null reason), so it is not gated on `closed` —
    /// only on `close_fired`. The runtime fires it before exiting,
    /// and `close` joins the runtime (bounded) before returning, so
    /// in practice it lands before `close` returns; the
    /// `closed`-gate above keeps every other callback out after
    /// `close` has begun even if a join ever timed out.
    fn fire_close(&self, reason: Option<&str>) {
        if self.close_fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(callback) = self.callbacks.close else {
            return;
        };
        let reason_c = reason.and_then(|r| CString::new(r).ok());
        let _guard = self.callback_lock.lock();
        // SAFETY: user-data validity is the caller's contract; the
        // reason CString (when present) outlives the call.
        unsafe {
            callback(
                self.callbacks.close_user_data as *mut c_void,
                reason_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
    }
}

/// SHA-256 fingerprint, bare base64 (no `SHA256:` prefix, no padding)
/// — the form the shell's pin store and prompt sheet use.
fn fingerprint_of(key: &PublicKey) -> String {
    let rendered = key.fingerprint(HashAlg::Sha256).to_string();
    normalize_fingerprint(rendered.strip_prefix("SHA256:").unwrap_or(&rendered))
}

/// Normalizes a fingerprint for stored/pinned comparison: trims
/// whitespace, an optional `SHA256:` prefix, and `=` padding.
fn normalize_fingerprint(raw: &str) -> String {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix("SHA256:").unwrap_or(trimmed);
    bare.trim_end_matches('=').to_string()
}

/// Display name for the prompt sheet: the canonical OpenSSH
/// algorithm (`ssh-rsa` even when a hash variant was negotiated).
fn key_type_name(key: &PublicKey) -> String {
    if key.algorithm().is_rsa() {
        "ssh-rsa".to_string()
    } else {
        key.algorithm().to_string()
    }
}

/// [`HostKeyVerifier`] bridging russh's synchronous check to the
/// shell: pinned match/mismatch in-core, unknown hosts prompted via
/// the callback with a bounded wait. The wait blocks the handshake
/// task on the runtime thread — nothing else needs that thread while
/// the user decides, and the precedent is the git transport's
/// synchronous `SshAuthProvider::check_host_key` called from its
/// async handler. The decision itself arrives from any thread via
/// [`Shared::decide`].
struct CarrierVerifier {
    shared: Arc<Shared>,
}

impl HostKeyVerifier for CarrierVerifier {
    fn verify(&self, _host: &str, _port: u16, key: &PublicKey) -> Result<bool, ClientError> {
        let fingerprint = fingerprint_of(key);
        if let Some(pinned) = &self.shared.pinned {
            if fingerprint == *pinned {
                return Ok(true);
            }
            self.shared.set_failure(
                KestrelRemoteSshFailureKind::HostKeyChanged,
                format!(
                    "host key changed: presented SHA256:{fingerprint}, recorded SHA256:{pinned}"
                ),
            );
            return Err(ClientError::HostKeyChanged {
                fingerprint,
                line: 0,
            });
        }
        if self.shared.callbacks.host_key.is_none() {
            return Ok(false);
        }
        let request_id = self.shared.next_request_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel::<bool>();
        if let Ok(mut pending) = self.shared.pending_prompts.lock() {
            pending.insert(request_id, sender);
        }
        if !self
            .shared
            .invoke_host_key(request_id, &fingerprint, &key_type_name(key))
        {
            self.shared.remove_pending(request_id);
            return Ok(false);
        }
        let outcome = receiver.recv_timeout(self.shared.prompt_timeout);
        self.shared.remove_pending(request_id);
        match outcome {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.shared.set_failure(
                    KestrelRemoteSshFailureKind::HostKeyRejected,
                    format!("host key rejected (SHA256:{fingerprint})"),
                );
                Ok(false)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.shared.set_failure(
                    KestrelRemoteSshFailureKind::HostKeyPromptTimeout,
                    format!("timed out waiting for host-key confirmation (SHA256:{fingerprint})"),
                );
                Ok(false)
            }
            // Slot dropped by `close` while waiting: reject quietly;
            // the close callback (null reason) is already on its way.
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(false),
        }
    }
}

/// Everything the runtime thread needs, already owned/copied.
struct CarrierConfig {
    connection: ConnectionConfig,
    daemon_path: Option<String>,
    roots: Vec<String>,
}

enum BodyOutcome {
    /// The daemon ended the channel (peer close/EOF).
    PeerClosed {
        exit_status: Option<u32>,
        stderr: Vec<u8>,
    },
    /// A setup or transport failure before/without a clean peer end.
    Failed(ClientError),
}

/// Runs the carrier on the calling (runtime) thread's current-thread
/// tokio runtime: connect → resolve daemon path → exec → ready →
/// pump. The whole body races the shutdown signal, so a local close
/// retires the thread promptly from any phase.
async fn run_body(
    shared: Arc<Shared>,
    config: CarrierConfig,
    mut send_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> BodyOutcome {
    let conn = match SshConnection::connect(&config.connection).await {
        Ok(conn) => conn,
        Err(e) => return BodyOutcome::Failed(e),
    };
    let path = match &config.daemon_path {
        Some(path) => path.clone(),
        None => match resolve_daemon_path(&conn, &BootstrapConfig::default()).await {
            Ok(path) => path,
            Err(e) => {
                conn.disconnect().await;
                return BodyOutcome::Failed(e);
            }
        },
    };
    let mut session = match conn.open_session().await {
        Ok(session) => session,
        Err(e) => {
            conn.disconnect().await;
            return BodyOutcome::Failed(e);
        }
    };
    let start_cmd = daemon_start_command(&path, &config.roots);
    if let Err(e) = session.exec(false, start_cmd.as_bytes()).await {
        conn.disconnect().await;
        return BodyOutcome::Failed(ClientError::Russh(e));
    }
    shared.invoke_ready();

    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_status: Option<u32> = None;
    loop {
        tokio::select! {
            msg = session.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        shared.invoke_data(&data);
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        stderr.extend_from_slice(&data);
                        if stderr.len() > MAX_DIAGNOSTIC_STDERR {
                            let excess = stderr.len() - MAX_DIAGNOSTIC_STDERR;
                            stderr.drain(..excess);
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: status }) => {
                        exit_status = Some(status);
                    }
                    Some(ChannelMsg::Eof) => {}
                    Some(ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
            bytes = send_rx.recv() => {
                match bytes {
                    Some(bytes) => {
                        if session.data(Cursor::new(bytes)).await.is_err() {
                            break;
                        }
                    }
                    // Sender dropped without close (should not happen:
                    // the handle owns a sender until freed by close).
                    None => break,
                }
            }
        }
    }
    conn.disconnect().await;
    BodyOutcome::PeerClosed {
        exit_status,
        stderr,
    }
}

/// Classifies a client-transport error for the failure-kind getter
/// and the close reason. A verifier-recorded failure (changed /
/// rejected / prompt-timeout) keeps its precise kind — `set_failure`
/// is first-wins — while its message wins over this generic one.
fn classify(shared: &Shared, error: &ClientError) -> (KestrelRemoteSshFailureKind, String) {
    let (kind, message) = match error {
        ClientError::AuthFailed => (KestrelRemoteSshFailureKind::AuthFailed, error.to_string()),
        ClientError::HostKeyRejected { fingerprint } => (
            KestrelRemoteSshFailureKind::HostKeyRejected,
            format!("unknown host key rejected (SHA256:{fingerprint})"),
        ),
        ClientError::HostKeyChanged { fingerprint, .. } => {
            let recorded = match &shared.pinned {
                Some(pinned) => format!(", recorded SHA256:{pinned}"),
                None => String::new(),
            };
            (
                KestrelRemoteSshFailureKind::HostKeyChanged,
                format!("host key changed: presented SHA256:{fingerprint}{recorded}"),
            )
        }
        ClientError::Timeout | ClientError::DeadlineExceeded { .. } => {
            (KestrelRemoteSshFailureKind::Timeout, error.to_string())
        }
        ClientError::Io(_) | ClientError::Russh(_) => {
            (KestrelRemoteSshFailureKind::Unreachable, error.to_string())
        }
        ClientError::RemoteCommand { .. } | ClientError::Closed => {
            (KestrelRemoteSshFailureKind::DaemonExited, error.to_string())
        }
        _ => (KestrelRemoteSshFailureKind::Other, error.to_string()),
    };
    shared.set_failure(kind, message.clone());
    (kind, shared.last_error())
}

/// Parses the roots JSON argument: null/empty means no roots;
/// anything else must be a JSON array of strings.
fn parse_roots_json(roots_json: Option<String>) -> Option<Vec<String>> {
    let Some(text) = roots_json else {
        return Some(Vec::new());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(trimmed).ok()
}

/// Builds a live handle and spawns its runtime thread.
fn spawn_carrier(
    shared: Arc<Shared>,
    config: CarrierConfig,
) -> (
    tokio::sync::mpsc::Sender<Vec<u8>>,
    tokio::sync::watch::Sender<bool>,
    std::thread::JoinHandle<()>,
) {
    let (send_tx, send_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(SEND_QUEUE_CAPACITY);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let thread_shared = Arc::clone(&shared);
    let join = std::thread::Builder::new()
        .name("kestrel-remote-ssh".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    thread_shared.set_failure(
                        KestrelRemoteSshFailureKind::Other,
                        format!("ssh runtime: {e}"),
                    );
                    thread_shared.fire_close(Some(&thread_shared.last_error()));
                    return;
                }
            };
            runtime.block_on(async move {
                let body = run_body(Arc::clone(&thread_shared), config, send_rx);
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        thread_shared.fire_close(None);
                    }
                    outcome = body => {
                        match outcome {
                            BodyOutcome::PeerClosed { exit_status, stderr } => {
                                let stderr_text = String::from_utf8_lossy(&stderr).into_owned();
                                let mut message = String::from("kestrel-remote closed the SSH channel");
                                if let Some(status) = exit_status {
                                    message.push_str(&format!(" (exit status {status})"));
                                }
                                if !stderr_text.trim().is_empty() {
                                    message.push_str(&format!(": {}", stderr_text.trim()));
                                }
                                thread_shared.set_failure(
                                    KestrelRemoteSshFailureKind::DaemonExited,
                                    message.clone(),
                                );
                                thread_shared.fire_close(Some(&message));
                            }
                            BodyOutcome::Failed(error) => {
                                let (_, message) = classify(&thread_shared, &error);
                                thread_shared.fire_close(Some(&message));
                            }
                        }
                    }
                }
            });
        })
        .expect("spawn carrier runtime thread");
    (send_tx, shutdown_tx, join)
}

/// Inner open: validates/copies every argument, parses the identity
/// once, and spawns the carrier. `None` means an argument was
/// invalid (the C export returns a null handle, mirroring
/// `kestrel_remote_workspace_new`).
#[allow(clippy::too_many_arguments)]
fn open_impl(
    host: &str,
    port: u16,
    username: &str,
    identity: Identity,
    daemon_path: Option<String>,
    roots: Vec<String>,
    expected_fingerprint: Option<String>,
    connect_timeout: Duration,
    callbacks: CallbackSet,
) -> *mut KestrelRemoteSsh {
    let shared = Arc::new(Shared::new(
        callbacks,
        expected_fingerprint,
        Duration::from_secs(HOST_KEY_PROMPT_TIMEOUT_SECS),
        host.to_string(),
        port,
    ));
    let verifier: Arc<dyn HostKeyVerifier> = Arc::new(CarrierVerifier {
        shared: Arc::clone(&shared),
    });
    let connection = ConnectionConfig::new(host, username, identity, verifier)
        .with_port(port)
        .with_timeout(connect_timeout);
    let config = CarrierConfig {
        connection,
        daemon_path,
        roots,
    };
    let (send_tx, shutdown_tx, join) = spawn_carrier(Arc::clone(&shared), config);
    Box::into_raw(Box::new(KestrelRemoteSsh {
        shared,
        send_tx,
        shutdown_tx,
        join: Mutex::new(Some(join)),
    }))
}

// ---------------------------------------------------------------------------
// Exports.
// ---------------------------------------------------------------------------

/// Opens an SSH carrier to `host:port` as `username`, exec'ing
/// `kestrel-remote --stdio` once authenticated, and returns
/// immediately (the runtime thread connects asynchronously; watch
/// the `ready` callback, buffering early frames shell-side).
///
/// - `identity_pem`/`identity_len` are the OpenSSH private key the
///   shell already produces (copied and parsed once here).
///   `identity_passphrase` is nullable.
/// - `daemon_path` is nullable: null resolves
///   `$HOME/.kestrel/bin/kestrel-remote` on the host (one probe
///   channel). A non-null path must be absolute.
/// - `roots_json` is a JSON array of strings (nullable/empty for no
///   `--root` flags).
/// - `expected_fingerprint_sha256_b64` is nullable: when present the
///   carrier pins to it silently (mismatch hard-fails, never
///   prompts); when null an unknown host key prompts through
///   `host_key_cb` with a 120 s fail-closed timeout.
/// - `connect_timeout_secs` 0 selects the core default (15 s).
///
/// Returns null on invalid arguments (null/empty host or username,
/// unparseable identity, relative `daemon_path`, malformed roots,
/// negative timeout) or panic; the shell must treat null as an SSH
/// failure, never retry over another transport silently.
///
/// # Safety
/// String arguments must be valid NUL-terminated UTF-8 or null where
/// nullable; `identity_pem` must point at `identity_len` readable
/// bytes (or be null with `identity_len == 0`, reported as null).
/// Callback user-data pointers must stay valid until
/// [`kestrel_remote_ssh_close`] returns.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn kestrel_remote_ssh_open(
    host: *const c_char,
    port: u16,
    username: *const c_char,
    identity_pem: *const u8,
    identity_len: usize,
    identity_passphrase: *const c_char,
    daemon_path: *const c_char,
    roots_json: *const c_char,
    expected_fingerprint_sha256_b64: *const c_char,
    connect_timeout_secs: i64,
    host_key_cb: KestrelRemoteSshHostKeyCallback,
    host_key_user_data: *mut c_void,
    data_cb: KestrelRemoteSshDataCallback,
    data_user_data: *mut c_void,
    ready_cb: KestrelRemoteSshReadyCallback,
    ready_user_data: *mut c_void,
    close_cb: KestrelRemoteSshCloseCallback,
    close_user_data: *mut c_void,
) -> *mut KestrelRemoteSsh {
    guard(|| {
        // SAFETY: pointer contracts documented on the export.
        unsafe {
            open_inner(
                host,
                port,
                username,
                identity_pem,
                identity_len,
                identity_passphrase,
                daemon_path,
                roots_json,
                expected_fingerprint_sha256_b64,
                connect_timeout_secs,
                host_key_cb,
                host_key_user_data,
                data_cb,
                data_user_data,
                ready_cb,
                ready_user_data,
                close_cb,
                close_user_data,
            )
        }
    })
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// See [`kestrel_remote_ssh_open`].
#[allow(clippy::too_many_arguments)]
unsafe fn open_inner(
    host: *const c_char,
    port: u16,
    username: *const c_char,
    identity_pem: *const u8,
    identity_len: usize,
    identity_passphrase: *const c_char,
    daemon_path: *const c_char,
    roots_json: *const c_char,
    expected_fingerprint_sha256_b64: *const c_char,
    connect_timeout_secs: i64,
    host_key_cb: KestrelRemoteSshHostKeyCallback,
    host_key_user_data: *mut c_void,
    data_cb: KestrelRemoteSshDataCallback,
    data_user_data: *mut c_void,
    ready_cb: KestrelRemoteSshReadyCallback,
    ready_user_data: *mut c_void,
    close_cb: KestrelRemoteSshCloseCallback,
    close_user_data: *mut c_void,
) -> *mut KestrelRemoteSsh {
    let null = std::ptr::null_mut();
    let Ok(host) = (unsafe { required_string(host) }) else {
        return null;
    };
    if host.trim().is_empty() {
        return null;
    }
    let Ok(username) = (unsafe { required_string(username) }) else {
        return null;
    };
    if username.trim().is_empty() {
        return null;
    }
    let Ok(passphrase) = (unsafe { optional_string(identity_passphrase) }) else {
        return null;
    };
    let Ok(daemon_path) = (unsafe { optional_string(daemon_path) }) else {
        return null;
    };
    if let Some(path) = &daemon_path {
        if !path.starts_with('/') || path.len() <= 1 {
            return null;
        }
    }
    let Ok(roots_text) = (unsafe { optional_string(roots_json) }) else {
        return null;
    };
    let Some(roots) = parse_roots_json(roots_text) else {
        return null;
    };
    let Ok(expected) = (unsafe { optional_string(expected_fingerprint_sha256_b64) }) else {
        return null;
    };
    let pinned = expected
        .filter(|value| !value.trim().is_empty())
        .map(|value| normalize_fingerprint(&value));
    if connect_timeout_secs < 0 {
        return null;
    }
    let connect_timeout = if connect_timeout_secs == 0 {
        DEFAULT_CONNECT_TIMEOUT
    } else {
        Duration::from_secs(connect_timeout_secs as u64)
    };
    if identity_pem.is_null() || identity_len == 0 {
        return null;
    }
    // SAFETY: caller guarantees `identity_len` readable bytes.
    let pem_bytes = unsafe { std::slice::from_raw_parts(identity_pem, identity_len) };
    let Ok(pem) = std::str::from_utf8(pem_bytes) else {
        return null;
    };
    let Ok(identity) = Identity::from_openssh(pem, passphrase.as_deref()) else {
        return null;
    };
    // Only the parsed Identity (in an Arc inside the config)
    // survives past this point; the PEM copy and passphrase drop
    // here and are never logged or retained.
    drop(passphrase);
    let callbacks = CallbackSet {
        host_key: host_key_cb,
        host_key_user_data: host_key_user_data as usize,
        data: data_cb,
        data_user_data: data_user_data as usize,
        ready: ready_cb,
        ready_user_data: ready_user_data as usize,
        close: close_cb,
        close_user_data: close_user_data as usize,
    };
    open_impl(
        &host,
        port,
        &username,
        identity,
        daemon_path,
        roots,
        pinned,
        connect_timeout,
        callbacks,
    )
}

/// Queues whole-frame bytes for the daemon without blocking.
/// Thread-safe (the one multi-threaded entry point besides
/// `decide`): copies `data` into the bounded send queue.
///
/// Returns `Ok` when queued, [`KestrelStatus::WouldBlock`] when the
/// queue is full (backpressure: buffer shell-side and retry, never
/// drop), [`KestrelStatus::NullHandle`] for a null handle, and
/// [`KestrelStatus::InvalidArgument`] for a null `data` with
/// non-zero length or a closed/closing handle.
///
/// # Safety
/// `ssh` must be a live handle from [`kestrel_remote_ssh_open`] (or
/// null, reported), and `data` must point at `len` readable bytes
/// (or be null with `len == 0`).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_ssh_send(
    ssh: *mut KestrelRemoteSsh,
    data: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| {
        if ssh.is_null() {
            return KestrelStatus::NullHandle;
        }
        if data.is_null() && len > 0 {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees a live handle, unused after close.
        let handle = unsafe { &*ssh };
        if handle.shared.closed.load(Ordering::SeqCst) {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `len` readable bytes.
        let bytes = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
        };
        match handle.send_tx.try_send(bytes) {
            Ok(()) => KestrelStatus::Ok,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => KestrelStatus::WouldBlock,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                KestrelStatus::InvalidArgument
            }
        }
    })
}

/// Answers a pending unknown-host-key prompt. Thread-safe by design:
/// it only completes the verifier's answer slot and never runs user
/// code. `trusted != 0` accepts (the shell persists its pin on this
/// path); `0` rejects and the connect fails closed.
///
/// Returns `Ok` when the id was pending, `NullHandle` for a null
/// handle, and `InvalidArgument` for an unknown/already-decided id.
///
/// # Safety
/// `ssh` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_ssh_host_key_decide(
    ssh: *mut KestrelRemoteSsh,
    request_id: u64,
    trusted: i32,
) -> KestrelStatus {
    guard_status(|| {
        if ssh.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees a live handle.
        let handle = unsafe { &*ssh };
        if handle.shared.decide(request_id, trusted != 0) {
            KestrelStatus::Ok
        } else {
            KestrelStatus::InvalidArgument
        }
    })
}

/// Closes the carrier: stops callbacks, cancels any pending host-key
/// prompt, signals the runtime thread, and waits (bounded by 5 s)
/// for it to retire. Null is a no-op returning `Ok`. A second close
/// of the same handle is a contract violation (use-after-close, as
/// everywhere in capi); the shell guards exactly-once.
///
/// Must not be called from a carrier callback (the runtime thread).
///
/// # Safety
/// `ssh` must come from [`kestrel_remote_ssh_open`] and must not be
/// used afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_ssh_close(ssh: *mut KestrelRemoteSsh) -> KestrelStatus {
    guard_status(|| {
        if ssh.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live, exclusively-owned handle.
        let handle = unsafe { Box::from_raw(ssh) };
        handle.shared.closed.store(true, Ordering::SeqCst);
        handle.shared.cancel_pending_prompts();
        let _ = handle.shutdown_tx.send(true);
        // Drain any callback already in flight: after this lock is
        // taken and released with `closed` set, no data/ready/
        // host-key callback can start. (The terminal close callback
        // fires from the runtime thread before it exits, i.e.
        // before the join below returns.)
        {
            let _guard = handle.shared.callback_lock.lock();
        }
        if let Ok(mut slot) = handle.join.lock() {
            if let Some(join) = slot.take() {
                let (done_tx, done_rx) = mpsc::channel::<()>();
                std::thread::spawn(move || {
                    let _ = join.join();
                    let _ = done_tx.send(());
                });
                let _ = done_rx.recv_timeout(CLOSE_JOIN_TIMEOUT);
            }
        }
        KestrelStatus::Ok
    })
}

/// Writes the handle's sticky terminal error (empty while live or
/// cleanly closed) to `out`.
///
/// # Safety
/// `ssh` must be a live handle (or null, reported), and `out`
/// writable for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_ssh_last_error(
    ssh: *const KestrelRemoteSsh,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { *out = KestrelString::EMPTY };
        if ssh.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: caller guarantees a live handle.
        let handle = unsafe { &*ssh };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, handle.shared.last_error().as_bytes()) }
    })
}

/// Returns the typed terminal-failure classification (see
/// [`KestrelRemoteSshFailureKind`]). A null handle reports `Other`.
/// Never panics.
///
/// # Safety
/// `ssh` must be a live handle or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_ssh_failure_kind(
    ssh: *const KestrelRemoteSsh,
) -> KestrelRemoteSshFailureKind {
    guard(|| {
        if ssh.is_null() {
            return KestrelRemoteSshFailureKind::Other;
        }
        // SAFETY: caller guarantees a live handle or null (above).
        let handle = unsafe { &*ssh };
        handle.shared.failure_kind()
    })
    .unwrap_or(KestrelRemoteSshFailureKind::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn test_shared(pinned: Option<String>, prompt_timeout: Duration) -> Arc<Shared> {
        Arc::new(Shared::new(
            CallbackSet::default(),
            pinned,
            prompt_timeout,
            "example.local".to_string(),
            22,
        ))
    }

    fn fresh_key() -> PublicKey {
        Identity::generate_ed25519().unwrap().public_key()
    }

    #[test]
    fn fingerprint_normalization_variants() {
        assert_eq!(normalize_fingerprint("SHA256:abc"), "abc");
        assert_eq!(normalize_fingerprint("abc=="), "abc");
        assert_eq!(normalize_fingerprint("  SHA256:abc== "), "abc");
        assert_eq!(normalize_fingerprint("abc"), "abc");
    }

    #[test]
    fn roots_json_parsing() {
        assert_eq!(parse_roots_json(None), Some(vec![]));
        assert_eq!(parse_roots_json(Some(String::new())), Some(vec![]));
        assert_eq!(parse_roots_json(Some("  ".to_string())), Some(vec![]));
        assert_eq!(
            parse_roots_json(Some(r#"["/home/u/work","~/code"]"#.to_string())),
            Some(vec!["/home/u/work".to_string(), "~/code".to_string()])
        );
        assert_eq!(parse_roots_json(Some("nope".to_string())), None);
        assert_eq!(parse_roots_json(Some(r#"{"a":1}"#.to_string())), None);
        assert_eq!(parse_roots_json(Some(r#"[1,2]"#.to_string())), None);
    }

    #[test]
    fn pinned_verifier_accepts_only_the_pin() {
        let key = fresh_key();
        let fp = fingerprint_of(&key);
        let shared = test_shared(Some(fp.clone()), Duration::from_secs(1));
        let verifier = CarrierVerifier {
            shared: Arc::clone(&shared),
        };
        assert!(verifier.verify("h", 22, &key).unwrap());
        assert!(matches!(
            verifier.verify("h", 22, &fresh_key()),
            Err(ClientError::HostKeyChanged { .. })
        ));
        assert_eq!(
            shared.failure_kind(),
            KestrelRemoteSshFailureKind::HostKeyChanged
        );
        let message = shared.last_error();
        assert!(message.contains(&fp), "{message}");
    }

    #[test]
    fn pinned_verifier_tolerates_prefixed_assignment() {
        // The pin arriving from Swift may carry the `SHA256:` prefix
        // and padding until normalized at open; the stored form is
        // always bare.
        let key = fresh_key();
        let pinned = normalize_fingerprint(&format!("SHA256:{}==", fingerprint_of(&key)));
        let shared = test_shared(Some(pinned), Duration::from_secs(1));
        let verifier = CarrierVerifier { shared };
        assert!(verifier.verify("h", 22, &key).unwrap());
    }

    unsafe extern "C" fn counting_host_key_cb(
        user_data: *mut c_void,
        _id: u64,
        _host: *const c_char,
        _port: u16,
        _fp: *const c_char,
        _key_type: *const c_char,
    ) {
        let counter = unsafe { &*(user_data as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    fn prompting_shared(counter: &AtomicUsize, timeout: Duration) -> Arc<Shared> {
        let callbacks = CallbackSet {
            host_key: Some(counting_host_key_cb),
            host_key_user_data: counter as *const AtomicUsize as usize,
            ..Default::default()
        };
        Arc::new(Shared::new(
            callbacks,
            None,
            timeout,
            "example.local".to_string(),
            2222,
        ))
    }

    fn pending_id(shared: &Shared) -> Option<u64> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(pending) = shared.pending_prompts.lock() {
                if let Some(id) = pending.keys().next().copied() {
                    return Some(id);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prompt never became pending"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn prompt_accept_and_reject_roundtrip() {
        // Accept: a decider thread answers the pending id.
        let counter = AtomicUsize::new(0);
        let shared = prompting_shared(&counter, Duration::from_secs(10));
        let verifier = CarrierVerifier {
            shared: Arc::clone(&shared),
        };
        let key = fresh_key();
        let decider = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let id = pending_id(&shared);
                // Unknown ids are refused.
                assert!(!shared.decide(id.unwrap() + 999, true));
                assert!(shared.decide(id.unwrap(), true));
            })
        };
        assert!(verifier.verify("example.local", 2222, &key).unwrap());
        decider.join().unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // Reject: decides false → Ok(false) + typed HostKeyRejected.
        let counter = AtomicUsize::new(0);
        let shared = prompting_shared(&counter, Duration::from_secs(10));
        let verifier = CarrierVerifier {
            shared: Arc::clone(&shared),
        };
        let decider = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let id = pending_id(&shared).unwrap();
                assert!(shared.decide(id, false));
            })
        };
        assert!(!verifier.verify("example.local", 2222, &key).unwrap());
        decider.join().unwrap();
        assert_eq!(
            shared.failure_kind(),
            KestrelRemoteSshFailureKind::HostKeyRejected
        );
    }

    #[test]
    fn prompt_timeout_fails_closed() {
        let counter = AtomicUsize::new(0);
        let shared = prompting_shared(&counter, Duration::from_millis(150));
        let verifier = CarrierVerifier {
            shared: Arc::clone(&shared),
        };
        let started = std::time::Instant::now();
        assert!(!verifier
            .verify("example.local", 2222, &fresh_key())
            .unwrap());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "prompt wait hung: {:?}",
            started.elapsed()
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            shared.failure_kind(),
            KestrelRemoteSshFailureKind::HostKeyPromptTimeout
        );
    }

    #[test]
    fn prompt_cancelled_by_close_unblocks() {
        // `close` drains pending slots: a verifier parked in the
        // prompt wait wakes immediately with a plain rejection and
        // no typed failure (the close callback carries the story).
        let counter = AtomicUsize::new(0);
        let shared = prompting_shared(&counter, Duration::from_secs(60));
        let verifier = CarrierVerifier {
            shared: Arc::clone(&shared),
        };
        let key = fresh_key();
        let waiter = std::thread::spawn(move || verifier.verify("example.local", 2222, &key));
        let id = pending_id(&shared).unwrap();
        let _ = id;
        shared.cancel_pending_prompts();
        let result = waiter.join().unwrap();
        assert!(!result.unwrap());
        assert_eq!(
            shared.failure_kind(),
            KestrelRemoteSshFailureKind::NoFailure
        );
    }

    #[test]
    fn no_callback_means_unknown_hosts_are_rejected() {
        let shared = test_shared(None, Duration::from_secs(1));
        let verifier = CarrierVerifier { shared };
        assert!(!verifier.verify("h", 22, &fresh_key()).unwrap());
    }

    #[test]
    fn ffi_null_and_shape_errors() {
        unsafe {
            assert_eq!(
                kestrel_remote_ssh_close(std::ptr::null_mut()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_remote_ssh_send(std::ptr::null_mut(), b"x".as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_remote_ssh_host_key_decide(std::ptr::null_mut(), 1, 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_remote_ssh_failure_kind(std::ptr::null()),
                KestrelRemoteSshFailureKind::Other
            );
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_remote_ssh_last_error(std::ptr::null(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_remote_ssh_last_error(std::ptr::null(), std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            // Invalid opens return null (no handle, no thread).
            assert!(kestrel_remote_ssh_open(
                std::ptr::null(),
                22,
                c"user".as_ptr(),
                b"not a key".as_ptr(),
                9,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
            )
            .is_null());
            assert!(kestrel_remote_ssh_open(
                c"example.local".as_ptr(),
                22,
                c"user".as_ptr(),
                b"not a key".as_ptr(),
                9,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                -1,
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
            )
            .is_null());
        }
    }
}
