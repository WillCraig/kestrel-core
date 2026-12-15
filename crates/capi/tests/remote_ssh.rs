//! Integration tests for the SSH carrier C ABI (`remote_ssh`) against
//! an in-process russh fake server (wave 2B, design §6 C4a/C4b).
//!
//! The fake implements just enough of a host: public-key auth
//! (accept/reject), the `$HOME` probe, and the framed `--stdio` daemon
//! channel (Hello → Pong, other frames echoed verbatim). It mirrors
//! the fixture in `kestrel-remote`'s client tests, trimmed to what a
//! raw byte carrier needs.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use kestrel_capi::remote_ssh::{
    kestrel_remote_ssh_close, kestrel_remote_ssh_failure_kind, kestrel_remote_ssh_host_key_decide,
    kestrel_remote_ssh_last_error, kestrel_remote_ssh_open, kestrel_remote_ssh_send,
    KestrelRemoteSsh, KestrelRemoteSshFailureKind,
};
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_remote_proto::{
    decode, encode, negotiate_capabilities, Capabilities, Request, Response,
};
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};

/// Throwaway Ed25519 key (same fixture as the remote client tests;
/// generated for tests only, never reuse).
const CLIENT_KEY_PEM: &str = "\
        -----BEGIN OPENSSH PRIVATE KEY-----\n\
        b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
        QyNTUxOQAAACA+E5TV02Nj5ZT12XZSA1itu63mCTcNAV2M+bqvnyYUVAAAAJCjM3V1ozN1\n\
        dQAAAAtzc2gtZWQyNTUxOQAAACA+E5TV02Nj5ZT12XZSA1itu63mCTcNAV2M+bqvnyYUVA\n\
        AAAEAutwvu/3+aJhhnEIbu9wMwTDF+V3m8hdgqzdyUen76zD4TlNXTY2PllPXZdlIDWK27\n\
        reYJNw0BXYz5uq+fJhRUAAAADXVidW50dUBjdXJzb3I=\n\
        -----END OPENSSH PRIVATE KEY-----\n\
        ";

const RECV_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Fake SSH server
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FakeState {
    accept_auth: bool,
    home: String,
    /// `--stdio` immediately reports this (stderr, exit status) and
    /// closes, like a daemon failing startup validation.
    daemon_startup_failure: Option<(String, u32)>,
    /// `--stdio` exec is accepted by the transport but never
    /// confirmed: the carrier stalls pre-ready with a full queue.
    stall_daemon_exec: bool,
    commands: Arc<Mutex<Vec<String>>>,
}

fn test_state() -> FakeState {
    FakeState {
        accept_auth: true,
        home: "/home/testuser".to_string(),
        daemon_startup_failure: None,
        stall_daemon_exec: false,
        commands: Arc::new(Mutex::new(Vec::new())),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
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
        if cmd.contains("printf %s") {
            let _ = session.channel_success(channel);
            reply_and_close(session, channel, Some(self.state.home.clone()), 0);
        } else if cmd.contains("--stdio") {
            if self.state.stall_daemon_exec {
                // Never confirm: the client's exec() waits forever,
                // which is exactly the pre-ready stall under test.
            } else if let Some((stderr, status)) = &self.state.daemon_startup_failure {
                let _ = session.channel_success(channel);
                let _ = session.extended_data(channel, 1, stderr.clone().into_bytes());
                let _ = session.exit_status_request(channel, *status);
                let _ = session.eof(channel);
                let _ = session.close(channel);
            } else {
                let _ = session.channel_success(channel);
                self.modes.insert(channel, Mode::Daemon);
            }
        } else {
            let _ = session.channel_success(channel);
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
        if self.modes.get(&channel) == Some(&Mode::Daemon) {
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
                        let pong = Response::Pong {
                            id,
                            protocol: 2,
                            version: "fake-daemon".to_string(),
                            capabilities: negotiate_capabilities(
                                &capabilities,
                                &Capabilities::all(),
                            ),
                        };
                        let _ = session.data(channel, encode(&pong));
                    }
                    Ok(Some((_, used))) => {
                        let frame: Vec<u8> = buf.drain(..used).collect();
                        let _ = session.data(channel, frame);
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
        Ok(())
    }
}

fn fingerprint_of(key: &PublicKey) -> String {
    let rendered = key.fingerprint(HashAlg::Sha256).to_string();
    rendered
        .strip_prefix("SHA256:")
        .unwrap_or(&rendered)
        .trim_end_matches('=')
        .to_string()
}

fn host_keypair(seed_byte: u8) -> PrivateKey {
    let keypair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed_byte; 32]);
    PrivateKey::from(keypair)
}

