//! Behaviour tests for the SSH client against an in-process russh server.
//!
//! The fake server implements just enough of a host to exercise the client
//! end-to-end: public-key auth (accept/reject), `uname -sm`, `$HOME`,
//! `kestrel-remote --version`, binary upload via `cat >`, and the framed
//! `--stdio` daemon protocol (Hello → Pong).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kestrel_remote_proto::{
    decode, encode, negotiate_capabilities, Capabilities, Request, Response, PROTOCOL_VERSION,
};
use russh::keys::PublicKey;
use russh::server::{self, Auth, ChannelOpenHandle, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};

use super::backoff::BackoffPolicy;
use super::bootstrap::{ensure_daemon, BootstrapConfig};
use super::config::{ConnectionConfig, Identity, IdentityKind};
use super::error::Error;
use super::host::{DaemonBinary, HostArch, HostOs};
use super::known_hosts::{
    fingerprint_of, AcceptNewHost, FixedHostKeyVerifier, HostKeyVerifier, KnownHostsVerifier,
    RejectUnknownHost,
};
use super::transport::{
    connect_with_backoff, ExecLimits, ExecStream, SshConnection, DEFAULT_MAX_EXEC_OUTPUT_BYTES,
};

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
    /// When true, `uname -sm` is accepted but never answered, like a
    /// wedged host that completes auth then stalls.
    hang_uname: bool,
    /// When true, public-key auth is never answered, like a host
    /// that completes the SSH handshake then stalls (sleeping Mac,
    /// wedged sshd). The client's connect timeout must cover auth.
    hang_auth: bool,
    /// When set, the `--stdio` channel immediately reports this
    /// (stderr, exit status) and closes, like a daemon that failed
    /// startup validation (e.g. a bad `--root`).
    daemon_startup_failure: Option<(String, u32)>,
    /// When true, a `hang-probe` exec is accepted but never
    /// answered, like a wedged remote shell.
    hang_exec: bool,
    /// Stdout sent (then close, status 0) for a `chatty-probe`
    /// exec: lets tests pin output caps far below/above it.
    chatty_stdout: Option<String>,
    /// Stderr sent on the upload (`cat >`) channel before its
    /// exit status; lets tests pin the upload stderr bound.
    upload_stderr: Option<String>,
    /// Exit status reported when the upload channel sees EOF.
    upload_exit_status: u32,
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
        hang_uname: false,
        hang_auth: false,
        daemon_startup_failure: None,
        hang_exec: false,
        chatty_stdout: None,
        upload_stderr: None,
        upload_exit_status: 0,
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
        let _ = session.data(channel, out.into_bytes());
    }
    let _ = session.exit_status_request(channel, status);
    let _ = session.eof(channel);
    let _ = session.close(channel);
}

