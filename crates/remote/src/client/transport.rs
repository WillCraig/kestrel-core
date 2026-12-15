//! SSH connection establishment and low-level channel operations.
//!
//! [`SshConnection::connect`] performs the TCP connection, the SSH
//! handshake (with host-key verification delegated to the configured
//! [`HostKeyVerifier`](super::HostKeyVerifier)) and public-key
//! authentication with the configured [`Identity`](super::Identity).
//! Everything is in-process via russh — no `ssh` executable is spawned, so
//! this works inside the iOS sandbox.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::ChannelMsg;

use super::channel::CommandOutput;
use super::config::{ConnectionConfig, IdentityKind};
use super::error::{deadline_from, with_deadline, Error, Result};
use super::host::shell_quote;
use super::known_hosts::{fingerprint_of, HostKeyVerifier};

/// russh client handler: forwards host-key checks to the
/// [`HostKeyVerifier`] from the connection config.
pub struct ClientHandler {
    host: String,
    port: u16,
    verifier: Arc<dyn HostKeyVerifier>,
}

impl russh::client::Handler for ClientHandler {
    type Error = Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Error> {
        let public_key = server_public_key.public_key();
        // russh would turn a plain `false` into its generic UnknownKey
        // error; raising our typed error keeps the fingerprint available
        // to the caller (and to the UI prompt flow).
        match self.verifier.verify(&self.host, self.port, &public_key) {
            Ok(true) => Ok(true),
            Ok(false) => Err(Error::HostKeyRejected {
                fingerprint: fingerprint_of(&public_key),
            }),
            Err(e) => Err(e),
        }
    }
}

/// Default per-stream output cap for [`SshConnection::exec`]: one-shot
/// calls buffer their output in memory, so 1 MiB per stream is far
/// above any bootstrap probe (`uname`, `--version`, `$HOME`) while
/// keeping a chatty command from exhausting the iPad's memory.
pub const DEFAULT_MAX_EXEC_OUTPUT_BYTES: usize = 1024 * 1024;

/// How long a failed upload's stderr tail is retained for the error
/// message (the most recent bytes win, mirroring the daemon
/// channel's diagnostic bound).
const MAX_UPLOAD_STDERR_BYTES: usize = 64 * 1024;

/// Bounds for one-shot [`SshConnection::exec`] calls: per-stream
/// output caps and an optional overall deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecLimits {
    /// Maximum stdout bytes retained (also counted in streaming
    /// mode). `0` means unbounded — only safe when the caller
    /// streams chunks to a sink that discards or bounds them.
    pub max_stdout_bytes: usize,
    /// Maximum stderr bytes retained (also counted in streaming
    /// mode). `0` means unbounded.
    pub max_stderr_bytes: usize,
    /// Deadline for the whole call (open + exec + drain).
    /// `Duration::ZERO` disables it: a stalled host then waits
    /// forever, exactly like the pre-limit `exec`.
    pub timeout: Duration,
}

impl Default for ExecLimits {
    /// [`DEFAULT_MAX_EXEC_OUTPUT_BYTES`] per stream, no deadline.
    fn default() -> Self {
        ExecLimits {
            max_stdout_bytes: DEFAULT_MAX_EXEC_OUTPUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_EXEC_OUTPUT_BYTES,
            timeout: Duration::ZERO,
        }
    }
}

impl ExecLimits {
    /// Builder-style deadline override.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Builder-style escape hatch removing both output caps
    /// (deadline unchanged). Prefer streaming with a sink over
    /// buffering unbounded output.
    #[must_use]
    pub fn unbounded_output(mut self) -> Self {
        self.max_stdout_bytes = 0;
        self.max_stderr_bytes = 0;
        self
    }
}

/// Which stream an [`SshConnection::exec_streaming`] chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStream {
    /// Remote stdout (`ChannelMsg::Data`).
    Stdout,
    /// Remote stderr (`ChannelMsg::ExtendedData`).
    Stderr,
}

/// An authenticated SSH connection to one host.
///
/// Cheap [`open_session`](SshConnection::open_session) channels are the
/// unit of work: one-shot commands (detect host, upload) each use their
/// own channel, and the daemon owns a dedicated framed channel (see
/// [`DaemonChannel`](super::DaemonChannel)).
pub struct SshConnection {
    handle: russh::client::Handle<ClientHandler>,
}

