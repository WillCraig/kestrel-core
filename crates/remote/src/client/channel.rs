//! Framed duplex channel to the `kestrel-remote --stdio` daemon.
//!
//! The daemon speaks length-prefixed JSON frames (see
//! `kestrel-remote-proto`) over the stdin/stdout of a process started with
//! SSH `exec`. [`DaemonChannel`] turns an russh session channel into
//! `send(&Request)` / `recv() -> Response` message passing used by every
//! other remote feature (exec, LSP piping, terminals, search).
//!
//! [`FrameStream`] is the pure buffering half: it accepts arbitrary byte
//! chunks (SSH packet boundaries do not align with frame boundaries) and
//! yields whole frames. It is fuzzed directly.

use std::io::Cursor;
use std::time::Duration;

use kestrel_remote_proto::{decode, try_encode, Capabilities, Request, Response, PROTOCOL_VERSION};
use russh::ChannelMsg;
use serde::de::DeserializeOwned;

use super::error::{deadline_from, Error, Result};

/// Incremental frame decoder over an append-only byte buffer.
#[derive(Debug, Clone, Default)]
pub struct FrameStream {
    buf: Vec<u8>,
}

impl FrameStream {
    /// Creates an empty stream.
    #[must_use]
    pub fn new() -> Self {
        FrameStream { buf: Vec::new() }
    }

    /// Appends bytes received from the channel.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Number of bytes currently buffered (a partial frame, usually).
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Drops all buffered bytes.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Decodes the next complete message, if one is buffered.
    ///
    /// Returns `Ok(None)` when more bytes are needed. A malformed frame is
    /// a hard error: the stream cannot resynchronise, so callers should
    /// drop the connection.
    ///
    /// # Errors
    ///
    /// [`Error::Protocol`] if the buffered bytes contain an invalid frame.
    pub fn next_message<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        match decode::<T>(&self.buf)? {
            Some((msg, used)) => {
                self.buf.drain(..used);
                Ok(Some(msg))
            }
            None => Ok(None),
        }
    }
}

/// Output captured from a one-shot remote command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit status reported by the server, if any.
    pub status: Option<u32>,
    /// All stdout bytes.
    pub stdout: Vec<u8>,
    /// All stderr bytes (SSH extended data, code 1).
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// True when the command reported exit status 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    /// stdout as lossy UTF-8 (remote output is not guaranteed UTF-8).
    #[must_use]
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// stderr as lossy UTF-8.
    #[must_use]
    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// A framed connection to the daemon process on the remote host.
///
/// One `DaemonChannel` owns one SSH session channel running
/// `kestrel-remote --stdio`. Requests are multiplexed by the `id` inside
/// each [`Request`]; use [`DaemonChannel::call`] for simple
/// request/response, or `send`/`recv` directly for streamed features.
/// Bound on daemon stderr retained for diagnostics (`call` surfaces it
/// when the channel closes without a frame, e.g. the daemon exiting at
/// startup with a bad `--root`).
const MAX_DIAGNOSTIC_STDERR: usize = 16 * 1024;

/// Deadline applied by [`DaemonChannel::close`] itself: closing is
/// best-effort, so a wedged peer must not hang teardown forever.
pub const DEFAULT_DAEMON_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct DaemonChannel {
    channel: russh::Channel<russh::client::Msg>,
    frames: FrameStream,
    /// Daemon stderr seen on the channel (SSH extended data), bounded
    /// to the most recent [`MAX_DIAGNOSTIC_STDERR`] bytes. The daemon
    /// keeps stdout for the wire, so anything here is a diagnostic —
    /// most importantly why it exited before answering.
    stderr: Vec<u8>,
    /// Exit status reported when the daemon channel closed, if any.
    exit_status: Option<u32>,
}

/// Frames one outgoing request, failing with [`Error::Encode`]
/// instead of panicking when the encoding exceeds `MAX_FRAME`
/// (the daemon side enforces the same bound via `try_encode`).
/// Protocol v1 has no chunked writes, so an oversize request
/// (e.g. a >16 MiB `FsWrite`) fails cleanly here.
fn frame_request(req: &Request) -> Result<Vec<u8>> {
    Ok(try_encode(req)?)
}

impl DaemonChannel {
    pub(crate) fn new(channel: russh::Channel<russh::client::Msg>) -> Self {
        DaemonChannel {
            channel,
            frames: FrameStream::new(),
            stderr: Vec::new(),
            exit_status: None,
        }
    }

    /// Sends one framed request to the daemon.
    ///
    /// # Errors
    ///
    /// [`Error::Encode`] if the request cannot be framed (its
    /// encoding exceeds the protocol frame limit);
    /// [`Error::Russh`] if the SSH channel is closed.
    pub async fn send(&self, req: &Request) -> Result<()> {
        self.send_timeout(req, Duration::ZERO).await
    }