/// Starts a fake server on an ephemeral port. Returns the address,
/// shared state, the host-key fingerprint, and the runtime keeping
/// the server alive.
fn start_fake_server(
    state: FakeState,
) -> (SocketAddr, Arc<FakeState>, String, tokio::runtime::Runtime) {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos() as u8;
    let host_key = host_keypair(seed | 1);
    let fingerprint = fingerprint_of(&host_key.public_key().clone());
    let state = Arc::new(state);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let addr = runtime.block_on(async {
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
        runtime.spawn(async move {
            let mut srv = FakeServer { state: state2 };
            let _ = srv.run_on_socket(config, &listener).await;
        });
        addr
    });
    (addr, state, fingerprint, runtime)
}

// ---------------------------------------------------------------------------
// FFI test client
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HostKeyPrompt {
    id: u64,
    host: String,
    port: u16,
    fingerprint: String,
    key_type: String,
}

struct Events {
    data: mpsc::Sender<Vec<u8>>,
    ready: mpsc::Sender<()>,
    close: mpsc::Sender<Option<String>>,
    host_key: mpsc::Sender<HostKeyPrompt>,
}

struct Channels {
    data: mpsc::Receiver<Vec<u8>>,
    ready: mpsc::Receiver<()>,
    close: mpsc::Receiver<Option<String>>,
    host_key: mpsc::Receiver<HostKeyPrompt>,
}

fn events() -> (Channels, Box<Events>) {
    let (data_tx, data_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (close_tx, close_rx) = mpsc::channel();
    let (host_key_tx, host_key_rx) = mpsc::channel();
    (
        Channels {
            data: data_rx,
            ready: ready_rx,
            close: close_rx,
            host_key: host_key_rx,
        },
        Box::new(Events {
            data: data_tx,
            ready: ready_tx,
            close: close_tx,
            host_key: host_key_tx,
        }),
    )
}

unsafe fn events_of(user_data: *mut c_void) -> &'static Events {
    // SAFETY: the test client owns the boxed Events until after the
    // FFI close returns (see Client), matching the shell contract.
    unsafe { &*(user_data as *const Events) }
}

unsafe extern "C" fn on_data(user_data: *mut c_void, data: *const u8, len: usize) {
    let bytes = if len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
    };
    let _ = unsafe { events_of(user_data) }.data.send(bytes);
}

unsafe extern "C" fn on_ready(user_data: *mut c_void) {
    let _ = unsafe { events_of(user_data) }.ready.send(());
}

unsafe extern "C" fn on_close(user_data: *mut c_void, reason: *const c_char) {
    let text = if reason.is_null() {
        None
    } else {
        Some(
            unsafe { std::ffi::CStr::from_ptr(reason) }
                .to_string_lossy()
                .into_owned(),
        )
    };
    let _ = unsafe { events_of(user_data) }.close.send(text);
}

unsafe extern "C" fn on_host_key(
    user_data: *mut c_void,
    request_id: u64,
    host: *const c_char,
    port: u16,
    fingerprint: *const c_char,
    key_type: *const c_char,
) {
    let read = |ptr: *const c_char| {
        unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    };
    let _ = unsafe { events_of(user_data) }
        .host_key
        .send(HostKeyPrompt {
            id: request_id,
            host: read(host),
            port,
            fingerprint: read(fingerprint),
            key_type: read(key_type),
        });
}

struct Client {
    handle: *mut KestrelRemoteSsh,
    channels: Channels,
    // Kept alive until after ffi close (callback user_data); only
    // its lifetime matters, hence the underscore.
    _events: Option<Box<Events>>,
}

impl Client {
    #[allow(clippy::too_many_arguments)]
    fn open(
        addr: SocketAddr,
        expected_fingerprint: Option<&str>,
        daemon_path: Option<&str>,
        roots_json: Option<&str>,
    ) -> Client {
        let (channels, events) = events();
        // The Box allocation is stable across moves, so the raw
        // pointer stays valid while `Client` owns the box.
        let events_ptr = events.as_ref() as *const Events as *mut c_void;
        let host = CString::new("127.0.0.1").unwrap();
        let username = CString::new("testuser").unwrap();
        let daemon_path_c = daemon_path.map(|p| CString::new(p).unwrap());
        let roots_c = roots_json.map(|r| CString::new(r).unwrap());
        let expected_c = expected_fingerprint.map(|f| CString::new(f).unwrap());
        let pem = CLIENT_KEY_PEM.as_bytes();
        let handle = unsafe {
            kestrel_remote_ssh_open(
                host.as_ptr(),
                addr.port(),
                username.as_ptr(),
                pem.as_ptr(),
                pem.len(),
                std::ptr::null(),
                daemon_path_c
                    .as_ref()
                    .map_or(std::ptr::null(), |c| c.as_ptr()),
                roots_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                expected_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                10,
                Some(on_host_key),
                events_ptr,
                Some(on_data),
                events_ptr,
                Some(on_ready),
                events_ptr,
                Some(on_close),
                events_ptr,
            )
        };
        assert!(!handle.is_null(), "ssh open returned null");
        Client {
            handle,
            channels,
            _events: Some(events),
        }
    }