impl SshConnection {
    /// Connects and authenticates according to `config`.
    ///
    /// # Errors
    ///
    /// * [`Error::Timeout`] if setup exceeds `config.connect_timeout`;
    /// * [`Error::HostKeyRejected`] / [`Error::HostKeyChanged`] if the
    ///   verifier rejects the host key;
    /// * [`Error::AuthFailed`] if the server rejects the identity;
    /// * [`Error::Russh`] / [`Error::Io`] (via russh) on transport failure.
    ///
    /// For automatic retries wrap this with
    /// [`connect_with_backoff`](super::connect_with_backoff).
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        // One deadline for the whole setup — TCP connect, SSH
        // handshake *and* authentication (issue #403). Previously the
        // timeout wrapped only `russh::client::connect`, so a host
        // that completed the handshake but stalled auth (sleeping
        // Mac, wedged sshd) hung the connect — and any
        // `connect_with_backoff` retry loop — forever.
        if config.connect_timeout.is_zero() {
            Self::connect_inner(config).await
        } else {
            match tokio::time::timeout(config.connect_timeout, Self::connect_inner(config)).await {
                Ok(result) => result,
                Err(_) => Err(Error::Timeout),
            }
        }
    }

    /// The unbounded setup half of [`SshConnection::connect`]:
    /// TCP + handshake, RSA hash probe, public-key auth. Callers
    /// apply the configured deadline (see `connect`).
    async fn connect_inner(config: &ConnectionConfig) -> Result<Self> {
        let russh_config = Arc::new(russh::client::Config {
            keepalive_interval: Some(Duration::from_secs(15)),
            ..Default::default()
        });
        let handler = ClientHandler {
            host: config.host.clone(),
            port: config.port,
            verifier: Arc::clone(&config.verifier),
        };
        let mut handle =
            russh::client::connect(russh_config, (config.host.as_str(), config.port), handler)
                .await?;
        // RSA signatures must use a hash the server advertised in
        // `server-sig-algs` (legacy SHA-1 `ssh-rsa` is widely rejected);
        // other key types ignore the hash argument.
        let hash_alg = if config.identity.kind() == IdentityKind::Rsa {
            match handle.best_supported_rsa_hash().await {
                Ok(Some(Some(alg))) => Some(alg),
                _ => Some(HashAlg::Sha256),
            }
        } else {
            None
        };
        let auth = handle
            .authenticate_publickey(
                config.username.clone(),
                PrivateKeyWithHashAlg::new(config.identity.private_key(), hash_alg),
            )
            .await?;
        if !auth.success() {
            return Err(Error::AuthFailed);
        }
        Ok(SshConnection { handle })
    }

    /// Opens a new session channel.
    ///
    /// # Errors
    ///
    /// [`Error::Russh`] if the connection is closed or the server refuses
    /// the channel.
    pub async fn open_session(&self) -> Result<russh::Channel<russh::client::Msg>> {
        self.handle
            .channel_open_session()
            .await
            .map_err(Error::Russh)
    }

    /// Opens a new session channel under a caller-chosen deadline.
    /// `Duration::ZERO` disables the deadline.
    ///
    /// # Errors
    ///
    /// [`Error::DeadlineExceeded`] (`"SshConnection::open_session"`)
    /// when the deadline expires; otherwise as
    /// [`open_session`](SshConnection::open_session).
    pub async fn open_session_timeout(
        &self,
        timeout: Duration,
    ) -> Result<russh::Channel<russh::client::Msg>> {
        with_deadline(
            "SshConnection::open_session",
            timeout,
            deadline_from(timeout),
            self.open_session(),
        )
        .await
    }

    /// Runs `command` in a remote shell and collects stdout/stderr/status.
    ///
    /// The command is passed to the host's shell via SSH `exec` (this is
    /// the remote side's shell — the local side never spawns a process).
    /// Callers must quote interpolated values with
    /// [`shell_quote`](super::host::shell_quote).
    ///
    /// Output is capped at [`DEFAULT_MAX_EXEC_OUTPUT_BYTES`] per
    /// stream; there is no deadline. Use
    /// [`exec_with_limits`](SshConnection::exec_with_limits) for a
    /// caller-chosen cap/deadline or
    /// [`exec_streaming`](SshConnection::exec_streaming) to avoid
    /// buffering entirely.
    ///
    /// # Errors
    ///
    /// [`Error::OutputTooLarge`] past the default cap,
    /// [`Error::Russh`] if the channel fails. A non-zero exit status is
    /// *not* an error; inspect [`CommandOutput::status`].
    pub async fn exec(&self, command: &str) -> Result<CommandOutput> {
        self.exec_with_limits(command, ExecLimits::default()).await
    }

    /// Runs `command` under explicit `limits` (per-stream output
    /// caps and an optional deadline), collecting stdout/stderr.
    ///
    /// # Errors
    ///
    /// [`Error::OutputTooLarge`] when output exceeds a cap,
    /// [`Error::DeadlineExceeded`] (`"SshConnection::exec"`) when
    /// the deadline expires, [`Error::Russh`] if the channel
    /// fails. A non-zero exit status is *not* an error.
    pub async fn exec_with_limits(
        &self,
        command: &str,
        limits: ExecLimits,
    ) -> Result<CommandOutput> {
        self.exec_inner(command, limits, None::<fn(ExecStream, &[u8])>)
            .await
    }

    /// Runs `command` under `limits`, delivering each chunk to
    /// `sink` (in arrival order, tagged by stream) instead of
    /// buffering it: the returned [`CommandOutput`] carries only
    /// the exit status, with empty stdout/stderr vectors.
    ///
    /// Caps still count streamed bytes, so set them to `0` (see
    /// [`ExecLimits::unbounded_output`]) when the sink discards or
    /// otherwise bounds what it receives — and prefer a deadline,
    /// since unbounded output under a zero cap is the caller's
    /// responsibility to bound in the sink.
    ///
    /// # Errors
    ///
    /// As [`exec_with_limits`](SshConnection::exec_with_limits).
    pub async fn exec_streaming<F>(
        &self,
        command: &str,
        limits: ExecLimits,
        sink: F,
    ) -> Result<CommandOutput>
    where
        F: FnMut(ExecStream, &[u8]),
    {
        self.exec_inner(command, limits, Some(sink)).await
    }

    async fn exec_inner<F>(
        &self,
        command: &str,
        limits: ExecLimits,
        mut sink: Option<F>,
    ) -> Result<CommandOutput>
    where
        F: FnMut(ExecStream, &[u8]),
    {
        let deadline = deadline_from(limits.timeout);
        let mut channel = with_deadline(
            "SshConnection::exec",
            limits.timeout,
            deadline,
            self.open_session(),
        )
        .await?;
        with_deadline("SshConnection::exec", limits.timeout, deadline, async {
            channel
                .exec(false, command.as_bytes())
                .await
                .map_err(Error::Russh)
        })
        .await?;
        let mut out = CommandOutput {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        let mut seen_stdout: usize = 0;
        let mut seen_stderr: usize = 0;
        loop {
            let next = match deadline {
                None => channel.wait().await,
                Some(deadline) => match tokio::time::timeout_at(deadline, channel.wait()).await {
                    Ok(msg) => msg,
                    Err(_) => {
                        return Err(Error::DeadlineExceeded {
                            operation: "SshConnection::exec",
                            timeout: limits.timeout,
                        });
                    }
                },
            };
            let Some(msg) = next else { break };
            match msg {
                ChannelMsg::Data { data } => {
                    seen_stdout += data.len();
                    if limits.max_stdout_bytes > 0 && seen_stdout > limits.max_stdout_bytes {
                        return Err(Error::OutputTooLarge {
                            command: command.to_string(),
                            stream: "stdout",
                            limit: limits.max_stdout_bytes,
                        });
                    }
                    match &mut sink {
                        Some(sink) => sink(ExecStream::Stdout, &data),
                        None => out.stdout.extend_from_slice(&data),
                    }
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    seen_stderr += data.len();
                    if limits.max_stderr_bytes > 0 && seen_stderr > limits.max_stderr_bytes {
                        return Err(Error::OutputTooLarge {
                            command: command.to_string(),
                            stream: "stderr",
                            limit: limits.max_stderr_bytes,
                        });
                    }
                    match &mut sink {
                        Some(sink) => sink(ExecStream::Stderr, &data),
                        None => out.stderr.extend_from_slice(&data),
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    out.status = Some(exit_status);
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(out)
    }

    /// Runs `command` like [`SshConnection::exec`] but converts a non-zero
    /// (or missing) exit status into [`Error::RemoteCommand`].
    pub async fn exec_checked(&self, command: &str) -> Result<CommandOutput> {
        self.exec_checked_with_limits(command, ExecLimits::default())
            .await
    }

    /// Runs `command` like [`SshConnection::exec_with_limits`] but
    /// converts a non-zero (or missing) exit status into
    /// [`Error::RemoteCommand`].
    pub async fn exec_checked_with_limits(
        &self,
        command: &str,
        limits: ExecLimits,
    ) -> Result<CommandOutput> {
        let out = self.exec_with_limits(command, limits).await?;
        if out.status == Some(0) {
            Ok(out)
        } else {
            Err(Error::RemoteCommand {
                command: command.to_string(),
                status: out.status,
                stderr: out.stderr_str(),
            })
        }
    }

    /// Uploads `bytes` to `remote_path` on the host, atomically.
    ///
    /// Bytes are streamed to `<remote_path>.tmp` via a remote
    /// `cat > …,` then `chmod 755` + `mv` rename it into place, so a
    /// half-written daemon is never executed. Parent directories are
    /// created. Implemented over an exec channel rather than SFTP to keep
    /// the dependency surface minimal (and OpenSSH servers need no SFTP
    /// subsystem).
    ///
    /// # Errors
    ///
    /// [`Error::RemoteCommand`] if any remote step fails.
    pub async fn upload(&self, remote_path: &str, bytes: &[u8]) -> Result<()> {
        self.upload_with_limits(remote_path, bytes, ExecLimits::default())
            .await
    }

    /// Uploads like [`upload`](SshConnection::upload) under
    /// explicit `limits`: `limits.timeout` bounds each phase
    /// (write and install) separately, and the install step's
    /// output obeys the per-stream caps. Regardless of limits,
    /// write-phase stderr retained for the error is bounded to
    /// its most recent [`MAX_UPLOAD_STDERR_BYTES`] bytes.
    ///
    /// # Errors
    ///
    /// [`Error::DeadlineExceeded`] (`"SshConnection::upload"`)
    /// when a phase deadline expires; otherwise as
    /// [`upload`](SshConnection::upload).
    pub async fn upload_with_limits(
        &self,
        remote_path: &str,
        bytes: &[u8],
        limits: ExecLimits,
    ) -> Result<()> {
        let tmp_path = format!("{remote_path}.tmp");
        let parent = super::host::remote_parent_dir(remote_path);
        let write_cmd = format!(
            "mkdir -p {} && cat > {}",
            shell_quote(parent),
            shell_quote(&tmp_path)
        );
        let deadline = deadline_from(limits.timeout);
        let mut channel = with_deadline(
            "SshConnection::upload",
            limits.timeout,
            deadline,
            self.open_session(),
        )
        .await?;
        with_deadline("SshConnection::upload", limits.timeout, deadline, async {
            channel
                .exec(false, write_cmd.as_bytes())
                .await
                .map_err(Error::Russh)
        })
        .await?;
        if !bytes.is_empty() {
            with_deadline("SshConnection::upload", limits.timeout, deadline, async {
                channel.data(Cursor::new(bytes)).await.map_err(Error::Russh)
            })
            .await?;
        }
        with_deadline("SshConnection::upload", limits.timeout, deadline, async {
            channel.eof().await.map_err(Error::Russh)
        })
        .await?;
        let mut status: Option<u32> = None;
        let mut stderr: Vec<u8> = Vec::new();
        loop {
            let next = match deadline {
                None => channel.wait().await,
                Some(deadline) => match tokio::time::timeout_at(deadline, channel.wait()).await {
                    Ok(msg) => msg,
                    Err(_) => {
                        return Err(Error::DeadlineExceeded {
                            operation: "SshConnection::upload",
                            timeout: limits.timeout,
                        });
                    }
                },
            };
            let Some(msg) = next else { break };
            match msg {
                ChannelMsg::ExitStatus { exit_status } => {
                    status = Some(exit_status);
                    break;
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    stderr.extend_from_slice(&data);
                    if stderr.len() > MAX_UPLOAD_STDERR_BYTES {
                        let excess = stderr.len() - MAX_UPLOAD_STDERR_BYTES;
                        stderr.drain(..excess);
                    }
                }
                ChannelMsg::Data { .. } => {}
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        // Best-effort teardown, bounded so a wedged peer cannot
        // hang the upload on its way out.
        let _ = tokio::time::timeout(Duration::from_secs(5), channel.close()).await;
        if status != Some(0) {
            return Err(Error::RemoteCommand {
                command: write_cmd,
                status,
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }
        let install_cmd = format!(
            "chmod 755 {} && mv {} {}",
            shell_quote(&tmp_path),
            shell_quote(&tmp_path),
            shell_quote(remote_path)
        );
        self.exec_checked_with_limits(&install_cmd, limits).await?;
        Ok(())
    }

    /// Disconnects gracefully (best effort).
    pub async fn disconnect(&self) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "English")
            .await;
    }
}

/// Connects with retries: exponential backoff with jitter between attempts.
///
/// `max_attempts` counts total tries (so `1` means "no retry"). The last
/// error is returned when attempts are exhausted. Permanent failures
/// fail fast instead of burning the whole backoff schedule: a changed
/// or rejected host key can never succeed on retry (and a prompting
/// verifier must not be re-prompted for the same key), and retrying a
/// rejected key risks server-side account lockout. Everything else
/// (refused connection, timeout, reset) is treated as transient.
///
/// # Errors
///
/// The [`Error`] from the final failed attempt — or from the first
/// attempt for a permanent failure (see above) — or
/// [`Error::InvalidArgument`] if `max_attempts == 0` (a caller bug,
/// not a network timeout).
pub async fn connect_with_backoff(
    config: &ConnectionConfig,
    policy: &super::backoff::BackoffPolicy,
    max_attempts: u32,
) -> Result<SshConnection> {
    if max_attempts == 0 {
        return Err(Error::InvalidArgument(
            "connect_with_backoff: max_attempts must be at least 1".to_string(),
        ));
    }
    // Seed from the wall clock so different app launches jitter differently;
    // secrecy is irrelevant here, only decorrelation.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(std::process::id()) << 32;
    let mut backoff = super::backoff::Backoff::with_seed(*policy, seed);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match SshConnection::connect(config).await {
            Ok(conn) => return Ok(conn),
            Err(e) if attempt >= max_attempts || is_permanent(&e) => return Err(e),
            Err(_) => {
                tokio::time::sleep(backoff.next_delay()).await;
            }
        }
    }
}

/// Whether retrying `connect` after `error` can never succeed and the
/// backoff loop should fail fast instead (see
/// [`connect_with_backoff`]).
fn is_permanent(error: &Error) -> bool {
    matches!(
        error,
        Error::HostKeyChanged { .. } | Error::HostKeyRejected { .. } | Error::AuthFailed
    )
}

#[cfg(test)]
mod tests {
    use super::{is_permanent, ExecLimits, DEFAULT_MAX_EXEC_OUTPUT_BYTES};
    use crate::client::error::Error;
    use std::time::Duration;

    #[test]
    fn exec_limits_default_caps_output_without_deadline() {
        let limits = ExecLimits::default();
        assert_eq!(limits.max_stdout_bytes, DEFAULT_MAX_EXEC_OUTPUT_BYTES);
        assert_eq!(limits.max_stderr_bytes, DEFAULT_MAX_EXEC_OUTPUT_BYTES);
        assert!(limits.timeout.is_zero());

        let timed = limits.with_timeout(Duration::from_secs(3));
        assert_eq!(timed.timeout, Duration::from_secs(3));
        assert_eq!(timed.max_stdout_bytes, DEFAULT_MAX_EXEC_OUTPUT_BYTES);

        let uncapped = timed.unbounded_output();
        assert_eq!(uncapped.max_stdout_bytes, 0);
        assert_eq!(uncapped.max_stderr_bytes, 0);
        assert_eq!(uncapped.timeout, Duration::from_secs(3));
    }

    #[test]
    fn permanent_failures_fail_fast() {
        assert!(is_permanent(&Error::AuthFailed));
        assert!(is_permanent(&Error::HostKeyRejected {
            fingerprint: "x".to_string()
        }));
        assert!(is_permanent(&Error::HostKeyChanged {
            fingerprint: "x".to_string(),
            line: 1
        }));
        assert!(!is_permanent(&Error::Timeout));
        assert!(!is_permanent(&Error::Closed));
    }
}