    /// Sends one framed request under a caller-chosen deadline.
    ///
    /// A half-open connection (e.g. after the iPad slept) can stall
    /// the write until TCP retransmit expiry, far past the SSH
    /// keepalive interval; `timeout` bounds that wait.
    /// `Duration::ZERO` disables the deadline (the same convention
    /// as [`send`](DaemonChannel::send)).
    ///
    /// # Errors
    ///
    /// [`Error::DeadlineExceeded`] (`"DaemonChannel::send"`) when
    /// the deadline expires; otherwise as [`send`](DaemonChannel::send).
    pub async fn send_timeout(&self, req: &Request, timeout: Duration) -> Result<()> {
        self.send_until(req, deadline_from(timeout), timeout).await
    }

    async fn send_until(
        &self,
        req: &Request,
        deadline: Option<tokio::time::Instant>,
        timeout: Duration,
    ) -> Result<()> {
        let bytes = frame_request(req)?;
        let send = self.channel.data(Cursor::new(bytes));
        match deadline {
            None => send.await.map_err(Error::Russh),
            Some(deadline) => match tokio::time::timeout_at(deadline, send).await {
                Ok(result) => result.map_err(Error::Russh),
                Err(_) => Err(Error::DeadlineExceeded {
                    operation: "DaemonChannel::send",
                    timeout,
                }),
            },
        }
    }