    fn send(&self, bytes: &[u8]) -> KestrelStatus {
        unsafe { kestrel_remote_ssh_send(self.handle, bytes.as_ptr(), bytes.len()) }
    }

    fn decide(&self, request_id: u64, trusted: bool) -> KestrelStatus {
        unsafe {
            kestrel_remote_ssh_host_key_decide(self.handle, request_id, if trusted { 1 } else { 0 })
        }
    }

    fn failure_kind(&self) -> KestrelRemoteSshFailureKind {
        unsafe { kestrel_remote_ssh_failure_kind(self.handle) }
    }

    fn last_error(&self) -> String {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_remote_ssh_last_error(self.handle, &mut out) };
        assert_eq!(status, KestrelStatus::Ok);
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn recv_ready(&self) {
        self.channels
            .ready
            .recv_timeout(RECV_TIMEOUT)
            .expect("ready callback never fired");
    }

    fn recv_close(&self) -> Option<String> {
        self.channels
            .close
            .recv_timeout(RECV_TIMEOUT)
            .expect("close callback never fired")
    }

    fn close(&mut self) {
        if !self.handle.is_null() {
            let status = unsafe { kestrel_remote_ssh_close(self.handle) };
            assert_eq!(status, KestrelStatus::Ok);
            self.handle = std::ptr::null_mut();
        }
        // Safe to release the callback context only now: the FFI
        // close guarantees no callback fires after it returns. The
        // box itself drops with the Client (after any post-close
        // channel assertions in tests).
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            let _ = unsafe { kestrel_remote_ssh_close(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn framed_stat(id: u64) -> Vec<u8> {
    encode(&Request::FsStat {
        id,
        path: "/home/testuser/work/main.rs".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn pinned_connect_ready_and_echo_roundtrip() {
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(addr, Some(&fingerprint), None, None);
    client.recv_ready();
    // Pinned: no prompt may be issued for the matching key.
    assert!(
        client
            .channels
            .host_key
            .recv_timeout(Duration::from_millis(300))
            .is_err(),
        "pinned match prompted unexpectedly"
    );
    let frame = framed_stat(41);
    assert_eq!(client.send(&frame), KestrelStatus::Ok);
    let echoed = client
        .channels
        .data
        .recv_timeout(RECV_TIMEOUT)
        .expect("no echoed data");
    assert_eq!(echoed, frame);
    assert_eq!(
        client.failure_kind(),
        KestrelRemoteSshFailureKind::NoFailure
    );
    assert_eq!(client.last_error(), "");
    client.close();
    // Local close: exactly one terminal callback, null reason.
    assert_eq!(
        client.channels.close.recv_timeout(RECV_TIMEOUT).ok(),
        Some(None)
    );
    assert!(client
        .channels
        .close
        .recv_timeout(Duration::from_millis(300))
        .is_err());
}

#[test]
fn framed_hello_gets_pong_over_the_carrier() {
    // The honest e2e shape: genuine `remote-proto` frames (Hello →
    // Pong) riding the SSH byte pipe between the C ABI and the fake
    // daemon, chunked arbitrarily by russh.
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(addr, Some(&fingerprint), None, None);
    client.recv_ready();
    let hello = encode(&Request::Hello {
        id: 7,
        protocol: 2,
        version: "carrier-test".to_string(),
        capabilities: Capabilities::all(),
        auth_token: None,
    });
    assert_eq!(client.send(&hello), KestrelStatus::Ok);
    let mut bytes = client
        .channels
        .data
        .recv_timeout(RECV_TIMEOUT)
        .expect("no pong bytes");
    // Pong might split across data callbacks.
    while decode::<Response>(&bytes).unwrap().is_none() {
        let more = client
            .channels
            .data
            .recv_timeout(RECV_TIMEOUT)
            .expect("pong frame never completed");
        bytes.extend_from_slice(&more);
    }
    let (response, _) = decode::<Response>(&bytes).unwrap().unwrap();
    match response {
        Response::Pong { id, protocol, .. } => {
            assert_eq!(id, 7);
            assert_eq!(protocol, 2);
        }
        other => panic!("expected Pong, got {other:?}"),
    }
    client.close();
}

#[test]
fn explicit_daemon_path_and_roots_reach_the_exec_command() {
    let (addr, state, fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(
        addr,
        Some(&fingerprint),
        Some("/home/testuser/.kestrel/bin/kestrel-remote"),
        Some(r#"["/home/testuser/work","/home/testuser/my projects"]"#),
    );
    client.recv_ready();
    // `exec(false)` does not wait for the server's success reply,
    // so the fake may record the command just after `ready` fires:
    // poll briefly for it to land.
    let deadline = Instant::now() + Duration::from_secs(5);
    let commands = loop {
        let commands = state.commands.lock().unwrap().clone();
        if commands.iter().any(|c| c.contains("--stdio")) || Instant::now() > deadline {
            break commands;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        commands.iter().any(|c| c.contains("--stdio")
            && c.contains("--root '/home/testuser/work'")
            && c.contains("--root '/home/testuser/my projects'")),
        "expected daemon exec with roots; commands: {commands:?}"
    );
    // An explicit absolute path needs no $HOME probe channel.
    assert!(
        !commands.iter().any(|c| c.contains("printf")),
        "explicit path prompted a $HOME probe: {commands:?}"
    );
    client.close();
}

#[test]
fn auth_rejection_is_a_typed_failure_without_ready() {
    let mut state = test_state();
    state.accept_auth = false;
    let (addr, _state, fingerprint, _runtime) = start_fake_server(state);
    let mut client = Client::open(addr, Some(&fingerprint), None, None);
    let reason = client.recv_close();
    assert_eq!(
        client.failure_kind(),
        KestrelRemoteSshFailureKind::AuthFailed
    );
    let text = reason.expect("auth failure must carry a reason");
    assert!(text.contains("authentication"), "reason: {text}");
    assert!(
        client.channels.ready.try_recv().is_err(),
        "ready fired on auth failure"
    );
    client.close();
}

#[test]
fn unknown_host_prompt_accept_connects() {
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(addr, None, None, None);
    let prompt = client
        .channels
        .host_key
        .recv_timeout(RECV_TIMEOUT)
        .expect("host-key prompt never fired");
    assert_eq!(prompt.host, "127.0.0.1");
    assert_eq!(prompt.port, addr.port());
    assert_eq!(prompt.fingerprint, fingerprint);
    assert_eq!(prompt.key_type, "ssh-ed25519");
    assert_eq!(client.decide(prompt.id, true), KestrelStatus::Ok);
    // A second decide for the same id is refused.
    assert_eq!(
        client.decide(prompt.id, true),
        KestrelStatus::InvalidArgument
    );
    client.recv_ready();
    client.close();
}

#[test]
fn unknown_host_prompt_reject_fails_closed() {
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(addr, None, None, None);
    let prompt = client
        .channels
        .host_key
        .recv_timeout(RECV_TIMEOUT)
        .expect("host-key prompt never fired");
    assert_eq!(prompt.fingerprint, fingerprint);
    assert_eq!(client.decide(prompt.id, false), KestrelStatus::Ok);
    let _reason = client.recv_close();
    assert_eq!(
        client.failure_kind(),
        KestrelRemoteSshFailureKind::HostKeyRejected
    );
    assert!(client.channels.ready.try_recv().is_err());
    client.close();
}

#[test]
fn pinned_mismatch_hard_fails_without_prompt() {
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    let other = fingerprint_of(&host_keypair(0x5A).public_key().clone());
    assert_ne!(other, fingerprint);
    let mut client = Client::open(addr, Some(&other), None, None);
    let reason = client
        .recv_close()
        .expect("changed key must carry a reason");
    assert_eq!(
        client.failure_kind(),
        KestrelRemoteSshFailureKind::HostKeyChanged
    );
    assert!(
        reason.contains(&fingerprint),
        "presented fp missing: {reason}"
    );
    assert!(reason.contains(&other), "recorded fp missing: {reason}");
    assert!(
        client
            .channels
            .host_key
            .recv_timeout(Duration::from_millis(300))
            .is_err(),
        "changed key prompted (must hard-fail, never auto-trust/prompt)"
    );
    assert!(client.channels.ready.try_recv().is_err());
    client.close();
}

#[test]
fn daemon_startup_failure_surfaces_stderr_tail() {
    let mut state = test_state();
    state.daemon_startup_failure = Some((
        "kestrel-remote: --root /nope: no such directory\n".to_string(),
        2,
    ));
    let (addr, _state, fingerprint, _runtime) = start_fake_server(state);
    let mut client = Client::open(addr, Some(&fingerprint), None, None);
    let reason = client.recv_close().expect("startup failure reason");
    assert_eq!(
        client.failure_kind(),
        KestrelRemoteSshFailureKind::DaemonExited
    );
    assert!(
        reason.contains("no such directory"),
        "stderr tail missing: {reason}"
    );
    assert!(
        reason.contains("exit status 2"),
        "exit status missing: {reason}"
    );
    client.close();
}

#[test]
fn full_send_queue_reports_would_block() {
    let mut state = test_state();
    state.stall_daemon_exec = true;
    let (addr, _state, fingerprint, _runtime) = start_fake_server(state);
    let mut client = Client::open(addr, Some(&fingerprint), None, None);
    // The carrier stalls pre-ready (exec never confirmed), so the
    // bounded queue fills deterministically: early sends queue,
    // later sends report WouldBlock instead of blocking or dropping.
    let frame = framed_stat(1);
    let mut statuses = Vec::new();
    for _ in 0..80 {
        statuses.push(client.send(&frame));
    }
    assert_eq!(statuses[0], KestrelStatus::Ok);
    assert!(
        statuses.contains(&KestrelStatus::WouldBlock),
        "queue never reported WouldBlock: {statuses:?}"
    );
    assert!(
        !statuses.contains(&KestrelStatus::InvalidArgument),
        "live handle reported InvalidArgument: {statuses:?}"
    );
    client.close();
    // Shutdown during the stalled exec still retires the carrier
    // with exactly one (local, null-reason) close callback.
    assert_eq!(
        client.channels.close.recv_timeout(RECV_TIMEOUT).ok(),
        Some(None)
    );
}

#[test]
fn close_during_pending_prompt_retires_without_hang() {
    let (addr, _state, _fingerprint, _runtime) = start_fake_server(test_state());
    let mut client = Client::open(addr, None, None, None);
    let _prompt = client
        .channels
        .host_key
        .recv_timeout(RECV_TIMEOUT)
        .expect("host-key prompt never fired");
    let started = Instant::now();
    client.close();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "close during prompt took {elapsed:?}"
    );
    // Exactly one terminal close callback, and nothing afterwards.
    assert!(client.channels.close.recv_timeout(RECV_TIMEOUT).is_ok());
    assert!(client
        .channels
        .close
        .recv_timeout(Duration::from_millis(300))
        .is_err());
    assert!(client
        .channels
        .data
        .recv_timeout(Duration::from_millis(100))
        .is_err());
    assert!(client
        .channels
        .ready
        .recv_timeout(Duration::from_millis(100))
        .is_err());
    assert!(client
        .channels
        .host_key
        .recv_timeout(Duration::from_millis(100))
        .is_err());
}

#[test]
fn repeated_connect_close_cycles_retire_cleanly() {
    let (addr, _state, fingerprint, _runtime) = start_fake_server(test_state());
    for _ in 0..15 {
        let mut client = Client::open(addr, Some(&fingerprint), None, None);
        client.recv_ready();
        let started = Instant::now();
        client.close();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cycle close took {:?}",
            started.elapsed()
        );
    }
}

#[test]
fn invalid_open_arguments_return_null() {
    let pem = CLIENT_KEY_PEM.as_bytes();
    let open = |host: *const c_char,
                pem_ptr: *const u8,
                pem_len: usize,
                daemon_path: *const c_char,
                timeout: i64| unsafe {
        kestrel_remote_ssh_open(
            host,
            22,
            c"testuser".as_ptr(),
            pem_ptr,
            pem_len,
            std::ptr::null(),
            daemon_path,
            std::ptr::null(),
            std::ptr::null(),
            timeout,
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        )
    };
    // Garbage identity.
    assert!(open(
        c"127.0.0.1".as_ptr(),
        b"not a key".as_ptr(),
        9,
        std::ptr::null(),
        10
    )
    .is_null());
    // Relative daemon path (PATH searching is refused).
    assert!(open(
        c"127.0.0.1".as_ptr(),
        pem.as_ptr(),
        pem.len(),
        c"relative/kestrel-remote".as_ptr(),
        10
    )
    .is_null());
    // Empty host.
    assert!(open(c"".as_ptr(), pem.as_ptr(), pem.len(), std::ptr::null(), 10).is_null());
    // Negative timeout.
    assert!(open(
        c"127.0.0.1".as_ptr(),
        pem.as_ptr(),
        pem.len(),
        std::ptr::null(),
        -3
    )
    .is_null());
}
