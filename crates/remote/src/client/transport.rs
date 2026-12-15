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
use super::error::{Error, Result};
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

    /// Runs `command` in a remote shell and collects stdout/stderr/status.
    ///
    /// The command is passed to the host's shell via SSH `exec` (this is
    /// the remote side's shell — the local side never spawns a process).
    /// Callers must quote interpolated values with
    /// [`shell_quote`](super::host::shell_quote).
    ///
    /// # Errors
    ///
    /// [`Error::Russh`] if the channel fails. A non-zero exit status is
    /// *not* an error; inspect [`CommandOutput::status`].
    pub async fn exec(&self, command: &str) -> Result<CommandOutput> {
        let mut channel = self.open_session().await?;
        channel
            .exec(false, command.as_bytes())
            .await
            .map_err(Error::Russh)?;
        let mut out = CommandOutput {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => out.stderr.extend_from_slice(&data),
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
        let out = self.exec(command).await?;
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
        let tmp_path = format!("{remote_path}.tmp");
        let parent = super::host::remote_parent_dir(remote_path);
        let write_cmd = format!(
            "mkdir -p {} && cat > {}",
            shell_quote(parent),
            shell_quote(&tmp_path)
        );
        let mut channel = self.open_session().await?;
        channel
            .exec(false, write_cmd.as_bytes())
            .await
            .map_err(Error::Russh)?;
        if !bytes.is_empty() {
            channel
                .data(Cursor::new(bytes))
                .await
                .map_err(Error::Russh)?;
        }
        channel.eof().await.map_err(Error::Russh)?;
        let mut status: Option<u32> = None;
        let mut stderr: Vec<u8> = Vec::new();
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::ExitStatus { exit_status } => {
                    status = Some(exit_status);
                    break;
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    stderr.extend_from_slice(&data);
                }
                ChannelMsg::Data { .. } => {}
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        let _ = channel.close().await;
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
        self.exec_checked(&install_cmd).await?;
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
/// attempt for a permanent failure (see above) — or [`Error::Timeout`]
/// if `max_attempts == 0`.
pub async fn connect_with_backoff(
    config: &ConnectionConfig,
    policy: &super::backoff::BackoffPolicy,
    max_attempts: u32,
) -> Result<SshConnection> {
    if max_attempts == 0 {
        return Err(Error::Timeout);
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
    use super::is_permanent;
    use crate::client::error::Error;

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
