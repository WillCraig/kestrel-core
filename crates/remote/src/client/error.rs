//! Error type for the SSH client transport.

use std::fmt;
use std::time::Duration;

/// Errors returned by the client transport.
///
/// This type doubles as the `russh::client::Handler` error type, so host-key
/// rejections detected during the handshake surface to the caller instead of
/// being flattened into a generic transport error.
#[derive(Debug)]
pub enum Error {
    /// Underlying I/O failure (TCP connect, reading the identity file, …).
    Io(std::io::Error),
    /// Failure inside russh itself (protocol, crypto, channel plumbing).
    Russh(russh::Error),
    /// The server rejected the public-key authentication attempt.
    AuthFailed,
    /// The host key is unknown and was rejected by the verifier.
    HostKeyRejected {
        /// SHA-256 fingerprint of the presented host key (base64, no padding).
        fingerprint: String,
    },
    /// The host key differs from the key recorded in known_hosts.
    ///
    /// This is never auto-trusted: a changed key may mean a
    /// man-in-the-middle attack.
    HostKeyChanged {
        /// SHA-256 fingerprint of the presented host key.
        fingerprint: String,
        /// 1-based line number of the recorded entry in known_hosts.
        line: usize,
    },
    /// Reading or parsing the known_hosts file failed.
    KnownHosts(russh::keys::Error),
    /// Parsing an identity (private key) failed.
    BadKey(russh::keys::Error),
    /// A connect or handshake exceeded the configured timeout.
    Timeout,
    /// A caller-chosen deadline expired before the operation
    /// completed (see the `*_timeout` variants on
    /// [`DaemonChannel`](super::DaemonChannel) /
    /// [`SshConnection`](super::SshConnection)). Distinct from
    /// [`Timeout`](Error::Timeout), which is reserved for the
    /// connection-setup deadline, so callers can tell *which*
    /// phase stalled and after how long.
    DeadlineExceeded {
        /// The operation that stalled (e.g. `"DaemonChannel::recv"`,
        /// `"SshConnection::exec"`).
        operation: &'static str,
        /// The deadline that expired.
        timeout: Duration,
    },
    /// A one-shot remote command produced more output on one stream
    /// than the caller's cap allows (see
    /// [`ExecLimits`](super::ExecLimits)). The command's channel is
    /// dropped; no partial output is returned.
    OutputTooLarge {
        /// The command that was executed on the host.
        command: String,
        /// The stream that overflowed: `"stdout"` or `"stderr"`.
        stream: &'static str,
        /// The configured cap for that stream, in bytes.
        limit: usize,
    },
    /// A caller argument is invalid (e.g. `max_attempts == 0` in
    /// [`connect_with_backoff`](super::connect_with_backoff)) —
    /// a programming error, not a network condition.
    InvalidArgument(String),
    /// The peer closed the channel or connection mid-operation.
    Closed,
    /// A frame from the daemon could not be decoded.
    Protocol(kestrel_remote_proto::DecodeError),
    /// An outgoing request could not be framed: its encoding
    /// exceeds the protocol frame limit, or serialization failed.
    /// Returned instead of panicking at the sender.
    Encode(kestrel_remote_proto::EncodeError),
    /// The daemon answered with an unexpected protocol version.
    ProtocolMismatch {
        /// Protocol version the client speaks.
        expected: u32,
        /// Protocol version the daemon reported.
        got: u32,
    },
    /// The daemon answered a request with `Response::Error`.
    RemoteError(String),
    /// A remote shell command exited non-zero (or produced no exit status).
    RemoteCommand {
        /// The command that was executed on the host.
        command: String,
        /// Exit status, if the server reported one.
        status: Option<u32>,
        /// Captured stderr (lossy UTF-8).
        stderr: String,
    },
    /// The host OS/architecture is not one Kestrel ships a daemon for.
    UnsupportedHost(String),
    /// No supplied daemon binary matches the detected host.
    NoMatchingDaemon {
        /// Detected host OS (`linux` / `macos`).
        os: String,
        /// Detected host architecture (`x86_64` / `aarch64`).
        arch: String,
    },
    /// `$HOME` on the host did not look like an absolute path.
    InvalidRemoteHome(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o error: {e}"),
            Error::Russh(e) => write!(f, "ssh error: {e}"),
            Error::AuthFailed => write!(f, "server rejected public-key authentication"),
            Error::HostKeyRejected { fingerprint } => {
                write!(f, "unknown host key rejected (SHA256:{fingerprint})")
            }
            Error::HostKeyChanged { fingerprint, line } => write!(
                f,
                "host key changed (known_hosts line {line}, SHA256:{fingerprint}); refusing to connect"
            ),
            Error::KnownHosts(e) => write!(f, "known_hosts error: {e}"),
            Error::BadKey(e) => write!(f, "invalid identity key: {e}"),
            Error::Timeout => write!(f, "connection timed out"),
            Error::DeadlineExceeded {
                operation,
                timeout,
            } => write!(f, "{operation} timed out after {timeout:?}"),
            Error::OutputTooLarge {
                command,
                stream,
                limit,
            } => write!(
                f,
                "remote command `{command}` produced more than {limit} bytes of {stream} output"
            ),
            Error::InvalidArgument(message) => write!(f, "invalid argument: {message}"),
            Error::Closed => write!(f, "connection closed by peer"),
            Error::Protocol(e) => write!(f, "daemon protocol error: {e}"),
            Error::Encode(e) => write!(f, "cannot frame request: {e}"),
            Error::ProtocolMismatch { expected, got } => write!(
                f,
                "daemon protocol mismatch: client speaks {expected}, daemon speaks {got}"
            ),
            Error::RemoteError(m) => write!(f, "daemon error: {m}"),
            Error::RemoteCommand {
                command,
                status,
                stderr,
            } => write!(
                f,
                "remote command `{command}` failed (status {status:?}): {}",
                stderr.trim()
            ),
            Error::UnsupportedHost(what) => write!(f, "unsupported host: {what}"),
            Error::NoMatchingDaemon { os, arch } => {
                write!(f, "no kestrel-remote binary for {os}/{arch}")
            }
            Error::InvalidRemoteHome(h) => write!(f, "invalid remote $HOME: {h:?}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Russh(e) => Some(e),
            Error::KnownHosts(e) => Some(e),
            Error::BadKey(e) => Some(e),
            Error::Protocol(e) => Some(e),
            Error::Encode(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<russh::Error> for Error {
    fn from(e: russh::Error) -> Self {
        Error::Russh(e)
    }
}

impl From<russh::keys::Error> for Error {
    fn from(e: russh::keys::Error) -> Self {
        Error::KnownHosts(e)
    }
}

impl From<kestrel_remote_proto::DecodeError> for Error {
    fn from(e: kestrel_remote_proto::DecodeError) -> Self {
        Error::Protocol(e)
    }
}

impl From<kestrel_remote_proto::EncodeError> for Error {
    fn from(e: kestrel_remote_proto::EncodeError) -> Self {
        Error::Encode(e)
    }
}

/// Convenience alias used throughout the client.
pub type Result<T> = std::result::Result<T, Error>;

/// The deadline instant for a caller-chosen `timeout`, or `None`
/// (unbounded) when `timeout` is zero — the convention shared by
/// [`ConnectionConfig::connect_timeout`](super::ConnectionConfig::connect_timeout)
/// and the bootstrap command timeout.
pub(crate) fn deadline_from(timeout: Duration) -> Option<tokio::time::Instant> {
    if timeout.is_zero() {
        None
    } else {
        Some(tokio::time::Instant::now() + timeout)
    }
}

/// Awaits `fut` under `deadline`, failing with
/// [`Error::DeadlineExceeded`] for `operation` when it expires.
/// `timeout` is the original duration, reported in the error; with
/// no deadline (`None`) the future simply runs to completion.
pub(crate) async fn with_deadline<T>(
    operation: &'static str,
    timeout: Duration,
    deadline: Option<tokio::time::Instant>,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        None => fut.await,
        Some(deadline) => match tokio::time::timeout_at(deadline, fut).await {
            Ok(result) => result,
            Err(_) => Err(Error::DeadlineExceeded { operation, timeout }),
        },
    }
}