    /// Daemon stderr captured so far (bounded; see
    /// [`MAX_DIAGNOSTIC_STDERR`]), or empty when the daemon has said
    /// nothing. When the channel closes, [`call`](DaemonChannel::call)
    /// surfaces this text so startup failures (bad `--root`, corrupt
    /// binary) are diagnosable instead of a bare `Closed`.
    #[must_use]
    pub fn stderr_so_far(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Exit status the daemon reported when its channel closed, if any.
    #[must_use]
    pub fn exit_status(&self) -> Option<u32> {
        self.exit_status
    }

    /// The error for a channel that closed without another frame:
    /// a `RemoteCommand` carrying the daemon's exit status and stderr
    /// when it reported either, else the plain `Closed`.
    fn closed_error(&self) -> Error {
        if self.exit_status.is_some() || !self.stderr.is_empty() {
            Error::RemoteCommand {
                command: "kestrel-remote --stdio".to_string(),
                status: self.exit_status,
                stderr: self.stderr_so_far(),
            }
        } else {
            Error::Closed
        }
    }

    /// Awaits the next framed response from the daemon.
    ///
    /// Returns `Ok(None)` when the daemon closes the channel. Daemon
    /// stderr and exit status received along the way are retained
    /// (see [`stderr_so_far`](DaemonChannel::stderr_so_far)) instead of
    /// being discarded.
    ///
    /// # Errors
    ///
    /// [`Error::Protocol`] on a malformed frame.
    pub async fn recv(&mut self) -> Result<Option<Response>> {
        self.recv_timeout(Duration::ZERO).await
    }

    /// Awaits the next framed response under a caller-chosen deadline
    /// covering the whole receive (including any partial-frame and
    /// stderr messages consumed along the way).
    /// `Duration::ZERO` disables the deadline.
    ///
    /// On expiry the partially-consumed state is retained — bytes
    /// of an incomplete frame stay buffered and daemon stderr is
    /// kept — so a later `recv` can still complete the frame.
    ///
    /// # Errors
    ///
    /// [`Error::DeadlineExceeded`] (`"DaemonChannel::recv"`) when
    /// the deadline expires; otherwise as [`recv`](DaemonChannel::recv).
    pub async fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<Response>> {
        self.recv_until(deadline_from(timeout), timeout).await
    }

    async fn recv_until(
        &mut self,
        deadline: Option<tokio::time::Instant>,
        timeout: Duration,
    ) -> Result<Option<Response>> {
        loop {
            if let Some(resp) = self.frames.next_message::<Response>()? {
                return Ok(Some(resp));
            }
            let msg = match deadline {
                None => self.channel.wait().await,
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, self.channel.wait()).await {
                        Ok(msg) => msg,
                        Err(_) => {
                            return Err(Error::DeadlineExceeded {
                                operation: "DaemonChannel::recv",
                                timeout,
                            });
                        }
                    }
                }
            };
            match msg {
                Some(ChannelMsg::Data { data }) => {
                    self.frames.push(&data);
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    self.stderr.extend_from_slice(&data);
                    if self.stderr.len() > MAX_DIAGNOSTIC_STDERR {
                        let excess = self.stderr.len() - MAX_DIAGNOSTIC_STDERR;
                        self.stderr.drain(..excess);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    self.exit_status = Some(exit_status);
                }
                Some(ChannelMsg::Close) => return Ok(None),
                Some(ChannelMsg::Eof) => {
                    // EOF precedes Close in the SSH channel lifecycle;
                    // keep reading until Close / channel end.
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// Sends `req` and awaits the first response.
    ///
    /// Suitable for simple request/response exchanges. Streaming features
    /// should use [`DaemonChannel::send`] / [`DaemonChannel::recv`] and
    /// demultiplex by request id themselves.
    ///
    /// # Errors
    ///
    /// [`Error::Closed`] if the daemon closes the channel first
    /// (or [`Error::RemoteCommand`] carrying its exit status and
    /// stderr when it reported either),
    /// [`Error::Protocol`] on a malformed frame,
    /// [`Error::Encode`] if the request cannot be framed (its
    /// encoding exceeds the protocol frame limit).
    pub async fn call(&mut self, req: &Request) -> Result<Response> {
        self.call_timeout(req, Duration::ZERO).await
    }

    /// Sends `req` and awaits the first response under one
    /// caller-chosen deadline covering both legs.
    /// `Duration::ZERO` disables the deadline.
    ///
    /// # Errors
    ///
    /// [`Error::DeadlineExceeded`] naming the leg that stalled
    /// (`"DaemonChannel::send"` or `"DaemonChannel::recv"`) when
    /// the deadline expires; otherwise as
    /// [`call`](DaemonChannel::call).
    pub async fn call_timeout(&mut self, req: &Request, timeout: Duration) -> Result<Response> {
        let deadline = deadline_from(timeout);
        self.send_until(req, deadline, timeout).await?;
        match self.recv_until(deadline, timeout).await? {
            Some(resp) => Ok(resp),
            None => Err(self.closed_error()),
        }
    }

    /// Performs the protocol handshake: sends `Hello { id }` with this
    /// client's protocol major and `capabilities`, and returns
    /// `(negotiated_protocol, daemon_version, negotiated_capabilities)`
    /// from the daemon's `Pong`.
    ///
    /// # Errors
    ///
    /// [`Error::RemoteError`] if the daemon answers with `Response::Error`
    /// (e.g. an unsupported protocol major),
    /// [`Error::RemoteCommand`] on any other unexpected response.
    pub async fn hello(
        &mut self,
        id: u64,
        capabilities: Capabilities,
    ) -> Result<(u32, String, Capabilities)> {
        self.hello_timeout(id, capabilities, Duration::ZERO).await
    }

    /// Performs the protocol handshake under a caller-chosen
    /// deadline covering the send and the wait for `Pong`.
    /// `Duration::ZERO` disables the deadline.
    ///
    /// # Errors
    ///
    /// As [`hello`](DaemonChannel::hello), plus
    /// [`Error::DeadlineExceeded`] when the deadline expires.
    pub async fn hello_timeout(
        &mut self,
        id: u64,
        capabilities: Capabilities,
        timeout: Duration,
    ) -> Result<(u32, String, Capabilities)> {
        let req = Request::Hello {
            id,
            protocol: PROTOCOL_VERSION,
            version: crate::VERSION.to_string(),
            capabilities,
            auth_token: None,
        };
        match self.call_timeout(&req, timeout).await? {
            Response::Pong {
                protocol,
                version,
                capabilities,
                ..
            } => Ok((protocol, version, capabilities)),
            Response::Error { message, .. } => Err(Error::RemoteError(message)),
            other => Err(Error::RemoteCommand {
                command: "kestrel-remote --stdio (hello)".to_string(),
                status: None,
                stderr: format!("unexpected response: {other:?}"),
            }),
        }
    }

    /// Sends EOF and closes the channel (best effort), bounded by
    /// [`DEFAULT_DAEMON_CLOSE_TIMEOUT`] so a wedged peer cannot
    /// hang teardown.
    pub async fn close(&mut self) {
        self.close_timeout(DEFAULT_DAEMON_CLOSE_TIMEOUT).await;
    }

    /// Sends EOF and closes the channel (best effort) under a
    /// caller-chosen deadline covering both steps.
    /// `Duration::ZERO` waits unbounded.
    pub async fn close_timeout(&mut self, timeout: Duration) {
        let close = async {
            let _ = self.channel.eof().await;
            let _ = self.channel.close().await;
        };
        match deadline_from(timeout) {
            None => close.await,
            Some(deadline) => {
                let _ = tokio::time::timeout_at(deadline, close).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_remote_proto::encode;

    fn pong(id: u64) -> Response {
        Response::Pong {
            id,
            protocol: 0,
            version: "0.1.0".to_string(),
            capabilities: Capabilities::default(),
        }
    }

    #[test]
    fn decodes_frame_in_one_push() {
        let mut s = FrameStream::new();
        s.push(&encode(&pong(3)));
        assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(3)));
        assert_eq!(s.buffered(), 0);
        assert_eq!(s.next_message::<Response>().unwrap(), None);
    }

    #[test]
    fn decodes_multiple_frames_from_one_push() {
        let mut bytes = encode(&pong(1));
        bytes.extend_from_slice(&encode(&pong(2)));
        let mut s = FrameStream::new();
        s.push(&bytes);
        assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(1)));
        assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(2)));
    }

    #[test]
    fn waits_for_partial_frame() {
        let bytes = encode(&pong(9));
        let mut s = FrameStream::new();
        for chunk in bytes.chunks(3) {
            s.push(chunk);
        }
        // Only complete after the final chunk above (chunks(3) fed all);
        // now verify incremental behaviour on a fresh stream.
        assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(9)));