impl server::Handler for FakeHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, russh::Error> {
        if self.state.hang_auth {
            // Never reply: the client must stop waiting via its
            // connect timeout (which covers auth since #403).
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if self.state.accept_auth {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<server::Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.state.commands.lock().unwrap().push(cmd.clone());
        let _ = session.channel_success(channel);
        if cmd.contains("uname -sm") && self.state.hang_uname {
            // Accept the channel, then stall forever: the client must
            // stop waiting via its bootstrap command timeout.
        } else if cmd.contains("uname -sm") {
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
            if let Some((stderr, status)) = &self.state.daemon_startup_failure {
                let _ = session.extended_data(channel, 1, stderr.clone().into_bytes());
                let _ = session.exit_status_request(channel, *status);
                let _ = session.eof(channel);
                let _ = session.close(channel);
            } else {
                self.modes.insert(channel, Mode::Daemon);
            }
        } else if cmd.contains("hang-probe") && self.state.hang_exec {
            // Accept the channel, then stall: the client's exec
            // deadline must turn this into DeadlineExceeded.
        } else if cmd.contains("chatty-probe") {
            reply_and_close(session, channel, self.state.chatty_stdout.clone(), 0);
        } else if cmd.contains("cat >") {
            if let Some(stderr) = &self.state.upload_stderr {
                let _ = session.extended_data(channel, 1, stderr.clone().into_bytes());
            }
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
                        Ok(Some((
                            Request::Hello {
                                id, capabilities, ..
                            },
                            used,
                        ))) => {
                            buf.drain(..used);
                            // Negotiate like the real daemon: intersect
                            // the client's set with everything we offer.
                            let pong = Response::Pong {
                                id,
                                protocol: self.state.protocol,
                                version: self.state.daemon_version.clone(),
                                capabilities: negotiate_capabilities(
                                    &capabilities,
                                    &Capabilities::all(),
                                ),
                            };
                            let _ = session.data(channel, encode(&pong));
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
            let _ = session.exit_status_request(channel, self.state.upload_exit_status);
            let _ = session.close(channel);
        }
        Ok(())
    }
}

/// Starts a fake server on an ephemeral port. Returns the address, the
/// shared state (for assertions), and the server host public key.
async fn start_fake_server(state: FakeState) -> (SocketAddr, Arc<FakeState>, PublicKey) {
    let host_identity = Identity::generate_ed25519().unwrap();
    let host_key = (*host_identity.private_key()).clone();
    let host_pub = host_identity.public_key();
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
        let running = srv.run_on_socket(config, &listener);
        let _ = running.await;
    });
    (addr, state, host_pub)
}

