//! Behaviour tests for the SSH client against an in-process russh server.
//!
//! The fake server implements just enough of a host to exercise the client
//! end-to-end: public-key auth (accept/reject), `uname -sm`, `$HOME`,
//! `kestrel-remote --version`, binary upload via `cat >`, and the framed
//! `--stdio` daemon protocol (Ping → Pong).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kestrel_remote_proto::{decode, encode, Request, Response, PROTOCOL_VERSION};
use russh::keys::key::{KeyPair, PublicKey, SignatureHash};
use russh::server::{self, Auth, Server as _, Session};
use russh::{Channel, ChannelId, CryptoVec};

use super::backoff::BackoffPolicy;
use super::bootstrap::{ensure_daemon, BootstrapConfig};
use super::config::{ConnectionConfig, Identity, IdentityKind};
use super::error::Error;
use super::host::{DaemonBinary, HostArch, HostOs};
use super::known_hosts::{
    AcceptNewHost, FixedHostKeyVerifier, HostKeyVerifier, KnownHostsVerifier, RejectUnknownHost,
};
use super::transport::{connect_with_backoff, SshConnection};

// ---------------------------------------------------------------------------
// Fake SSH server
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FakeState {
    accept_auth: bool,
    uname: String,
    home: String,
    installed_version: Option<String>,
    protocol: u32,
    daemon_version: String,
    uploaded: Arc<Mutex<Vec<u8>>>,
    commands: Arc<Mutex<Vec<String>>>,
}

