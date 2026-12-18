//! Process execution for the daemon: spawn children, stream their stdout and
//! stderr as [`Response::Output`] frames, and report exactly one terminal
//! frame per exec.
//!
//! Terminal frames: [`Response::Exit`] with the child's exit code when it
//! finishes on its own (a child terminated by a signal reports the shell
//! convention `128 + signo`, since protocol v1's `Exit` carries only `code`);
//! [`Response::Error`] when the program cannot be started, the id is already
//! in flight, or the exec was aborted by a client `Cancel` (code
//! [`ErrorCode::Cancelled`], see [`ExecManager::kill`]).
//!
//! Concurrency model: every exec runs on its own threads (one reader per
//! pipe, one waiter), so a long-lived child never blocks other execs or the
//! daemon's control loop. Readers and the waiter report through an
//! [`std::sync::mpsc`] channel; the daemon is the only writer to the wire, so
//! frames can never interleave byte-wise. Per-stream byte order is preserved;
//! stdout/stderr interleaving across streams is timing-dependent, matching
//! how a terminal would present them.
//!
//! Shutdown: [`ExecManager::shutdown`] (also called when the manager is
//! dropped) asks every running child to terminate; waiters kill their child
//! and still report its terminal `Exit` frame.
//!
//! Termination (cancel, timeout, shutdown) on Unix kills the child's
//! whole process group, not just the child (issue #404): every exec
//! child is spawned as a process-group leader, so grandchildren that
//! inherited its stdout/stderr pipes (a shell backgrounding `sleep`, a
//! test runner forking workers) die with it and the reader threads
//! reach EOF, letting the terminal frame arrive promptly instead of
//! waiting for the grandchild to exit on its own. Non-Unix targets
//! keep the direct-child kill (and its pipe-holding caveat).
//!
//! Root restriction (issue #102): a manager built with
//! [`ExecManager::with_roots`] resolves every cwd through the
//! [`RootSet`](crate::roots::RootSet) — a missing cwd is the first root,
//! a relative cwd resolves against it, and a cwd outside every root
//! ends the exec immediately with [`ErrorCode::Forbidden`] and spawns
//! nothing. [`ExecManager::new`] keeps the legacy unrestricted mode.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use std::path::PathBuf;

use kestrel_remote_proto::{EnvEntry, ErrorCode, Request, Response, Stream};

use crate::roots::RootSet;

/// Bytes read from a child pipe per syscall; also bounds one `Output` frame.
const READ_CHUNK: usize = 8 * 1024;
/// Waiter poll interval while a child runs. `try_wait` polling is what lets a
/// waiter that blocks in `wait()` also notice a termination request; 2 ms
/// keeps exit-reporting latency negligible.
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Why a running child is being terminated, as recorded in its kill flag.
/// Ordered so `fetch_max` can upgrade shutdown → cancel but never downgrade.
const KILL_NONE: u8 = 0;
/// Daemon shutdown (EOF): the child is killed and reports a normal `Exit`.
const KILL_SHUTDOWN: u8 = 1;
/// Client `Cancel`: the child is killed and reports `ErrorCode::Cancelled`.
const KILL_CANCEL: u8 = 2;