fn fixed_verifier(host_pub: &PublicKey) -> Arc<dyn HostKeyVerifier> {
    Arc::new(FixedHostKeyVerifier::new(fingerprint_of(host_pub)))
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

/// Throwaway RSA test key (generated for this suite only).
const RSA_TEST_KEY: &str = r#"
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABFwAAAAdzc2gtcn
NhAAAAAwEAAQAAAQEAt0dMl8g6+IXcNrftNZAI5U2ULdPg25+C2zTzqCr1wep2pIpF6ptN
0+HbYFdg5Lr7V6YUChzZKmyOGHZT9S2b/GRb60GvnIvMPKVrXH656qrUvAMrCEOb4w5Ayq
uvJmROFqeiP/l8SMK1/VCh0R+zmEjYlXufTbPLHAL0idc15Ujft5uid53s3Zoz1rzl69t+
UxWtxEqTCofwP31AuhoiPriN+icfuP1m4wkKg5T842eOrSM7xbhuVltP9ty7mgLLZA9Pg+
qlM6QSfFjxLTldEFbj/Dogx8BDee8rXiLIZ86NyqHU3EgOQt+Rma/LlP6rO+9Jmccdqf+B
jwrlW1+KlQAAA8hJatRQSWrUUAAAAAdzc2gtcnNhAAABAQC3R0yXyDr4hdw2t+01kAjlTZ
Qt0+Dbn4LbNPOoKvXB6nakikXqm03T4dtgV2DkuvtXphQKHNkqbI4YdlP1LZv8ZFvrQa+c
i8w8pWtcfrnqqtS8AysIQ5vjDkDKq68mZE4Wp6I/+XxIwrX9UKHRH7OYSNiVe59Ns8scAv
SJ1zXlSN+3m6J3nezdmjPWvOXr235TFa3ESpMKh/A/fUC6GiI+uI36Jx+4/WbjCQqDlPzj
Z46tIzvFuG5WW0/23LuaAstkD0+D6qUzpBJ8WPEtOV0QVuP8OiDHwEN57yteIshnzo3Kod
TcSA5C35GZr8uU/qs770mZxx2p/4GPCuVbX4qVAAAAAwEAAQAAAQANYdwemAzwQQvphegA
2XXA0nePmhEo0B6UpWrmHE7p/BXyITOGNBVMc4kaYX7ubJW2GmcLrvwPXDJK6HbsZ8pkNS
q+BIOPVWjSA80RSaKHFzalzMBrX85l15BVDBCjp77I6jAPZkbUJD14E9dg5uTs6WLBFW/2
EzrxHmkfGHLzvQ0GkHShyw0KI50lfdfhnfpI3xYfMUZZuUL2F+1YaDiz9zbFtj2rNaZmte
wTYRksmEHRJ1lgDWDBo/+nEdrYMeFyhLkO2Tvv/KQQjIF/4B1ykEUnSK0zgGJYlTc5tHCz
wZ/hODcpdBykBRdoQZxylcHA7WYTrT43TopYShprWgx5AAAAgQCr0T3Ij2qYSOAXeolWaw
t4EPTXmcWD2eKYH3wgUWZqADF7Nou653RkxBcJHgRPBdzIIO4/z1tgwkQjAW0MMf3TbJLx
XXLO5PZmHB+NwTG962kpAphoEjhNkk2cnyYZTX+Pv0CvVw+Z1ePjt2fv1QD10ypyymU0uB
nOALg1C5vl9gAAAIEA49RM6j8A6bpwdjhQAUY/HJSDXxFtqee0+14Rrqgp+vjDgeUtYg/f
Vj5+tOoQISMhS6ME5A27Rio21Fd0HPydsZrkJZ/iwdTpMHRm4Mm3WxAEJRXpSQJs1JUg9T
/+j7b8j2iU/ANJhHowE3iShdoc/6AbfWk6M/kjtlmqs3kCfm0AAACBAM3wyjjUammP3LqT
xDi77U1o9I5tIlkzUnVgYFNyTBwwcTPjYehGMktq3asjybUFkjF4ZSwOdFVWPrU1lvredn
5F+D46vCkDI0EWGvXfoTuzz1EiAGjp+wy6Kh4MSofiMdBv0hzmrNC92mpGxphcMWdqfokP
MNzEu42kR4IDSwPJAAAADXVidW50dUBjdXJzb3IBAgMEBQ==
-----END OPENSSH PRIVATE KEY-----
"#;

#[tokio::test]
async fn rsa_identity_authenticates() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let identity = Identity::from_openssh(RSA_TEST_KEY, None).unwrap();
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
            assert_eq!(fingerprint, fingerprint_of(&host_pub));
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
    let other = Identity::generate_ed25519().unwrap().public_key();
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", addr.port(), &other, &path)
        .unwrap();

    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(path)),
    );
    match SshConnection::connect(&config).await {
        Err(Error::HostKeyChanged { fingerprint, .. }) => {
            assert_eq!(fingerprint, fingerprint_of(&host_pub));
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
async fn connect_times_out_when_host_stalls_auth() {
    // Regression (#403): the connect timeout wrapped only the
    // TCP+handshake phase, so a host that completes the handshake
    // but never answers auth hung SshConnection::connect (and any
    // connect_with_backoff loop) forever. The whole setup now runs
    // under the one deadline the config documents.
    let mut state = test_state();
    state.hang_auth = true;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    )
    .with_timeout(Duration::from_millis(300));
    let started = Instant::now();
    match SshConnection::connect(&config).await {
        Err(Error::Timeout) => {}
        Err(e) => panic!("expected Timeout, got {e:?}"),
        Ok(_) => panic!("expected Timeout, connected"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "connect hung past its timeout during auth: {:?}",
        started.elapsed()
    );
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
async fn ensure_daemon_uploads_missing_binary_then_handshakes() {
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
    // Bootstrap must advertise every capability: the daemon enables
    // only the intersection, so an empty advertisement would leave
    // Fs/Search permanently Forbidden on the returned channel (#320).
    assert_eq!(daemon.capabilities, Capabilities::all());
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
    let (protocol, version, _caps) = daemon.channel.hello(42, Default::default()).await.unwrap();
    assert_eq!(protocol, PROTOCOL_VERSION);
    assert_eq!(version, "0.2.0");
    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn oversize_request_errors_and_channel_stays_usable() {
    // Regression (#321): DaemonChannel::send framed requests with the
    // panicking encode(), so a >16 MiB FsWrite killed the client
    // process (“protocol message exceeds MAX_FRAME…”, exit 101). The
    // send must fail with the typed Error::Encode(TooLarge) — the
    // daemon side already enforces the same bound via try_encode —
    // and the channel must stay usable for the next request. (The
    // framing half is unit-tested in channel.rs; this pins it at the
    // framed-channel level against the fake SSH server.)
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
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

    let big = Request::FsWrite {
        id: 90,
        path: "big.txt".to_string(),
        data: "x".repeat(17 << 20),
        atomic: false,
    };
    match daemon.channel.send(&big).await {
        Err(Error::Encode(kestrel_remote_proto::EncodeError::TooLarge(_))) => {}
        other => panic!("expected Encode(TooLarge) from send, got {other:?}"),
    }
    match daemon.channel.call(&big).await {
        Err(Error::Encode(kestrel_remote_proto::EncodeError::TooLarge(_))) => {}
        other => panic!("expected Encode(TooLarge) from call, got {other:?}"),
    }

    // The oversize failures never reached the wire, so the same
    // channel still completes a valid round-trip.
    let (protocol, version, _caps) = daemon.channel.hello(91, Default::default()).await.unwrap();
    assert_eq!(protocol, PROTOCOL_VERSION);
    assert_eq!(version, "0.2.0");

    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_passes_roots_to_daemon_start_command() {
    let (addr, state, host_pub) = start_fake_server(test_state()).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    let config = BootstrapConfig {
        roots: vec![
            "/home/testuser/work/advent-of-code".to_string(),
            "/home/testuser/my projects".to_string(),
        ],
        ..Default::default()
    };
    let mut daemon = ensure_daemon(&conn, &binaries, &config).await.unwrap();
    let commands = state.commands.lock().unwrap().clone();
    assert!(
        commands.iter().any(|c| c.contains(
            "--root '/home/testuser/work/advent-of-code' \
             --root '/home/testuser/my projects'"
        )),
        "expected --root flags in start command; commands: {commands:?}"
    );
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
async fn ensure_daemon_times_out_when_host_stalls() {
    // Host completes auth, accepts the uname channel, then never
    // answers. The connect timeout does not cover this step, so the
    // bootstrap command timeout must turn it into Error::Timeout.
    let mut state = test_state();
    state.hang_uname = true;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let binaries = [linux_binary()];
    let config = BootstrapConfig {
        command_timeout: Duration::from_millis(200),
        ..Default::default()
    };
    let started = Instant::now();
    match ensure_daemon(&conn, &binaries, &config).await {
        Err(Error::Timeout) => {}
        Err(e) => panic!("expected Timeout, got {e:?}"),
        Ok(_) => panic!("expected Timeout, bootstrapped"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "bootstrap hung past its command timeout: {:?}",
        started.elapsed()
    );
    conn.disconnect().await;
}

#[tokio::test]
async fn ensure_daemon_surfaces_daemon_startup_stderr() {
    // A daemon that exits at startup (here: a bad --root, exit 2)
    // must fail bootstrap with its own diagnostic, not a bare Closed.
    let mut state = test_state();
    state.installed_version = Some("0.2.0".to_string());
    state.daemon_startup_failure = Some((
        "kestrel-remote: --root /definitely/not/a/root: no such directory\n".to_string(),
        2,
    ));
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
        Err(Error::RemoteCommand { status, stderr, .. }) => {
            assert_eq!(status, Some(2));
            assert!(
                stderr.contains("no such directory"),
                "daemon stderr surfaced: {stderr:?}"
            );
        }
        Err(e) => panic!("expected RemoteCommand with daemon stderr, got {e:?}"),
        Ok(_) => panic!("expected startup failure, bootstrapped"),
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
async fn connect_with_backoff_fails_fast_on_auth_rejection() {
    // A rejected key is permanent: with a slow policy, retrying to
    // max_attempts would sleep 400ms + 800ms + 1600ms first. Fail-fast
    // returns AuthFailed well under the first backoff interval sum.
    let mut state = test_state();
    state.accept_auth = false;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    );
    let slow = BackoffPolicy {
        initial: Duration::from_millis(400),
        max: Duration::from_secs(30),
        multiplier: 2.0,
        jitter: 0.0,
    };
    let started = Instant::now();
    let result = connect_with_backoff(&config, &slow, 4).await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(Error::AuthFailed)),
        "expected AuthFailed, got {result:?}",
        result = result.map(|_| "connected")
    );
    assert!(
        elapsed < Duration::from_millis(400),
        "auth rejection was retried (elapsed {elapsed:?}); expected fail-fast"
    );
}

#[tokio::test]
async fn connect_with_backoff_fails_fast_on_changed_host_key() {
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
    let tmp = TempDir::new();
    let path = tmp.known_hosts();
    // Pre-seed known_hosts with a *different* key for this host:port.
    let other = Identity::generate_ed25519().unwrap().public_key();
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", addr.port(), &other, &path)
        .unwrap();
    let _ = host_pub;
    let config = config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        Arc::new(KnownHostsVerifier::strict(path)),
    );
    let slow = BackoffPolicy {
        initial: Duration::from_millis(400),
        max: Duration::from_secs(30),
        multiplier: 2.0,
        jitter: 0.0,
    };
    let started = Instant::now();
    let result = connect_with_backoff(&config, &slow, 4).await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(Error::HostKeyChanged { .. })),
        "expected HostKeyChanged, got {result:?}",
        result = result.map(|_| "connected")
    );
    assert!(
        elapsed < Duration::from_millis(400),
        "changed host key was retried (elapsed {elapsed:?}); expected fail-fast"
    );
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
    // Zero attempts is a caller bug, not a network timeout (#405):
    // the error must say so instead of reading as a connect timeout.
    match connect_with_backoff(&config, &tiny_policy(), 0).await {
        Err(Error::InvalidArgument(message)) => {
            assert!(message.contains("max_attempts"), "{message}");
        }
        Err(e) => panic!("expected InvalidArgument, got {e:?}"),
        Ok(_) => panic!("expected InvalidArgument, connected"),
    }
}

// ---------------------------------------------------------------------------
// Deadlines and bounded exec (issue #405)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn daemon_call_and_recv_timeouts_stall_then_channel_stays_usable() {
    // The fake daemon never answers non-Hello requests, so a
    // one-shot call stalls on the recv leg (half-open / wedged
    // daemon). The caller-chosen deadline must surface as
    // DeadlineExceeded naming that leg — not a hang until TCP
    // expiry — and must not poison the channel.
    let (addr, _state, host_pub) = start_fake_server(test_state()).await;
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

    let req = Request::FsStat {
        id: 77,
        path: "/home/testuser/x".to_string(),
    };
    let started = Instant::now();
    match daemon
        .channel
        .call_timeout(&req, Duration::from_millis(200))
        .await
    {
        Err(Error::DeadlineExceeded { operation, timeout }) => {
            assert_eq!(operation, "DaemonChannel::recv");
            assert_eq!(timeout, Duration::from_millis(200));
        }
        Err(e) => panic!("expected DeadlineExceeded, got {e:?}"),
        Ok(_) => panic!("expected DeadlineExceeded, got a response"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "call_timeout hung past its deadline: {:?}",
        started.elapsed()
    );

    // A bare recv under a deadline behaves the same way.
    match daemon
        .channel
        .recv_timeout(Duration::from_millis(150))
        .await
    {
        Err(Error::DeadlineExceeded { operation, .. }) => {
            assert_eq!(operation, "DaemonChannel::recv");
        }
        other => panic!("expected DeadlineExceeded from recv_timeout, got {other:?}"),
    }

    // The timed-out calls consumed nothing (the daemon sent no
    // frame), so the same channel still completes a round-trip,
    // this time under an explicit hello deadline.
    let (protocol, version, _caps) = daemon
        .channel
        .hello_timeout(78, Default::default(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(protocol, PROTOCOL_VERSION);
    assert_eq!(version, "0.2.0");

    daemon.channel.close().await;
    conn.disconnect().await;
}

#[tokio::test]
async fn exec_caps_output_per_stream_and_by_default() {
    // A chatty command must fail with OutputTooLarge instead of
    // buffering unbounded output on the iPad (#405).
    let mut state = test_state();
    state.chatty_stdout = Some("x".repeat(DEFAULT_MAX_EXEC_OUTPUT_BYTES + 4096));
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let tight = ExecLimits {
        max_stdout_bytes: 1024,
        max_stderr_bytes: 1024,
        timeout: Duration::from_secs(10),
    };
    match conn.exec_with_limits("chatty-probe", tight).await {
        Err(Error::OutputTooLarge {
            command,
            stream,
            limit,
        }) => {
            assert_eq!(command, "chatty-probe");
            assert_eq!(stream, "stdout");
            assert_eq!(limit, 1024);
        }
        Err(e) => panic!("expected OutputTooLarge, got {e:?}"),
        Ok(_) => panic!("expected OutputTooLarge, got output"),
    }

    // The plain exec() entry point carries the documented default cap.
    match conn.exec("chatty-probe").await {
        Err(Error::OutputTooLarge { limit, .. }) => {
            assert_eq!(limit, DEFAULT_MAX_EXEC_OUTPUT_BYTES);
        }
        Err(e) => panic!("expected OutputTooLarge at default cap, got {e:?}"),
        Ok(_) => panic!("expected OutputTooLarge at default cap, got output"),
    }
    conn.disconnect().await;
}

#[tokio::test]
async fn exec_with_limits_times_out_when_host_stalls() {
    let mut state = test_state();
    state.hang_exec = true;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let limits = ExecLimits::default().with_timeout(Duration::from_millis(200));
    let started = Instant::now();
    match conn.exec_with_limits("hang-probe", limits).await {
        Err(Error::DeadlineExceeded { operation, timeout }) => {
            assert_eq!(operation, "SshConnection::exec");
            assert_eq!(timeout, Duration::from_millis(200));
        }
        Err(e) => panic!("expected DeadlineExceeded, got {e:?}"),
        Ok(_) => panic!("expected DeadlineExceeded, got output"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "exec hung past its deadline: {:?}",
        started.elapsed()
    );
    conn.disconnect().await;
}

#[tokio::test]
async fn exec_streaming_delivers_chunks_without_buffering() {
    let mut state = test_state();
    state.chatty_stdout = Some("y".repeat(128 * 1024));
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    let limits = ExecLimits {
        max_stdout_bytes: 0,
        max_stderr_bytes: 0,
        timeout: Duration::from_secs(10),
    };
    let mut seen_stdout = 0usize;
    let mut chunks = 0usize;
    let out = conn
        .exec_streaming("chatty-probe", limits, |stream, data| {
            assert_eq!(stream, ExecStream::Stdout);
            seen_stdout += data.len();
            chunks += 1;
        })
        .await
        .unwrap();
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.is_empty(), "streamed output must not buffer");
    assert!(out.stderr.is_empty());
    assert_eq!(seen_stdout, 128 * 1024);
    assert!(chunks >= 1);
    conn.disconnect().await;
}

#[tokio::test]
async fn upload_bounds_stderr_tail_on_failure() {
    // A remote `cat >` that floods stderr and fails must surface
    // only a bounded tail, not everything it sent (#405 audit).
    let mut state = test_state();
    state.upload_stderr = Some("e".repeat(200 * 1024));
    state.upload_exit_status = 3;
    let (addr, _state, host_pub) = start_fake_server(state).await;
    let conn = SshConnection::connect(&config_for(
        addr,
        Identity::generate_ed25519().unwrap(),
        fixed_verifier(&host_pub),
    ))
    .await
    .unwrap();

    match conn
        .upload("/home/testuser/.kestrel/bin/kestrel-remote", b"BIN")
        .await
    {
        Err(Error::RemoteCommand { status, stderr, .. }) => {
            assert_eq!(status, Some(3));
            assert!(
                stderr.len() <= 64 * 1024,
                "upload stderr retained unbounded: {} bytes",
                stderr.len()
            );
            assert!(!stderr.is_empty());
        }
        Err(e) => panic!("expected RemoteCommand, got {e:?}"),
        Ok(()) => panic!("expected RemoteCommand, upload succeeded"),
    }
    conn.disconnect().await;
}