fn test_state() -> FakeState {
    FakeState {
        accept_auth: true,
        uname: "Linux x86_64\n".to_string(),
        home: "/home/testuser".to_string(),
        installed_version: None,
        protocol: PROTOCOL_VERSION,
        daemon_version: "0.2.0".to_string(),
        uploaded: Arc::new(Mutex::new(Vec::new())),
        commands: Arc::new(Mutex::new(Vec::new())),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Upload,
    Daemon,
}

struct FakeHandler {
    state: Arc<FakeState>,
    modes: HashMap<ChannelId, Mode>,
    daemon_bufs: HashMap<ChannelId, Vec<u8>>,
}

struct FakeServer {
    state: Arc<FakeState>,
}

impl server::Server for FakeServer {
    type Handler = FakeHandler;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> FakeHandler {
        FakeHandler {
            state: Arc::clone(&self.state),
            modes: HashMap::new(),
            daemon_bufs: HashMap::new(),
        }
    }
}

fn reply_and_close(session: &mut Session, channel: ChannelId, stdout: Option<String>, status: u32) {
    if let Some(out) = stdout {
        session.data(channel, CryptoVec::from(out));
    }
    session.exit_status_request(channel, status);
    session.eof(channel);
    session.close(channel);
}

#[async_trait]
impl server::Handler for FakeHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: &PublicKey,
    ) -> Result<Auth, russh::Error> {
        if self.state.accept_auth {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<server::Msg>,
        _session: &mut Session,
    ) -> Result<bool, russh::Error> {
        Ok(true)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.state.commands.lock().unwrap().push(cmd.clone());
        session.channel_success(channel);
        if cmd.contains("uname -sm") {
            reply_and_close(session, channel, Some(self.state.uname.clone()), 0);
        } else if cmd.contains("printf %s") {
            reply_and_close(session, channel, Some(self.state.home.clone()), 0);
        } else if cmd.contains("--version") {
            match &self.state.installed_version {
                Some(v) => {
                    reply_and_close(session, channel, Some(format!("kestrel-remote {v}\n")), 0)
                }
                None => reply_and_close(session, channel, None, 127),
            }
        } else if cmd.contains("--stdio") {
            self.modes.insert(channel, Mode::Daemon);
        } else if cmd.contains("cat >") {
            self.modes.insert(channel, Mode::Upload);
        } else {
            reply_and_close(session, channel, None, 0);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        match self.modes.get(&channel) {
            Some(Mode::Upload) => {
                self.state.uploaded.lock().unwrap().extend_from_slice(data);
            }
            Some(Mode::Daemon) => {
                let buf = self.daemon_bufs.entry(channel).or_default();
                buf.extend_from_slice(data);
                loop {
                    match decode::<Request>(buf) {
                        Ok(Some((Request::Ping { id }, used))) => {
                            buf.drain(..used);
                            let pong = Response::Pong {
                                id,
                                protocol: self.state.protocol,
                                version: self.state.daemon_version.clone(),
                            };
                            session.data(channel, CryptoVec::from(encode(&pong)));
                        }
                        Ok(Some((_, used))) => {
                            buf.drain(..used);
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        if self.modes.get(&channel) == Some(&Mode::Upload) {
            session.exit_status_request(channel, 0);
            session.close(channel);
        }
        Ok(())
    }
}

/// Starts a fake server on an ephemeral port. Returns the address, the
/// shared state (for assertions), and the server host public key.
async fn start_fake_server(state: FakeState) -> (SocketAddr, Arc<FakeState>, PublicKey) {
    let host_key = KeyPair::generate_ed25519().unwrap();
    let host_pub = host_key.clone_public_key().unwrap();
    let state = Arc::new(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let config = Arc::new(server::Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::from_millis(5),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    let state2 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut srv = FakeServer { state: state2 };
        let _ = srv.run_on_socket(config, &listener).await;
    });
    (addr, state, host_pub)
}

fn fixed_verifier(host_pub: &PublicKey) -> Arc<dyn HostKeyVerifier> {
    Arc::new(FixedHostKeyVerifier::new(host_pub.fingerprint()))
}

fn config_for(
    addr: SocketAddr,
    identity: Identity,
    verifier: Arc<dyn HostKeyVerifier>,
) -> ConnectionConfig {
    ConnectionConfig::new("127.0.0.1", "testuser", identity, verifier)
        .with_port(addr.port())
        .with_timeout(Duration::from_secs(10))
}

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("kestrel-client-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    fn known_hosts(&self) -> std::path::PathBuf {
        self.path.join("known_hosts")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn linux_binary() -> DaemonBinary<'static> {
    DaemonBinary {
        os: HostOs::Linux,
        arch: HostArch::X86_64,
        version: "0.2.0",
        bytes: b"REPLACEMENT-BINARY",
    }
}

// ---------------------------------------------------------------------------
// Connection-level behaviour
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ed25519_connects_and_detects_host() {
    let (addr, state, host_pub) = start_fake_server(test_state()).await;
    let identity = Identity::generate_ed25519().unwrap();
    assert_eq!(identity.kind(), IdentityKind::Ed25519);
    let conn = SshConnection::connect(&config_for(addr, identity, fixed_verifier(&host_pub)))
        .await
        .unwrap();

    let host = super::detect_host(&conn).await.unwrap();
    assert_eq!(host.os, HostOs::Linux);
    assert_eq!(host.arch, HostArch::X86_64);
    assert!(state
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains("uname -sm")));
    conn.disconnect().await;
}

#[tokio::test]
async fn rsa_identity_authenticates() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let pair = KeyPair::generate_rsa(2048, SignatureHash::SHA2_256).unwrap();
    let identity = Identity::from_key_pair(pair);
    assert_eq!(identity.kind(), IdentityKind::Rsa);
    let conn = SshConnection::connect(&config_for(addr, identity, fixed_verifier(&host_pub)))
        .await
        .unwrap();
    let host = super::detect_host(&conn).await.unwrap();
    assert_eq!(host.os, HostOs::Linux);
    conn.disconnect().await;
}

#[tokio::test]
async fn unknown_host_key_rejected_with_strict_verifier() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let tmp = TempDir::new();
    let identity = Identity::generate_ed25519().unwrap();
    let config = config_for(
        addr,
        identity,
        Arc::new(KnownHostsVerifier::strict(tmp.known_hosts())),
    );
    match SshConnection::connect(&config).await {
        Err(Error::HostKeyRejected { fingerprint }) => {
            assert_eq!(fingerprint, host_pub.fingerprint());
        }
        Err(e) => panic!("expected HostKeyRejected, got {e:?}"),
        Ok(_) => panic!("expected HostKeyRejected, connected"),
    }
}

#[tokio::test]
async fn accept_new_host_learns_key_then_strict_connects() {
    let (addr, _state, _host_pub) = start_fake_server(test_state()).await;
    let tmp = TempDir::new();
    let path = tmp.known_hosts();

    let first = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::with_callback(
            path.clone(),
            Arc::new(AcceptNewHost),
        )),
    );
    SshConnection::connect(&first)
        .await
        .unwrap()
        .disconnect()
        .await;
    assert!(path.exists());

    // A caller-supplied prompt that rejects must not learn anything new.
    let rejecting = TempDir::new();
    let rejected = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::with_callback(
            rejecting.known_hosts(),
            Arc::new(RejectUnknownHost),
        )),
    );
    assert!(matches!(
        SshConnection::connect(&rejected).await,
        Err(Error::HostKeyRejected { .. })
    ));

    let second = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(path)),
    );
    SshConnection::connect(&second)
        .await
        .unwrap()
        .disconnect()
        .await;
}