        let mut s = FrameStream::new();
        s.push(&bytes[..5]);
        assert_eq!(s.next_message::<Response>().unwrap(), None);
        assert_eq!(s.buffered(), 5);
        s.push(&bytes[5..]);
        assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(9)));
    }

    #[test]
    fn garbage_frame_is_protocol_error() {
        let mut s = FrameStream::new();
        // Length prefix claims 4 bytes; payload is not JSON.
        s.push(&[0, 0, 0, 4, b'x', b'x', b'x', b'x']);
        match s.next_message::<Response>() {
            Err(Error::Protocol(_)) => {}
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[test]
    fn oversized_frame_prefix_is_rejected() {
        let mut s = FrameStream::new();
        s.push(&u32::MAX.to_be_bytes());
        assert!(matches!(
            s.next_message::<Response>(),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn clear_drops_partial_frame() {
        let mut s = FrameStream::new();
        s.push(&encode(&pong(1))[..4]);
        s.clear();
        assert_eq!(s.buffered(), 0);
        assert_eq!(s.next_message::<Response>().unwrap(), None);
    }

    #[test]
    fn command_output_helpers() {
        let out = CommandOutput {
            status: Some(0),
            stdout: b"hi\xff\n".to_vec(),
            stderr: Vec::new(),
        };
        assert!(out.success());
        assert!(out.stdout_str().starts_with("hi"));
        let failed = CommandOutput {
            status: Some(3),
            stdout: Vec::new(),
            stderr: b"boom".to_vec(),
        };
        assert!(!failed.success());
        assert_eq!(failed.stderr_str(), "boom");
    }

    #[test]
    fn frame_request_rejects_oversize_instead_of_panicking() {
        // Regression: send() used the panicking encode(), so a
        // >MAX_FRAME request (e.g. a huge FsWrite) panicked the
        // calling task. Framing must fail with a typed error.
        let req = Request::FsWrite {
            id: 1,
            path: "big.txt".to_string(),
            data: "x".repeat(17 << 20),
            atomic: false,
        };
        let err = frame_request(&req).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Encode(kestrel_remote_proto::EncodeError::TooLarge(_))
            ),
            "expected Encode(TooLarge), got {err:?}"
        );
        // Small requests still frame fine.
        let small = Request::FsWrite {
            id: 2,
            path: "small.txt".to_string(),
            data: "hi".to_string(),
            atomic: false,
        };
        assert!(frame_request(&small).is_ok());
    }

    mod prop_tests {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn arbitrary_bytes_never_panic() {
            property(gens::bytes_len(0..512), |_cx, data: Vec<u8>| {
                let mut s = FrameStream::new();
                let mut rest = data.as_slice();
                // Feed in odd-sized chunks, draining as we go.
                while !rest.is_empty() {
                    let n = rest.len().min(7);
                    s.push(&rest[..n]);
                    rest = &rest[n..];
                    let _ = s.next_message::<Response>();
                }
                let _ = s.next_message::<Response>();
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn split_frames_decode_identically() {
            property(
                gens::tuple((
                    gens::u64_range(u64::MIN..=u64::MAX),
                    gens::usize_range(0..=63),
                )),
                |_cx, (id, split): (u64, usize)| {
                    let bytes = encode(&pong(id));
                    let split = split.min(bytes.len());
                    let mut s = FrameStream::new();
                    s.push(&bytes[..split]);
                    let early = s.next_message::<Response>().unwrap();
                    if split < bytes.len() {
                        prop_assert!(early.is_none());
                    }
                    s.push(&bytes[split..]);
                    prop_assert_eq!(s.next_message::<Response>().unwrap(), Some(pong(id)));
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
