//! SSH client transport for talking to `kestrel-remote` on a Mac/Linux host.
//!
//! This is the client half of the remote architecture in ARCHITECTURE.md:
//! russh-based SSH (pure Rust — no `ssh` subprocess, so it works on iOS),
//! public-key authentication (Ed25519 / RSA / ECDSA), `known_hosts`
//! verification with a first-use callback, host detection, daemon-binary
//! bootstrap, reconnect with backoff, and the framed [`DaemonChannel`]
//! that every other remote feature (exec, LSP, PTY, search) multiplexes
//! over.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use kestrel_remote::client::{
//!     ConnectionConfig, DaemonBinary, Identity, KnownHostsVerifier,
//!     AcceptNewHost, ensure_daemon, BootstrapConfig, HostArch, HostOs,
//! };
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let identity = Identity::from_file(
//!     std::path::Path::new("/path/to/id_ed25519"), None)?;
//! let verifier = Arc::new(KnownHostsVerifier::with_callback(
//!     KnownHostsVerifier::default_path()?,
//!     Arc::new(AcceptNewHost),
//! ));
//! let config = ConnectionConfig::new("builder.local", "will", identity, verifier);
//! let conn = kestrel_remote::client::SshConnection::connect(&config).await?;
//! let binaries = [DaemonBinary {
//!     os: HostOs::Macos,
//!     arch: HostArch::Aarch64,
//!     version: "0.1.0",
//!     // In the app: include_bytes!("kestrel-remote-aarch64-apple-darwin").
//!     bytes: b"<daemon binary bytes>",
//! }];
//! let mut daemon = ensure_daemon(&conn, &binaries, &BootstrapConfig::default()).await?;
//! let (protocol, version, _caps) = daemon
//!     .channel
//!     .hello(1, kestrel_remote_proto::Capabilities::all())
//!     .await?;
//! conn.disconnect().await;
//! # Ok(()) }
//! ```

mod backoff;
mod bootstrap;
mod channel;
mod config;
mod error;
mod host;
mod known_hosts;
mod transport;

pub use backoff::{Backoff, BackoffPolicy};
pub use bootstrap::{
    daemon_path, daemon_start_command, detect_host, ensure_daemon, BootstrapConfig,
    BootstrappedDaemon, DEFAULT_BOOTSTRAP_COMMAND_TIMEOUT,
};
pub use channel::{CommandOutput, DaemonChannel, FrameStream, DEFAULT_DAEMON_CLOSE_TIMEOUT};
pub use config::{ConnectionConfig, Identity, IdentityKind, DEFAULT_CONNECT_TIMEOUT, DEFAULT_PORT};
pub use error::{Error, Result};
pub use host::{
    needs_upgrade, parse_daemon_version, remote_parent_dir, select_daemon_binary, shell_quote,
    DaemonBinary, HostArch, HostInfo, HostOs,
};
pub use known_hosts::{
    AcceptNewHost, FixedHostKeyVerifier, FnHostKeyCallback, HostKeyCallback, HostKeyVerifier,
    KnownHostsVerifier, RejectUnknownHost,
};
pub use transport::{
    connect_with_backoff, ClientHandler, ExecLimits, ExecStream, SshConnection,
    DEFAULT_MAX_EXEC_OUTPUT_BYTES,
};

#[cfg(test)]
mod tests;