/// Incremental UTF-8 decoder for child output, which may contain arbitrary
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
    /// chunk only completes (so far) the pending incomplete sequence.
    pub fn push(&mut self, chunk: &[u8]) -> String {
        let mut joined;
        let mut rest: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            joined = std::mem::take(&mut self.pending);
            joined.extend_from_slice(chunk);
            &joined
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

/// Owns every running child and multiplexes their output onto one channel.
///
/// # Example
///
/// ```rust
/// use kestrel_remote::exec::ExecManager;
/// use kestrel_remote_proto::Response;
/// use std::sync::mpsc::sync_channel;
/// use std::time::Duration;
///
/// #[cfg(unix)]
/// fn main() {
///     let (tx, rx) = sync_channel(64);
///     let manager = ExecManager::new(tx);
///     manager.spawn(1, "echo", &["hello".to_string()], None, &[]);
///     let mut saw_hello = false;
///     loop {
///         match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
///             Response::Output { data, .. } => saw_hello |= data.contains("hello"),
///             Response::Exit { code: 0, .. } => break,
///             other => panic!("unexpected frame: {other:?}"),
///         }
///     }
///     assert!(saw_hello);
/// }
///
/// #[cfg(not(unix))]
/// fn main() {}
/// ```
///
/// (The doctest wraps `run` because `echo` as a standalone program only
/// exists on Unix; the manager itself is platform-neutral.)
pub struct ExecManager {
    tx: SyncSender<Response>,
    /// `None` is the legacy unrestricted mode; `Some` restricts every
    /// cwd to the daemon roots (see the module docs).
    roots: Option<Arc<RootSet>>,
    /// Running execs by id, mapped to their kill flag (see the `KILL_*`
    /// constants). Flags are set by [`shutdown`](ExecManager::shutdown) or
    /// [`kill`](ExecManager::kill); the child's waiter thread observes them
    /// and terminates the child.
    registry: Arc<Mutex<HashMap<u64, Arc<AtomicU8>>>>,
}

impl ExecManager {
    /// Creates a manager reporting all frames on `tx`.
    ///
    /// If the receiving end is dropped, reports are silently discarded and
    /// reader threads stop; children keep running until killed or reaped by
    /// their waiter threads.
    pub fn new(tx: SyncSender<Response>) -> Self {
        Self {
            tx,
            roots: None,
            registry: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a manager that restricts every cwd to `roots`: a missing
    /// cwd becomes the first root, a relative cwd resolves against it,
    /// and a cwd outside every root is refused with
    /// [`ErrorCode::Forbidden`] without spawning anything (see the
    /// module docs).
    pub fn with_roots(tx: SyncSender<Response>, roots: Arc<RootSet>) -> Self {
        Self {
            tx,
            roots: Some(roots),
            registry: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The roots this manager restricts cwds to, or `None` when
    /// unrestricted.
    #[must_use]
    pub fn roots(&self) -> Option<&RootSet> {
        self.roots.as_deref()
    }

    /// [`spawn_with`](ExecManager::spawn_with) without stdin or a timeout.
    pub fn spawn(
        &self,
        id: u64,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &[EnvEntry],
    ) {
        self.spawn_with(id, program, args, cwd, env, None, None);
    }

    /// Spawns `program` with `args`, in `cwd` when given, with `env` layered
    /// on top of the inherited environment, and streams its output.
    ///
    /// Outcomes are reported on the channel, never returned: streamed
    /// [`Response::Output`] frames followed by exactly one terminal frame —
    /// [`Response::Exit`] when the child finishes (signal-killed children
    /// report `128 + signo`, see the [module docs](self)), or
    /// [`Response::Error`] immediately when `id` is already running
    /// ([`ErrorCode::InvalidInput`]), the cwd resolves outside the
    /// manager's roots ([`ErrorCode::Forbidden`], nothing is spawned),
    /// or the spawn itself fails
    /// ([`ErrorCode::Io`]: missing program, bad cwd, ...). An id may be
    /// reused once its terminal frame has been sent.
    #[allow(clippy::too_many_arguments)] // mirrors the wire Exec fields one-to-one
    pub fn spawn_with(
        &self,
        id: u64,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &[EnvEntry],
        stdin: Option<&str>,
        timeout_ms: Option<u64>,
    ) {
        // Root restriction first: a forbidden cwd spawns nothing and
        // never enters the registry, so the id stays reusable.
        let cwd_dir: Option<PathBuf> = match &self.roots {
            Some(roots) => match roots.resolve_cwd(cwd) {
                Ok(dir) => Some(dir),
                Err(forbidden) => {
                    let _ = self.tx.send(Response::Error {
                        id,
                        code: ErrorCode::Forbidden,
                        message: forbidden.to_string(),
                    });
                    return;
                }
            },
            None => cwd.map(PathBuf::from),
        };

        let kill_flag = Arc::new(AtomicU8::new(KILL_NONE));
        {
            let mut registry = self.registry.lock().unwrap();
            if registry.contains_key(&id) {
                drop(registry);
                let _ = self.tx.send(Response::Error {
                    id,
                    code: ErrorCode::InvalidInput,
                    message: format!("exec id {id} is already running"),
                });
                return;
            }
            registry.insert(id, Arc::clone(&kill_flag));
        }

        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &cwd_dir {
            command.current_dir(dir);
        }
        for entry in env {
            command.env(&entry.key, &entry.value);
        }
        // Unix: lead our own process group (pgid == child pid) so a
        // kill can signal the whole tree — grandchildren holding the
        // output pipes otherwise delay the terminal frame until they
        // exit (issue #404; see `kill_child`).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.registry.lock().unwrap().remove(&id);
                let _ = self.tx.send(Response::Error {
                    id,
                    code: ErrorCode::Io,
                    message: format!("failed to start {program:?}: {err}"),
                });
                return;
            }
        };

        // Feed `stdin` (when given) from its own thread so a large input
        // can never deadlock against output the child is producing, then
        // close the pipe so the child sees EOF.
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let input = input.as_bytes().to_vec();
            thread::spawn(move || {
                use std::io::Write;
                let _ = pipe.write_all(&input);
            });
        }

        // Piped above, so these handles always exist.
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let stdout_reader = spawn_reader(stdout, id, Stream::Stdout, self.tx.clone());
        let stderr_reader = spawn_reader(stderr, id, Stream::Stderr, self.tx.clone());

        let registry = Arc::clone(&self.registry);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
            let terminal = match wait_killable(&mut child, &kill_flag, deadline) {
                Ok((status, timed_out)) => {
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    if kill_flag.load(Ordering::SeqCst) == KILL_CANCEL {
                        Response::Error {
                            id,
                            code: ErrorCode::Cancelled,
                            message: "cancelled by client".to_string(),
                        }
                    } else if timed_out {
                        Response::Error {
                            id,
                            code: ErrorCode::Timeout,
                            message: format!(
                                "exceeded timeout of {} ms",
                                timeout_ms.unwrap_or_default()
                            ),
                        }
                    } else {
                        Response::Exit {
                            id,
                            code: exit_code(&status),
                        }
                    }
                }
                Err(err) => Response::Error {
                    id,
                    code: ErrorCode::Internal,
                    message: format!("waiting for child failed: {err}"),
                },
            };
            // Unregister before sending the terminal frame so a client that
            // reuses this id as soon as it sees the frame always succeeds,
            // and that frame still precedes the new exec's output.
            registry.lock().unwrap().remove(&id);
            let _ = tx.send(terminal);
        });
    }

    /// Handles an `Exec` request by spawning it; returns `true` when the
    /// request was an `Exec` (consumed), `false` for anything else.
    pub fn handle(&self, req: &Request) -> bool {
        match req {
            Request::Exec {
                id,
                program,
                args,
                cwd,
                env,
                stdin,
                timeout_ms,
            } => {
                self.spawn_with(
                    *id,
                    program,
                    args,
                    cwd.as_deref(),
                    env,
                    stdin.as_deref(),
                    *timeout_ms,
                );
                true
            }
            _ => false,
        }
    }

    /// Aborts the exec with `id` (the wire `Cancel` operation): its waiter
    /// kills the child and ends the stream with
    /// [`Response::Error`] / [`ErrorCode::Cancelled`], unless the child
    /// already finished on its own, in which case its `Exit` stands.
    /// Returns `false` when no exec with that id is running.
    pub fn kill(&self, id: u64) -> bool {
        match self.registry.lock().unwrap().get(&id) {
            Some(flag) => {
                flag.store(KILL_CANCEL, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// Asks every running child to terminate. Idempotent. Children still
    /// report their terminal `Exit` frames on the channel (an exec already
    /// cancelled by the client keeps its `Cancelled` ending).
    pub fn shutdown(&self) {
        for flag in self.registry.lock().unwrap().values() {
            flag.fetch_max(KILL_SHUTDOWN, Ordering::SeqCst);
        }
    }

    /// Number of execs currently running (spawned, terminal frame not yet
    /// sent).
    pub fn running_count(&self) -> usize {
        self.registry.lock().unwrap().len()
    }
}

impl Drop for ExecManager {
    fn drop(&mut self) {
        // Never leak survivors when the daemon goes away.
        self.shutdown();
    }
}

/// Streams one pipe as `Output` frames until EOF, flushing the decoder's
/// pending bytes first so no output is lost.
fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    id: u64,
    stream: Stream,
    tx: SyncSender<Response>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut decoder = LossyUtf8Decoder::new();
        let mut buf = [0u8; READ_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let text = decoder.push(&buf[..n]);
                    if !text.is_empty()
                        && tx
                            .send(Response::Output {
                                id,
                                stream,
                                data: text,
                            })
                            .is_err()
                    {
                        return; // receiver gone; nothing left to report to
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let tail = decoder.finish();
        if !tail.is_empty() {
            let _ = tx.send(Response::Output {
                id,
                stream,
                data: tail,
            });
        }
    })
}

/// Terminates `child`. On Unix the child leads its own process group
/// (see the spawn site), so signal the whole group (`-pgid`) with
/// SIGKILL: grandchildren that inherited the child's output pipes die
/// too, the reader threads reach EOF, and the terminal frame is not
/// delayed until they exit (issue #404). If the group signal fails
/// (group already gone), fall back to killing the child directly.
/// Killing an already-exited child is a harmless error either way —
/// the caller's `try_wait` reaps it. The pgid cannot have been reused
/// by a new group yet: the child is unreaped (a zombie still owns its
/// pid) until that `try_wait` runs.
fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = child.id().cast_signed();
        if pgid > 0 && unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
            return;
        }
    }
    let _ = child.kill();
}