#[tokio::test]
async fn changed_host_key_fails_over_the_wire() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let tmp = TempDir::new();
    let path = tmp.known_hosts();
    // Pre-seed known_hosts with a *different* key for this host:port.
    let other = KeyPair::generate_ed25519()
        .unwrap()
        .clone_public_key()
        .unwrap();
    russh::keys::learn_known_hosts_path("127.0.0.1", addr.port(), &other, &path).unwrap();

    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(path)),
    );
    match SshConnection::connect(&config).await {
        Err(Error::HostKeyChanged { fingerprint, .. }) => {
            assert_eq!(fingerprint, host_pub.fingerprint());
        }
        Err(e) => panic!("expected HostKeyChanged, got {e:?}"),
        Ok(_) => panic!("expected HostKeyChanged, connected"),
    }
}

#[tokio::test]
async fn server_rejecting_auth_yields_auth_failed() {
    let mut state = test_state();
    state.accept_auth = false;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    );
    match SshConnection::connect(&config).await {
        Err(Error::AuthFailed) => {}
        Err(e) => panic!("expected AuthFailed, got {e:?}"),
        Ok(_) => panic!("expected AuthFailed, connected"),
    }
}

#[tokio::test]
async fn detect_host_propagates_unsupported_platform() {
    let mut state = test_state();
    state.uname = "Plan9 riscv64\n".to_string();
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();
    assert!(matches!(
        super::detect_host(&conn).await,
        Err(Error::UnsupportedHost(_))
    ));
    conn.disconnect().await;
}

