//! `--require-token` behaviour of the `kestrel-remote --stdio`
//! binary: spawn the real daemon with the flag (and the secret in
//! `KESTREL_REMOTE_TOKEN`, never argv), drive it over pipes, and
//! assert that a missing/wrong token is refused with the existing
//! `Forbidden` code and the session closes before any capability
//! is granted, while the correct token negotiates normally.
//!
//! Startup validation is covered here too: the flag without a
//! usable env value exits 2 before serving anything.

#![cfg(unix)]

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{
    decode, encode, Capabilities, ErrorCode, Request, Response, PROTOCOL_VERSION,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN: &str = "test-token-0123456789abcdef";

fn hello(id: u64, auth_token: Option<&str>) -> Request {
    Request::Hello {
        id,
        protocol: PROTOCOL_VERSION,
        version: "daemon-token-test".to_string(),
        capabilities: Capabilities::all(),
        auth_token: auth_token.map(str::to_string),
    }
}

/// A running token-requiring daemon binary with a framed-response
/// reader thread. The reader drops the sender at EOF, so a closed
/// session shows up as a disconnected `responses` channel.
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Response>,
}

impl Daemon {
    /// Spawns `kestrel-remote --stdio --require-token` with
    /// `KESTREL_REMOTE_TOKEN` set to `token` in the daemon's
    /// environment (only there — never in argv).
    fn start_with_token(token: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .args(["--stdio", "--require-token"])
            .env("KESTREL_REMOTE_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kestrel-remote");
        let mut stdout = child.stdout.take().expect("stdout piped");
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        loop {
                            match decode::<Response>(&buf) {
                                Ok(Some((resp, used))) => {
                                    buf.drain(..used);
                                    if tx.send(resp).is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => return,
                            }
                        }
                    }
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            responses: rx,
        }
    }

    fn send(&mut self, req: &Request) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(&encode(req)).expect("write to daemon");
        stdin.flush().expect("flush to daemon");
    }

    fn recv(&self) -> Response {
        self.responses
            .recv_timeout(TIMEOUT)
            .expect("timed out waiting for a daemon frame")
    }

    /// Waits until the daemon closes the session (stdout EOF) or
    /// the deadline passes; true when the channel disconnected.
    fn session_closed(&self, timeout: Duration) -> bool {
        matches!(
            self.responses.recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected)
        )
    }

    fn finish(mut self) -> ExitStatus {
        drop(self.stdin.take());
        wait_for_exit(&mut self.child, Duration::from_secs(5))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait daemon") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not exit within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_authentication_refused(daemon: &Daemon, hello_id: u64) {
    match daemon.recv() {
        Response::Error {
            id,
            code: ErrorCode::Forbidden,
            message,
        } => {
            assert_eq!(id, hello_id);
            assert!(
                message.contains("authentication required"),
                "message: {message}"
            );
        }
        other => panic!("expected Forbidden authentication refusal, got {other:?}"),
    }
}

#[test]
fn hello_without_token_is_refused_and_session_closes() {
    let mut daemon = Daemon::start_with_token(TOKEN);
    daemon.send(&hello(1, None));
    assert_authentication_refused(&daemon, 1);
    // The session closes after the refusal: buffered/further frames
    // are never served, even with stdin still open.
    assert!(
        daemon.session_closed(Duration::from_secs(5)),
        "daemon kept the session open after refusing authentication"
    );
    assert!(daemon.finish().success());
}

#[test]
fn hello_with_wrong_token_is_refused_and_session_closes() {
    let mut daemon = Daemon::start_with_token(TOKEN);
    daemon.send(&hello(1, Some("wrong-token-0123456789abcdef")));
    assert_authentication_refused(&daemon, 1);
    assert!(
        daemon.session_closed(Duration::from_secs(5)),
        "daemon kept the session open after refusing authentication"
    );
    assert!(daemon.finish().success());
}

#[test]
fn hello_with_correct_token_negotiates_and_serves_exec() {
    let mut daemon = Daemon::start_with_token(TOKEN);
    daemon.send(&hello(1, Some(TOKEN)));
    match daemon.recv() {
        Response::Pong {
            id: 1, protocol, ..
        } => {
            assert_eq!(protocol, PROTOCOL_VERSION);
        }
        other => panic!("expected Pong with the correct token, got {other:?}"),
    }
    // Capabilities are actually granted after the token check.
    daemon.send(&Request::Exec {
        id: 2,
        program: "echo".to_string(),
        args: vec!["authenticated".to_string()],
        cwd: None,
        env: vec![],
        stdin: None,
        timeout_ms: None,
    });
    let mut saw_terminal = false;
    while let Ok(frame) = daemon.responses.recv_timeout(TIMEOUT) {
        match &frame {
            Response::Output { id: 2, data, .. } => {
                assert!(data.contains("authenticated"), "output: {data:?}");
            }
            Response::Exit { id: 2, code: 0 } => {
                saw_terminal = true;
                break;
            }
            other => panic!("unexpected frame during exec: {other:?}"),
        }
    }
    assert!(saw_terminal, "exec never finished");
    assert!(daemon.finish().success());
}

#[test]
fn exec_before_hello_gets_no_capability_even_with_token_daemon() {
    // A token is never accepted late into usefulness: pre-Hello
    // work is refused by the (empty) negotiated set exactly as in
    // the tokenless daemon, and only a Hello can open the session.
    let mut daemon = Daemon::start_with_token(TOKEN);
    daemon.send(&Request::Exec {
        id: 1,
        program: "echo".to_string(),
        args: vec!["sneaky".to_string()],
        cwd: None,
        env: vec![],
        stdin: None,
        timeout_ms: None,
    });
    match daemon.recv() {
        Response::Error {
            id: 1,
            code: ErrorCode::Forbidden,
            ..
        } => {}
        other => panic!("expected Forbidden before Hello, got {other:?}"),
    }
    // ...and the correct Hello afterwards still opens the session.
    daemon.send(&hello(2, Some(TOKEN)));
    match daemon.recv() {
        Response::Pong { id: 2, .. } => {}
        other => panic!("expected Pong after pre-Hello refusal, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn require_token_without_env_exits_2_before_serving() {
    let output = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
        .args(["--stdio", "--require-token"])
        .env_remove("KESTREL_REMOTE_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run kestrel-remote");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("KESTREL_REMOTE_TOKEN"), "stderr: {stderr}");
    assert!(output.stdout.is_empty(), "nothing may be served on stdout");
}

#[test]
fn require_token_with_short_env_exits_2_before_serving() {
    let output = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
        .args(["--stdio", "--require-token"])
        .env("KESTREL_REMOTE_TOKEN", "too-short")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run kestrel-remote");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("at least 16"), "stderr: {stderr}");
    assert!(
        !stderr.contains("too-short"),
        "stderr echoes the secret: {stderr}"
    );
    assert!(output.stdout.is_empty(), "nothing may be served on stdout");
}