/// Waits for `child`, terminating it first if its kill flag becomes set or
/// `deadline` passes. The flag is `true` when the deadline (not the child
/// itself or a kill request) ended it.
fn wait_killable(
    child: &mut Child,
    kill_flag: &AtomicU8,
    deadline: Option<Instant>,
) -> std::io::Result<(ExitStatus, bool)> {
    let mut timed_out = false;
    loop {
        if kill_flag.load(Ordering::SeqCst) != KILL_NONE {
            // Killing an already-exited child errors; that is fine, the
            // try_wait below reaps it either way.
            kill_child(child);
        } else if !timed_out && deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
            kill_child(child);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok((status, timed_out)),
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(_) => return child.wait().map(|s| (s, timed_out)),
        }
    }
}

/// The wire `Exit.code` for a finished child: its exit code, or
/// `128 + signo` when it was terminated by a signal — the shell convention,
/// needed because protocol v1's `Exit` has no separate signal field.
fn exit_code(status: &ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(code), _) => code,
            (None, Some(signal)) => 128 + signal,
            // Unreachable on Unix (a status always has one or the other);
            // keep the mapping total rather than panicking in a waiter.
            (None, None) => -1,
        }
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

    fn channel() -> (SyncSender<Response>, Receiver<Response>) {
        sync_channel(4096)
    }
    use std::time::Instant;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// Collects frames until the terminal frame (`Exit` or `Error`) for
    /// `id` arrives; fails the test if none arrives in time.
    fn collect_until_terminal(rx: &Receiver<Response>, id: u64) -> Vec<Response> {
        collect_until(rx, |frame| {
            matches!(
                frame,
                Response::Exit { id: seen, .. } | Response::Error { id: seen, .. } if *seen == id
            )
        })
    }

    /// Collects frames until the `Exit` for `id` arrives. Needed when an
    /// `Error` for the same id (e.g. a rejected duplicate) precedes it.
    fn collect_until_exit(rx: &Receiver<Response>, id: u64) -> Vec<Response> {
        collect_until(
            rx,
            |frame| matches!(frame, Response::Exit { id: seen, .. } if *seen == id),
        )
    }

    fn collect_until(rx: &Receiver<Response>, done: impl Fn(&Response) -> bool) -> Vec<Response> {
        let deadline = Instant::now() + TIMEOUT;
        let mut frames = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected frame; got {frames:?}"
            );
            let frame = rx.recv_timeout(remaining).expect("channel closed");
            let is_done = done(&frame);
            frames.push(frame);
            if is_done {
                return frames;
            }
        }
    }

    fn output_text(frames: &[Response], stream: Stream) -> String {
        let mut text = String::new();
        for frame in frames {
            if let Response::Output {
                stream: seen, data, ..
            } = frame
            {
                if *seen == stream {
                    text.push_str(data);
                }
            }
        }
        text
    }

    #[test]
    fn decoder_passes_valid_text_through() {
        let mut decoder = LossyUtf8Decoder::new();
        assert_eq!(decoder.push(b"hello "), "hello ");
        assert_eq!(decoder.push("wörld\n".as_bytes()), "wörld\n");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn decoder_holds_split_multibyte_characters() {
        // U+20AC (€) is E2 82 AC; feed it one byte at a time.
        let mut decoder = LossyUtf8Decoder::new();
        assert_eq!(decoder.push(&[0xE2]), "");
        assert_eq!(decoder.push(&[0x82]), "");
        assert_eq!(decoder.push(&[0xAC]), "€");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn decoder_replaces_invalid_bytes_and_flushes_truncated_tail() {
        let mut decoder = LossyUtf8Decoder::new();
        assert_eq!(decoder.push(&[0xFF, b'a', 0x80]), "\u{FFFD}a\u{FFFD}");
        // Truncated 3-byte sequence at EOF.
        assert_eq!(decoder.push(&[0xE2, 0x82]), "");
        assert_eq!(decoder.finish(), "\u{FFFD}");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn decoder_matches_oneshot_lossy_on_fixed_cases() {
        let cases: &[&[u8]] = &[
            b"",
            b"plain ascii",
            "héllo € \u{1F600}".as_bytes(),
            &[0xF0, 0x9F, 0x98, 0x80], // emoji, complete
            &[0xF0, 0x9F, 0x98],       // emoji, truncated
            &[0xED, 0xA0, 0x80],       // surrogate half, invalid
            &[0xC0, 0xAF],             // overlong encoding, invalid
            b"a\xFFb\xFEc",
            &[0x61, 0xE2, 0x82, 0x62], // interrupted sequence
        ];
        for case in cases {
            let expected = String::from_utf8_lossy(case).into_owned();
            // Whole input at once...
            let mut decoder = LossyUtf8Decoder::new();
            let mut got = decoder.push(case);
            got.push_str(&decoder.finish());
            assert_eq!(got, expected, "case {case:?}");
            // ...and byte by byte.
            let mut decoder = LossyUtf8Decoder::new();
            let mut got = String::new();
            for byte in *case {
                got.push_str(&decoder.push(&[*byte]));
            }
            got.push_str(&decoder.finish());
            assert_eq!(got, expected, "byte-by-byte case {case:?}");
        }
    }

    mod property {
        use super::*;
        use tear_pbt::prelude::*;

        /// Chunked decoding (at arbitrary split points, including
        /// mid-character) must equal one-shot lossy decoding: the daemon
        /// may never corrupt or drop child output, whatever bytes a
        /// child emits.
        #[test]
        fn chunked_decoding_matches_oneshot_lossy() {
            property(
                gens::tuple((
                    gens::bytes_len(0..=512),
                    gens::vec(gens::usize_range(1..=64), 0..=24),
                )),
                |_cx, (bytes, chunk_sizes): (Vec<u8>, Vec<usize>)| {
                    let expected = String::from_utf8_lossy(&bytes).into_owned();
                    let mut decoder = LossyUtf8Decoder::new();
                    let mut got = String::new();
                    let mut at = 0;
                    for size in &chunk_sizes {
                        if at >= bytes.len() {
                            break;
                        }
                        let end = (at + size).min(bytes.len());
                        got.push_str(&decoder.push(&bytes[at..end]));
                        at = end;
                    }
                    if at < bytes.len() {
                        got.push_str(&decoder.push(&bytes[at..]));
                    }
                    got.push_str(&decoder.finish());
                    prop_assert_eq!(got, expected);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Valid UTF-8 fed byte-by-byte must round-trip unchanged.
        #[test]
        fn valid_utf8_survives_byte_by_byte() {
            property(gens::string().max_len(128), |_cx, text: String| {
                let mut decoder = LossyUtf8Decoder::new();
                let mut got = String::new();
                for byte in text.as_bytes() {
                    got.push_str(&decoder.push(&[*byte]));
                }
                got.push_str(&decoder.finish());
                prop_assert_eq!(got, text);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawn_echo_streams_stdout_then_exit_zero() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(1, "echo", &["hello".to_string()], None, &[]);
        let frames = collect_until_terminal(&rx, 1);
        assert_eq!(output_text(&frames, Stream::Stdout), "hello\n");
        assert_eq!(output_text(&frames, Stream::Stderr), "");
        assert_eq!(frames.last().unwrap(), &Response::Exit { id: 1, code: 0 });
        assert_eq!(manager.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_failing_command_reports_its_exit_code() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(2, "false", &[], None, &[]);
        let frames = collect_until_terminal(&rx, 2);
        assert_eq!(frames.last().unwrap(), &Response::Exit { id: 2, code: 1 });
    }

    #[cfg(unix)]
    #[test]
    fn stdout_and_stderr_stream_on_their_own_frames() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(
            3,
            "sh",
            &["-c".to_string(), "echo out; echo err >&2".to_string()],
            None,
            &[],
        );
        let frames = collect_until_terminal(&rx, 3);
        assert_eq!(output_text(&frames, Stream::Stdout), "out\n");
        assert_eq!(output_text(&frames, Stream::Stderr), "err\n");
        // Every Output precedes the terminal Exit.
        let exit_at = frames
            .iter()
            .position(|f| matches!(f, Response::Exit { .. }))
            .unwrap();
        assert_eq!(exit_at, frames.len() - 1);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_applies_env_and_cwd() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("kestrel-exec-test-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let _ = std::fs::remove_file(&marker);
        manager.spawn(
            4,
            "sh",
            &[
                "-c".to_string(),
                "echo \"val=$KESTREL_EXEC_TEST\"; touch marker".to_string(),
            ],
            Some(dir.to_str().unwrap()),
            &[EnvEntry {
                key: "KESTREL_EXEC_TEST".to_string(),
                value: "from-env".to_string(),
            }],
        );
        let frames = collect_until_terminal(&rx, 4);
        assert_eq!(output_text(&frames, Stream::Stdout), "val=from-env\n");
        assert!(marker.exists(), "cwd was not applied");
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn signalled_child_reports_128_plus_signo() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(
            5,
            "sh",
            &["-c".to_string(), "kill -9 $$".to_string()],
            None,
            &[],
        );
        let frames = collect_until_terminal(&rx, 5);
        // SIGKILL is 9: 128 + 9 = 137, per the documented wire mapping.
        assert_eq!(frames.last().unwrap(), &Response::Exit { id: 5, code: 137 });
    }

    #[cfg(unix)]
    #[test]
    fn spawn_failure_is_an_error_frame_without_exit() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(6, "/definitely/not/a-real-program-kestrel", &[], None, &[]);
        let frame = rx.recv_timeout(TIMEOUT).expect("no frame");
        assert!(
            matches!(&frame, Response::Error { id: 6, code: ErrorCode::Io, message } if message.contains("failed to start")),
            "unexpected frame: {frame:?}"
        );
        assert_eq!(manager.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_id_is_rejected_while_first_runs() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(7, "sleep", &["30".to_string()], None, &[]);
        manager.spawn(7, "echo", &["nope".to_string()], None, &[]);
        manager.shutdown();
        let frames = collect_until_exit(&rx, 7);
        assert!(
            frames.iter().any(|f| matches!(
                f,
                Response::Error { id: 7, code: ErrorCode::InvalidInput, message } if message.contains("already running")
            )),
            "frames: {frames:?}"
        );
        // Shutdown killed the sleeper (SIGKILL): Exit maps to 128 + 9.
        assert_eq!(frames.last().unwrap(), &Response::Exit { id: 7, code: 137 });
    }

    #[cfg(unix)]
    #[test]
    fn kill_terminates_only_the_named_exec() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(8, "sleep", &["30".to_string()], None, &[]);
        manager.spawn(9, "echo", &["survivor".to_string()], None, &[]);
        assert!(manager.kill(8));
        assert!(!manager.kill(404));
        // Collect both terminals in one pass: their relative order is a race.
        let deadline = Instant::now() + TIMEOUT;
        let mut frames = Vec::new();
        let mut saw_echo_exit = false;
        let mut saw_cancelled = false;
        while !(saw_echo_exit && saw_cancelled) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out; frames so far: {frames:?}");
            let frame = rx.recv_timeout(remaining).expect("channel closed");
            match &frame {
                Response::Exit { id: 9, code: 0 } => saw_echo_exit = true,
                Response::Error {
                    id: 8,
                    code: ErrorCode::Cancelled,
                    ..
                } => saw_cancelled = true,
                _ => {}
            }
            frames.push(frame);
        }
        assert_eq!(output_text(&frames, Stream::Stdout), "survivor\n");
    }

    /// `sh` backgrounds a `sleep` that inherits sh's stdout pipe,
    /// then waits. Killing only sh leaves the grandchild holding the
    /// pipe: the reader threads block, the waiter never joins them,
    /// and no terminal frame arrives until the sleeper exits (#404).
    /// Group kill must end the exec promptly instead.
    const GRANDCHILD_SCRIPT: &str = "sleep 30 & echo started; wait";

    #[cfg(unix)]
    #[test]
    fn cancel_kills_grandchild_holding_stdout_promptly() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(
            30,
            "sh",
            &["-c".to_string(), GRANDCHILD_SCRIPT.to_string()],
            None,
            &[],
        );
        // Let the script print + background the sleeper.
        thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        assert!(manager.kill(30));
        let frames = collect_until_terminal(&rx, 30);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancel took {:?} (grandchild held the pipes?)",
            start.elapsed()
        );
        assert_eq!(output_text(&frames, Stream::Stdout), "started\n");
        assert!(matches!(
            frames.last().unwrap(),
            Response::Error {
                id: 30,
                code: ErrorCode::Cancelled,
                ..
            }
        ));
        assert_eq!(manager.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_grandchild_holding_stdout_promptly() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn_with(
            31,
            "sh",
            &["-c".to_string(), GRANDCHILD_SCRIPT.to_string()],
            None,
            &[],
            None,
            Some(300),
        );
        let start = Instant::now();
        let frames = collect_until_terminal(&rx, 31);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout termination took {:?} (grandchild held the pipes?)",
            start.elapsed()
        );
        assert!(matches!(
            frames.last().unwrap(),
            Response::Error {
                id: 31,
                code: ErrorCode::Timeout,
                ..
            }
        ));
        assert_eq!(manager.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_execs_do_not_block_each_other() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(
            10,
            "sh",
            &["-c".to_string(), "sleep 0.5".to_string()],
            None,
            &[],
        );
        manager.spawn(11, "echo", &["fast".to_string()], None, &[]);
        let deadline = Instant::now() + TIMEOUT;
        let mut exit_order = Vec::new();
        while exit_order.len() < 2 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out; exits so far: {exit_order:?}"
            );
            match rx.recv_timeout(remaining).expect("channel closed") {
                Response::Exit { id, .. } => exit_order.push(id),
                Response::Output { .. } => {}
                other => panic!("unexpected frame before exits: {other:?}"),
            }
        }
        // The fast echo finished while the sleeper was still running.
        assert_eq!(exit_order, vec![11, 10]);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_kills_children_promptly() {
        let (tx, rx) = channel();
        let manager = ExecManager::new(tx);
        manager.spawn(12, "sleep", &["30".to_string()], None, &[]);
        let start = Instant::now();
        manager.shutdown();
        let frames = collect_until_terminal(&rx, 12);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "shutdown took {:?}",
            start.elapsed()
        );
        // Shutdown-killed (SIGKILL): Exit, not Error — 128 + 9.
        assert_eq!(
            frames.last().unwrap(),
            &Response::Exit { id: 12, code: 137 }
        );
    }

    #[cfg(unix)]
    mod roots {
        use super::*;
        use crate::roots::RootSet;

        /// A base temp dir with `root/` (the daemon root) and an
        /// `outside/` sibling the manager must refuse.
        fn fixture() -> (PathBuf, PathBuf, Arc<RootSet>) {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "kestrel-exec-roots-{}-{unique}",
                std::process::id()
            ));
            let root = base.join("root");
            let outside = base.join("outside");
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let roots = Arc::new(RootSet::new([root.clone()]).unwrap());
            (base, outside, roots)
        }

        #[test]
        fn cwd_outside_roots_is_forbidden_and_spawns_nothing() {
            let (base, outside, roots) = fixture();
            let marker = outside.join("marker");
            let (tx, rx) = channel();
            let manager = ExecManager::with_roots(tx, roots);
            manager.spawn(
                20,
                "sh",
                &["-c".to_string(), "touch marker".to_string()],
                Some(outside.to_str().unwrap()),
                &[],
            );
            let frame = rx.recv_timeout(TIMEOUT).expect("no frame");
            assert!(
                matches!(&frame, Response::Error { id: 20, code: ErrorCode::Forbidden, message } if message.contains("outside the daemon roots")),
                "unexpected frame: {frame:?}"
            );
            assert!(!marker.exists(), "forbidden exec must not spawn");
            assert_eq!(manager.running_count(), 0);
            // The daemon keeps serving, and the id is reusable.
            manager.spawn(20, "echo", &["ok".to_string()], None, &[]);
            let frames = collect_until_terminal(&rx, 20);
            assert_eq!(output_text(&frames, Stream::Stdout), "ok\n");
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn relative_and_missing_cwd_resolve_to_first_root() {
            let (base, _outside, roots) = fixture();
            let root_name = roots
                .first_root()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let (tx, rx) = channel();
            let manager = ExecManager::with_roots(tx, roots);
            // Relative cwd: inside the first root.
            manager.spawn(
                21,
                "sh",
                &["-c".to_string(), "pwd".to_string()],
                Some("sub"),
                &[],
            );
            let frames = collect_until_terminal(&rx, 21);
            let pwd = output_text(&frames, Stream::Stdout);
            assert!(pwd.trim_end().ends_with("sub"), "pwd was {pwd:?}");
            assert!(pwd.contains(&root_name), "pwd was {pwd:?}");
            // Missing cwd: the first root itself.
            manager.spawn(22, "sh", &["-c".to_string(), "pwd".to_string()], None, &[]);
            let frames = collect_until_terminal(&rx, 22);
            let pwd = output_text(&frames, Stream::Stdout);
            assert!(pwd.trim_end().ends_with(&root_name), "pwd was {pwd:?}");
            // An escaping relative cwd is refused.
            manager.spawn(23, "echo", &["no".to_string()], Some("../outside"), &[]);
            let frame = rx.recv_timeout(TIMEOUT).expect("no frame");
            assert!(matches!(
                frame,
                Response::Error {
                    id: 23,
                    code: ErrorCode::Forbidden,
                    ..
                }
            ));
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
