//! Behaviour tests for PTY sessions through the real `kestrel-remote
//! --stdio` binary: framed protocol v1 requests in, streamed
//! `PtyOpened`/`PtyOutput`/`Exit` frames out.
//!
//! The daemon targets macOS/Linux hosts with a real PTY, so the whole
//! file is `cfg(unix)`.

#![cfg(unix)]

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{decode, encode, Capabilities, ErrorCode, Request, Response};

const TIMEOUT: Duration = Duration::from_secs(15);

/// A spawned daemon plus a reader thread decoding its stdout frames onto
/// a channel.
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Response>,
}

impl Daemon {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn kestrel-remote");
        let mut stdout = child.stdout.take().expect("stdout piped");
        let (tx, frames) = channel();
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
            frames,
        }
    }

    fn send(&mut self, req: &Request) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&encode(req)).expect("write request");
        stdin.flush().expect("flush request");
    }

    fn next(&self) -> Response {
        self.frames
            .recv_timeout(TIMEOUT)
            .expect("timed out waiting for a daemon frame")
    }

    /// Collects frames for `id` until `done` accepts them.
    fn until(&self, id: u64, mut done: impl FnMut(&[Response]) -> bool) -> Vec<Response> {
        let deadline = Instant::now() + TIMEOUT;
        let mut frames = Vec::new();
        while !done(&frames) {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for session {id}: {frames:?}"
            );
            match self.frames.recv_timeout(deadline - now) {
                Ok(frame) if frame.id() == id => frames.push(frame),
                Ok(_) => {}
                Err(err) => panic!("waiting for session {id}: {err}; frames={frames:?}"),
            }
        }
        frames
    }

    fn hello(&mut self) {
        self.send(&Request::Hello {
            id: 1,
            protocol: 1,
            version: "pty-integration-test".to_string(),
            capabilities: Capabilities {
                pty: true,
                ..Default::default()
            },
            auth_token: None,
        });
        match self.next() {
            Response::Pong {
                id: 1,
                protocol: 1,
                capabilities,
                ..
            } => assert!(capabilities.pty, "pty capability not negotiated"),
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    fn open_shell(&mut self, id: u64) {
        self.send(&Request::PtyOpen {
            id,
            command: Some("/bin/sh".to_string()),
            args: vec![],
            cwd: None,
            env: vec![],
            cols: 80,
            rows: 24,
        });
        match self.next() {
            Response::PtyOpened { id: opened } => assert_eq!(opened, id),
            other => panic!("expected PtyOpened, got {other:?}"),
        }
    }

    fn input(&mut self, id: u64, data: &str) {
        self.send(&Request::PtyInput {
            id,
            data: data.to_string(),
        });
    }

    /// Drops stdin (the client went away) and waits for the process to
    /// exit, panicking past `timeout`.
    fn close_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        self.stdin.take();
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("try_wait") {
                Some(status) => return status,
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon did not exit within {timeout:?}"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn output_text(frames: &[Response]) -> String {
    let mut text = String::new();
    for frame in frames {
        if let Response::PtyOutput { data, .. } = frame {
            text.push_str(data);
        }
    }
    text
}

fn is_terminal(frames: &[Response]) -> bool {
    frames.last().is_some_and(Response::is_terminal)
}

#[test]
fn interactive_shell_echo_resize_and_exit_over_stdio() {
    let mut daemon = Daemon::spawn();
    daemon.hello();
    daemon.open_shell(7);

    // The acceptance path: run a shell, send a command, read its output.
    // The token appears twice: tty echo of the typed line, then output.
    daemon.input(7, "echo hi-from-binary\r\n");
    let frames = daemon.until(7, |frames| {
        output_text(frames).matches("hi-from-binary").count() >= 2
    });
    assert!(output_text(&frames).contains("hi-from-binary"));

    daemon.send(&Request::PtyResize {
        id: 7,
        cols: 120,
        rows: 40,
    });
    daemon.input(7, "stty size\r\n");
    let frames = daemon.until(7, |frames| output_text(frames).contains("40 120"));
    assert!(output_text(&frames).contains("40 120"));

    daemon.send(&Request::PtyClose { id: 7 });
    let frames = daemon.until(7, is_terminal);
    assert!(matches!(frames.last(), Some(Response::Exit { id: 7, .. })));

    // Input/resize to the finished session get no reply (protocol v1
    // gives them none) and do not disturb the daemon.
    daemon.input(7, "echo too-late\r\n");
    daemon.send(&Request::PtyResize {
        id: 7,
        cols: 10,
        rows: 10,
    });
    assert_eq!(
        daemon.frames.recv_timeout(Duration::from_millis(500)),
        Err(RecvTimeoutError::Timeout)
    );

    let status = daemon.close_and_wait(Duration::from_secs(5));
    assert!(status.success(), "daemon exit status: {status}");
}

#[test]
fn shell_exit_code_is_reported_over_stdio() {
    let mut daemon = Daemon::spawn();
    daemon.hello();
    daemon.open_shell(2);
    daemon.input(2, "exit 3\r\n");
    let frames = daemon.until(2, is_terminal);
    assert!(matches!(
        frames.last(),
        Some(Response::Exit { id: 2, code: 3 })
    ));
    let status = daemon.close_and_wait(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn stdin_eof_terminates_the_session_and_exits_promptly() {
    let mut daemon = Daemon::spawn();
    daemon.hello();
    daemon.send(&Request::PtyOpen {
        id: 3,
        command: Some("/bin/sleep".to_string()),
        args: vec!["30".to_string()],
        cwd: None,
        env: vec![],
        cols: 80,
        rows: 24,
    });
    match daemon.next() {
        Response::PtyOpened { id: 3 } => {}
        other => panic!("expected PtyOpened, got {other:?}"),
    }
    // Client vanishes mid-session: the daemon must kill `sleep 30`, not
    // wait for it, and exit promptly.
    let status = daemon.close_and_wait(Duration::from_secs(5));
    assert!(status.success(), "daemon exit status: {status}");
}

#[test]
fn spawn_failure_and_bad_size_are_terminal_errors_and_daemon_survives() {
    let mut daemon = Daemon::spawn();
    daemon.hello();

    daemon.send(&Request::PtyOpen {
        id: 4,
        command: Some("/nonexistent/kestrel-nope".to_string()),
        args: vec![],
        cwd: None,
        env: vec![],
        cols: 80,
        rows: 24,
    });
    match daemon.next() {
        Response::Error {
            id: 4,
            code: ErrorCode::Io,
            ..
        } => {}
        other => panic!("expected spawn Error, got {other:?}"),
    }

    daemon.send(&Request::PtyOpen {
        id: 5,
        command: Some("/bin/sh".to_string()),
        args: vec![],
        cwd: None,
        env: vec![],
        cols: 0,
        rows: 24,
    });
    match daemon.next() {
        Response::Error {
            id: 5,
            code: ErrorCode::InvalidInput,
            ..
        } => {}
        other => panic!("expected InvalidInput Error, got {other:?}"),
    }

    // The daemon is unharmed: a real session still works end to end.
    daemon.open_shell(6);
    daemon.input(6, "exit 0\r\n");
    let frames = daemon.until(6, is_terminal);
    assert!(matches!(
        frames.last(),
        Some(Response::Exit { id: 6, code: 0 })
    ));
    let status = daemon.close_and_wait(Duration::from_secs(5));
    assert!(status.success());
}
