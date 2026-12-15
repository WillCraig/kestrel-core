//! Daemon bootstrap: detect the host, install the matching
//! `kestrel-remote` binary if needed, start it with `--stdio`, and verify
//! the protocol handshake.
//!
//! ```text
//! connect (SSH + key auth)
//!   └─ ensure_daemon
//!        ├─ uname -sm                     → HostInfo
//!        ├─ $HOME --version check         → needs_upgrade?
//!        ├─ upload matching binary        (only if missing/outdated)
//!        └─ exec "<bin> --stdio" + Hello  → DaemonChannel + Pong check
//! ```

use std::future::Future;
use std::time::Duration;

use kestrel_remote_proto::{Capabilities, PROTOCOL_VERSION};

use super::channel::DaemonChannel;
use super::error::{Error, Result};
use super::host::{
    needs_upgrade, parse_daemon_version, select_daemon_binary, shell_quote, DaemonBinary, HostInfo,
};
use super::transport::SshConnection;

/// Default per-step deadline for [`ensure_daemon`] (see
/// [`BootstrapConfig::command_timeout`]).
pub const DEFAULT_BOOTSTRAP_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs one bootstrap step under its deadline: `Error::Timeout` when
/// the host accepts the connection but stalls (sleeping Mac, wedged
/// sshd), instead of hanging the connect forever. A zero timeout
/// disables the deadline, matching the connect-timeout convention.
async fn step<T>(timeout: Duration, fut: impl Future<Output = T>) -> Result<T> {
    if timeout.is_zero() {
        return Ok(fut.await);
    }
    match tokio::time::timeout(timeout, fut).await {
        Ok(value) => Ok(value),
        Err(_) => Err(Error::Timeout),
    }
}

/// Where the daemon binary lives on the host.
#[derive(Debug, Clone)]
pub struct BootstrapConfig {
    /// Absolute remote directory holding `bin/kestrel-remote`.
    /// `None` resolves `$HOME/.kestrel` over SSH.
    pub remote_dir: Option<String>,
    /// Project roots passed to the daemon as `--root <dir>` flags
    /// (issue #102): client `Exec`/`PtyOpen` cwds and `Fs`/`Search`
    /// paths must resolve inside one of them or the daemon refuses
    /// with `forbidden`. Paths are interpreted by the host daemon
    /// (a leading `~/` expands there). Empty — the default — starts
    /// the daemon unrestricted, exactly as before.
    pub roots: Vec<String>,
    /// Deadline applied to each bootstrap step in [`ensure_daemon`]
    /// (host detection, `$HOME`/version probes, the binary upload,
    /// session start and the `Hello` exchange). The connect timeout
    /// covers only TCP + handshake + auth, so without this a host
    /// that accepts the connection but stalls hangs bootstrap
    /// forever. Expiry fails with [`Error::Timeout`].
    /// `Duration::ZERO` disables the deadline. Defaults to
    /// [`DEFAULT_BOOTSTRAP_COMMAND_TIMEOUT`].
    pub command_timeout: Duration,
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        BootstrapConfig {
            remote_dir: None,
            roots: Vec::new(),
            command_timeout: DEFAULT_BOOTSTRAP_COMMAND_TIMEOUT,
        }
    }
}

/// Result of a successful [`ensure_daemon`]: the framed daemon channel plus
/// what we learned about the host during bootstrap.
pub struct BootstrappedDaemon {
    /// Detected host OS/architecture.
    pub host_info: HostInfo,
    /// Version string reported by the daemon in its `Pong`.
    pub daemon_version: String,
    /// Capabilities negotiated with the daemon for this session (the
    /// intersection echoed in its `Pong`). Only these features may be
    /// used on `channel`; the daemon refuses the rest with `Forbidden`.
    pub capabilities: Capabilities,
    /// Framed duplex channel to the running daemon.
    pub channel: DaemonChannel,
}

/// Detects the host OS/architecture via `uname -sm`.
///
/// # Errors
///
/// [`Error::RemoteCommand`] if the command fails,
/// [`Error::UnsupportedHost`] if the output is not a supported platform.
pub async fn detect_host(conn: &SshConnection) -> Result<HostInfo> {
    let out = conn.exec_checked("uname -sm").await?;
    HostInfo::parse_uname_sm(&out.stdout_str())
}

/// Resolves `$HOME` on the host and validates it looks like an absolute
/// path (it is interpolated into later remote paths).
async fn remote_home(conn: &SshConnection) -> Result<String> {
    let out = conn.exec_checked("printf %s \"$HOME\"").await?;
    let home = out.stdout_str();
    let home = home.trim_end_matches('\n');
    if home.starts_with('/')
        && !home.is_empty()
        && !home.contains(char::is_whitespace)
        && !home.contains('\'')
        && !home.contains('"')
    {
        Ok(home.to_string())
    } else {
        Err(Error::InvalidRemoteHome(home.to_string()))
    }
}