// ---------------------------------------------------------------------------
// Bootstrap behaviour
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ensure_daemon_uploads_missing_binary_then_pings() {
    let (addr, state, host_pub) = start_fake_server(test_state()).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    let mut daemon = ensure_daemon(&conn, &binaries, &BootstrapConfig::default())
        .await
        .unwrap();
    assert_eq!(daemon.host_info.os, HostOs::Linux);
    assert_eq!(daemon.host_info.arch, HostArch::X86_64);
    assert_eq!(daemon.daemon_version, "0.2.0");
    assert_eq!(
        state.uploaded.lock().unwrap().as_slice(),
        b"REPLACEMENT-BINARY"
    );
    let commands = state.commands.lock().unwrap().clone();
    assert!(commands.iter().any(|c| c.contains("cat >")), "{commands:?}");
    assert!(
        commands.iter().any(|c| c.contains("--stdio")),
        "{commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| c.contains("/home/testuser/.kestrel/bin/kestrel-remote")),
        "{commands:?}"
    );

    // The returned channel speaks the framed protocol.
    let (protocol, version) = daemon.channel.ping(42).await.unwrap();
    assert_eq!(protocol, PROTOCOL_VERSION);
    assert_eq!(version, "0.2.0");
    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_skips_upload_when_version_current() {
    let mut state = test_state();
    state.installed_version = Some("0.2.0".to_string());
    let (addr, state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    let mut daemon = ensure_daemon(&conn, &binaries, &BootstrapConfig::default())
        .await
        .unwrap();
    assert!(state.uploaded.lock().unwrap().is_empty());
    assert!(!state
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains("cat >")));
    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_upgrades_outdated_binary() {
    let mut state = test_state();
    state.installed_version = Some("0.1.0".to_string());
    let (addr, state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    let mut daemon = ensure_daemon(&conn, &binaries, &BootstrapConfig::default())
        .await
        .unwrap();
    assert_eq!(
        state.uploaded.lock().unwrap().as_slice(),
        b"REPLACEMENT-BINARY"
    );
    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_rejects_protocol_mismatch() {
    let mut state = test_state();
    state.installed_version = Some("0.2.0".to_string());
    state.protocol = 99;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    match ensure_daemon(&conn, &binaries, &BootstrapConfig::default()).await {
        Err(Error::ProtocolMismatch { expected, got }) => {
            assert_eq!(expected, PROTOCOL_VERSION);
            assert_eq!(got, 99);
        }
        Err(e) => panic!("expected ProtocolMismatch, got {e:?}"),
        Ok(_) => panic!("expected ProtocolMismatch, bootstrapped"),
    }
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_reports_no_matching_binary() {
    let mut state = test_state();
    state.uname = "Darwin arm64\n".to_string();
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    // Only a Linux binary is available for a macOS host.
    let binaries = [linux_binary()];
    match ensure_daemon(&conn, &binaries, &BootstrapConfig::default()).await {
        Err(Error::NoMatchingDaemon { os, arch }) => {
            assert_eq!(os, "macos");
            assert_eq!(arch, "aarch64");
        }
        Err(e) => panic!("expected NoMatchingDaemon, got {e:?}"),
        Ok(_) => panic!("expected NoMatchingDaemon, bootstrapped"),
    }
    conn.disconnect().await;
}

// ---------------------------------------------------------------------------
// Backoff behaviour
// ---------------------------------------------------------------------------

fn tiny_policy() -> BackoffPolicy {
    BackoffPolicy {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(20),
        multiplier: 2.0,
        jitter: 0.0,
    }
}

#[tokio::test]
async fn connect_with_backoff_retries_until_attempts_exhausted() {
    // Reserve then release a port so connects are refused fast.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let tmp = TempDir::new();
    let config = ConnectionConfig::new(
        "127.0.0.1",
        "testuser",
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(tmp.known_hosts())),
    )
    .with_port(port)
    .with_timeout(Duration::from_secs(2));

    let started = Instant::now();
    let result = connect_with_backoff(&config, &tiny_policy(), 3).await;
    let elapsed = started.elapsed();
    assert!(result.is_err());
    // Two sleeps happened: 5ms + 10ms (jitter-free policy).
    assert!(elapsed >= Duration::from_millis(14), "elapsed {elapsed:?}");
    assert!(elapsed < Duration::from_secs(10), "elapsed {elapsed:?}");
}

#[tokio::test]
async fn connect_with_backoff_succeeds_on_first_attempt() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    );
    let conn = connect_with_backoff(&config, &tiny_policy(), 3)
        .await
        .unwrap();
    conn.disconnect().await;
}

#[tokio::test]
async fn connect_with_backoff_zero_attempts_is_error() {
    let tmp = TempDir::new();
    let config = ConnectionConfig::new(
        "127.0.0.1",
        "testuser",
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(tmp.known_hosts())),
    );
    assert!(connect_with_backoff(&config, &tiny_policy(), 0)
        .await
        .is_err());
}