/// Full remote path of the daemon binary for `config`
/// (`<remote_dir>/bin/kestrel-remote`).
///
/// # Errors
///
/// [`Error::InvalidRemoteHome`] if `$HOME` cannot be resolved (only when
/// `remote_dir` is not set explicitly).
pub async fn daemon_path(conn: &SshConnection, config: &BootstrapConfig) -> Result<String> {
    let dir = match &config.remote_dir {
        Some(dir) => dir.clone(),
        None => format!("{}/.kestrel", remote_home(conn).await?),
    };
    let dir = dir.trim_end_matches('/');
    Ok(format!("{dir}/bin/kestrel-remote"))
}

/// The remote command line that starts the daemon:
/// `<bin> --stdio [--root <dir>]...`, every word shell-quoted.
#[must_use]
pub fn daemon_start_command(path: &str, roots: &[String]) -> String {
    let mut cmd = format!("{} --stdio", shell_quote(path));
    for root in roots {
        cmd.push_str(" --root ");
        cmd.push_str(&shell_quote(root));
    }
    cmd
}

/// Returns the installed daemon version at `path`, or `None` if the binary
/// is missing/unreadable (any non-zero exit).
async fn installed_version(conn: &SshConnection, path: &str) -> Option<String> {
    let cmd = format!("{} --version", shell_quote(path));
    let out = conn.exec(&cmd).await.ok()?;
    if out.status != Some(0) {
        return None;
    }
    parse_daemon_version(&out.stdout_str())
}

/// Ensures the right `kestrel-remote` is installed on the host and starts
/// it, returning the framed channel after a successful `Hello`/`Pong`
/// protocol handshake.
///
/// `binaries` are the candidate daemon builds shipped with the app; the
/// one matching the detected host is uploaded when the installed version
/// differs from its `version`.
///
/// # Errors
///
/// [`Error::UnsupportedHost`], [`Error::NoMatchingDaemon`],
/// [`Error::RemoteCommand`] (upload/version steps),
/// [`Error::ProtocolMismatch`] if the daemon speaks another protocol,
/// [`Error::Closed`] if the daemon exits immediately,
/// [`Error::Timeout`] if any step exceeds
/// [`BootstrapConfig::command_timeout`].
pub async fn ensure_daemon(
    conn: &SshConnection,
    binaries: &[DaemonBinary<'_>],
    config: &BootstrapConfig,
) -> Result<BootstrappedDaemon> {
    let timeout = config.command_timeout;
    let host_info = step(timeout, detect_host(conn)).await??;
    let binary = select_daemon_binary(&host_info, binaries)?;
    let path = step(timeout, daemon_path(conn, config)).await??;

    let installed = step(timeout, installed_version(conn, &path)).await?;
    if needs_upgrade(installed.as_deref(), binary.version) {
        step(timeout, conn.upload(&path, binary.bytes)).await??;
    }

    let session = step(timeout, conn.open_session()).await??;
    let start_cmd = daemon_start_command(&path, &config.roots);
    step(timeout, session.exec(false, start_cmd.as_bytes()))
        .await?
        .map_err(Error::Russh)?;
    let mut channel = DaemonChannel::new(session);
    // Advertise every capability: the daemon enables only what the
    // client asks for (the Pong carries the intersection), so an empty
    // set would leave Fs/Search permanently Forbidden on this channel.
    let (protocol, daemon_version, capabilities) = channel
        .hello_timeout(1, Capabilities::all(), timeout)
        .await?;
    if protocol != PROTOCOL_VERSION {
        return Err(Error::ProtocolMismatch {
            expected: PROTOCOL_VERSION,
            got: protocol,
        });
    }
    Ok(BootstrappedDaemon {
        host_info,
        daemon_version,
        capabilities,
        channel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_command_without_roots_is_unchanged() {
        assert_eq!(
            daemon_start_command("/home/u/.kestrel/bin/kestrel-remote", &[]),
            "'/home/u/.kestrel/bin/kestrel-remote' --stdio"
        );
    }

    #[test]
    fn start_command_appends_shell_quoted_roots() {
        let roots = vec![
            "/home/u/work/advent-of-code".to_string(),
            "/home/u/my projects".to_string(),
            "/home/u/a;b".to_string(),
        ];
        assert_eq!(
            daemon_start_command("/home/u/.kestrel/bin/kestrel-remote", &roots),
            "'/home/u/.kestrel/bin/kestrel-remote' --stdio \
             --root '/home/u/work/advent-of-code' \
             --root '/home/u/my projects' \
             --root '/home/u/a;b'"
        );
    }
}
