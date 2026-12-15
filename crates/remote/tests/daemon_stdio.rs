//! Behaviour tests for the `kestrel-remote --stdio` binary: spawn the real
//! daemon, drive it over pipes with framed protocol-v1 requests, and assert
//! on the framed responses — handshake, streaming, exit codes (signal kills
//! report `128 + signo`), cancellation, concurrency, and shutdown.
//!
//! The test programs (`echo`, `false`, `sh`, `sleep`) are Unix fixtures;
//! CI runs on ubuntu-latest and macos-latest.

#![cfg(unix)]

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{
    decode, encode, Capabilities, EnvEntry, ErrorCode, Request, Response, Stream, PROTOCOL_VERSION,
};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A running daemon binary with a framed-response reader thread.
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Response>,
}

impl Daemon {
    /// Spawns the daemon without handshaking (for handshake tests).
    fn start_raw() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .arg("--stdio")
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

    /// Spawns the daemon and completes the `Hello` handshake the way a real
    /// client session starts.
    fn start() -> Self {
        let mut daemon = Self::start_raw();
        daemon.send(&Request::Hello {
            id: 0,
            protocol: PROTOCOL_VERSION,
            version: "daemon-stdio-test".to_string(),
            capabilities: Capabilities::all(),
            auth_token: None,
        });
        match daemon.recv() {
            Response::Pong {
                id: 0, protocol, ..
            } => assert_eq!(protocol, PROTOCOL_VERSION),
            other => panic!("expected Pong to Hello, got {other:?}"),
        }
        daemon
    }

    fn send(&mut self, req: &Request) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(&encode(req)).expect("write to daemon");
        stdin.flush().expect("flush to daemon");
    }

    fn exec(
        &mut self,
        id: u64,
        program: &str,
        args: &[&str],
        cwd: Option<&str>,
        env: &[(&str, &str)],
    ) {
        self.send(&Request::Exec {
            id,
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: env
                .iter()
                .map(|(k, v)| EnvEntry {
                    key: k.to_string(),
                    value: v.to_string(),
                })
                .collect(),
            stdin: None,
            timeout_ms: None,
        });
    }

    fn recv(&self) -> Response {
        self.responses
            .recv_timeout(TIMEOUT)
            .expect("timed out waiting for a daemon frame")
    }

    /// Collects frames for `id` until its terminal frame (`Exit`/`Error`).
    fn collect(&self, id: u64) -> Vec<Response> {
        let mut frames = Vec::new();
        loop {
            let frame = self.recv();
            let terminal = matches!(
                frame,
                Response::Exit { id: seen, .. } | Response::Error { id: seen, .. } if seen == id
            );
            frames.push(frame);
            if terminal {
                return frames;
            }
        }
    }

    fn close_input(&mut self) {
        drop(self.stdin.take());
    }

    /// Closes stdin and waits for the daemon to exit.
    fn finish(mut self) -> ExitStatus {
        self.close_input();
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

fn stream_text(frames: &[Response], id: u64, stream: Stream) -> String {
    let mut text = String::new();
    for frame in frames {
        if let Response::Output {
            id: seen,
            stream: seen_stream,
            data,
        } = frame
        {
            if *seen == id && *seen_stream == stream {
                text.push_str(data);
            }
        }
    }
    text
}

fn unique_temp_dir() -> std::path::PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "kestrel-daemon-test-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn hello_negotiates_protocol_and_capabilities() {
    let mut daemon = Daemon::start_raw();
    daemon.send(&Request::Hello {
        id: 1,
        protocol: PROTOCOL_VERSION,
        version: "daemon-stdio-test".to_string(),
        capabilities: Capabilities {
            exec: true,
            ..Default::default()
        },
        auth_token: None,
    });
    match daemon.recv() {
        Response::Pong {
            id: 1,
            protocol,
            capabilities,
            ..
        } => {
            assert_eq!(protocol, PROTOCOL_VERSION);
            assert!(capabilities.exec);
            assert!(!capabilities.pty, "only advertised capabilities negotiate");
        }
        other => panic!("expected Pong, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn hello_with_unsupported_protocol_is_rejected() {
    let mut daemon = Daemon::start_raw();
    daemon.send(&Request::Hello {
        id: 2,
        protocol: 99,
        version: "daemon-stdio-test".to_string(),
        capabilities: Capabilities::all(),
        auth_token: None,
    });
    match daemon.recv() {
        Response::Error {
            id: 2,
            code: ErrorCode::UnsupportedProtocol,
            ..
        } => {}
        other => panic!("expected UnsupportedProtocol error, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn exec_before_hello_is_forbidden() {
    let mut daemon = Daemon::start_raw();
    daemon.exec(1, "echo", &["hello"], None, &[]);
    match daemon.recv() {
        Response::Error {
            id: 1,
            code: ErrorCode::Forbidden,
            message,
        } => assert!(message.contains("Exec"), "message: {message}"),
        other => panic!("expected Forbidden before Hello, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn unnegotiated_capabilities_are_forbidden() {
    let mut daemon = Daemon::start_raw();
    daemon.send(&Request::Hello {
        id: 0,
        protocol: PROTOCOL_VERSION,
        version: "daemon-stdio-test".to_string(),
        capabilities: Capabilities {
            fs_read: true,
            ..Default::default()
        },
        auth_token: None,
    });
    match daemon.recv() {
        Response::Pong {
            id: 0,
            capabilities,
            ..
        } => assert!(capabilities.fs_read && !capabilities.exec),
        other => panic!("expected Pong, got {other:?}"),
    }
    // Exec, PTY and LSP all need capabilities this Hello did not grant.
    daemon.exec(2, "echo", &["hello"], None, &[]);
    match daemon.recv() {
        Response::Error {
            id: 2,
            code: ErrorCode::Forbidden,
            ..
        } => {}
        other => panic!("expected Forbidden for Exec, got {other:?}"),
    }
    daemon.send(&Request::PtyOpen {
        id: 3,
        command: Some("/bin/sh".to_string()),
        args: vec![],
        cwd: None,
        env: vec![],
        cols: 80,
        rows: 24,
    });
    match daemon.recv() {
        Response::Error {
            id: 3,
            code: ErrorCode::Forbidden,
            ..
        } => {}
        other => panic!("expected Forbidden for PtyOpen, got {other:?}"),
    }
    daemon.send(&Request::LspSpawn {
        id: 4,
        program: "/bin/true".to_string(),
        args: vec![],
        cwd: None,
        env: vec![],
    });
    match daemon.recv() {
        Response::Error {
            id: 4,
            code: ErrorCode::Forbidden,
            ..
        } => {}
        other => panic!("expected Forbidden for LspSpawn, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn echo_streams_stdout_then_exit_zero() {
    let mut daemon = Daemon::start();
    daemon.exec(1, "echo", &["hello"], None, &[]);
    let frames = daemon.collect(1);
    assert_eq!(stream_text(&frames, 1, Stream::Stdout), "hello\n");
    assert_eq!(stream_text(&frames, 1, Stream::Stderr), "");
    assert_eq!(frames.last().unwrap(), &Response::Exit { id: 1, code: 0 });
    // Every Output precedes the terminal Exit.
    let exit_at = frames
        .iter()
        .position(|f| matches!(f, Response::Exit { .. }))
        .unwrap();
    assert_eq!(exit_at, frames.len() - 1);
    assert!(daemon.finish().success());
}

#[test]
fn failing_command_reports_its_exit_code() {
    let mut daemon = Daemon::start();
    daemon.exec(2, "false", &[], None, &[]);
    let frames = daemon.collect(2);
    assert_eq!(frames.last().unwrap(), &Response::Exit { id: 2, code: 1 });
    assert!(daemon.finish().success());
}

#[test]
fn stdout_and_stderr_arrive_tagged() {
    let mut daemon = Daemon::start();
    daemon.exec(3, "sh", &["-c", "echo out; echo err >&2"], None, &[]);
    let frames = daemon.collect(3);
    assert_eq!(stream_text(&frames, 3, Stream::Stdout), "out\n");
    assert_eq!(stream_text(&frames, 3, Stream::Stderr), "err\n");
    assert!(daemon.finish().success());
}

#[test]
fn env_and_cwd_are_applied() {
    let dir = unique_temp_dir();
    let marker = dir.join("marker");
    let mut daemon = Daemon::start();
    daemon.exec(
        4,
        "sh",
        &["-c", "echo \"val=$KESTREL_DAEMON_TEST\"; touch marker"],
        Some(dir.to_str().unwrap()),
        &[("KESTREL_DAEMON_TEST", "from-env")],
    );
    let frames = daemon.collect(4);
    assert_eq!(stream_text(&frames, 4, Stream::Stdout), "val=from-env\n");
    assert!(marker.exists(), "cwd was not applied");
    assert!(daemon.finish().success());
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn spawn_failure_is_error_without_exit_and_daemon_survives() {
    let mut daemon = Daemon::start();
    daemon.exec(5, "/definitely/not/a-real-program-kestrel", &[], None, &[]);
    let frames = daemon.collect(5);
    assert!(
        matches!(
            frames.last().unwrap(),
            Response::Error { id: 5, code: ErrorCode::Io, message } if message.contains("failed to start")
        ),
        "frames: {frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f, Response::Exit { id: 5, .. })),
        "spawn failure must not produce an Exit frame; frames: {frames:?}"
    );
    // The daemon is still answering.
    daemon.send(&Request::Hello {
        id: 6,
        protocol: PROTOCOL_VERSION,
        version: "daemon-stdio-test".to_string(),
        capabilities: Capabilities::all(),
        auth_token: None,
    });
    match daemon.recv() {
        Response::Pong { id: 6, .. } => {}
        other => panic!("expected Pong after spawn failure, got {other:?}"),
    }
    assert!(daemon.finish().success());
}

#[test]
fn signalled_child_reports_128_plus_signo() {
    let mut daemon = Daemon::start();
    daemon.exec(7, "sh", &["-c", "kill -9 $$"], None, &[]);
    let frames = daemon.collect(7);
    // SIGKILL is 9: 128 + 9 = 137 per the documented wire mapping.
    assert_eq!(frames.last().unwrap(), &Response::Exit { id: 7, code: 137 });
    assert!(daemon.finish().success());
}

#[test]
fn id_can_be_reused_after_terminal_frame() {
    let mut daemon = Daemon::start();
    daemon.exec(8, "echo", &["first"], None, &[]);
    let first = daemon.collect(8);
    assert_eq!(stream_text(&first, 8, Stream::Stdout), "first\n");
    daemon.exec(8, "echo", &["second"], None, &[]);
    let second = daemon.collect(8);
    assert_eq!(stream_text(&second, 8, Stream::Stdout), "second\n");
    assert_eq!(second.last().unwrap(), &Response::Exit { id: 8, code: 0 });
    assert!(daemon.finish().success());
}

#[test]
fn concurrent_execs_stream_without_blocking_each_other() {
    let mut daemon = Daemon::start();
    daemon.exec(
        10,
        "sh",
        &["-c", "echo started; sleep 0.5; echo finished"],
        None,
        &[],
    );
    daemon.exec(11, "echo", &["fast"], None, &[]);

    let mut frames = Vec::new();
    let mut exit_order = Vec::new();
    while exit_order.len() < 2 {
        let frame = daemon.recv();
        if let Response::Exit { id, .. } = frame {
            exit_order.push(id);
        }
        frames.push(frame);
    }
    // The fast exec finished while the sleeper was still running: the daemon
    // never blocked on the first child.
    assert_eq!(exit_order, vec![11, 10]);
    assert_eq!(
        stream_text(&frames, 10, Stream::Stdout),
        "started\nfinished\n"
    );
    assert_eq!(stream_text(&frames, 11, Stream::Stdout), "fast\n");
    assert!(daemon.finish().success());
}

#[test]
fn cancel_aborts_exec_and_acks_under_its_own_id() {
    let mut daemon = Daemon::start();
    daemon.exec(20, "sleep", &["30"], None, &[]);
    daemon.send(&Request::Cancel { id: 21, target: 20 });

    let mut frames = Vec::new();
    loop {
        let frame = daemon.recv();
        let done = matches!(
            frame,
            Response::Error {
                id: 20,
                code: ErrorCode::Cancelled,
                ..
            }
        );
        frames.push(frame);
        if done {
            break;
        }
    }
    let ack_at = frames
        .iter()
        .position(|f| matches!(f, Response::Ack { id: 21 }))
        .unwrap_or_else(|| panic!("missing Ack for Cancel; frames: {frames:?}"));
    let cancelled_at = frames.len() - 1;
    assert!(
        ack_at < cancelled_at,
        "Ack should precede the terminated stream; frames: {frames:?}"
    );
    assert!(daemon.finish().success());
}

#[test]
fn stdin_payload_is_piped_then_closed() {
    let mut daemon = Daemon::start();
    daemon.send(&Request::Exec {
        id: 30,
        program: "cat".to_string(),
        args: vec![],
        cwd: None,
        env: vec![],
        stdin: Some("piped in\n".to_string()),
        timeout_ms: None,
    });
    // `cat` only exits once the daemon closes its stdin pipe.
    let frames = daemon.collect(30);
    assert_eq!(stream_text(&frames, 30, Stream::Stdout), "piped in\n");
    assert_eq!(frames.last().unwrap(), &Response::Exit { id: 30, code: 0 });
    assert!(daemon.finish().success());
}

#[test]
fn timeout_kills_child_and_reports_timeout_error() {
    let mut daemon = Daemon::start();
    daemon.send(&Request::Exec {
        id: 31,
        program: "sleep".to_string(),
        args: vec!["30".to_string()],
        cwd: None,
        env: vec![],
        stdin: None,
        timeout_ms: Some(200),
    });
    let frames = daemon.collect(31);
    match frames.last().unwrap() {
        Response::Error {
            id: 31,
            code: ErrorCode::Timeout,
            ..
        } => {}
        other => panic!("expected Timeout error, got {other:?}"),
    }
    // The daemon survives and serves the next exec.
    daemon.exec(32, "echo", &["after"], None, &[]);
    let frames = daemon.collect(32);
    assert_eq!(stream_text(&frames, 32, Stream::Stdout), "after\n");
    assert!(daemon.finish().success());
}

#[test]
fn large_stdout_streams_without_blocking_other_execs() {
    // Pin the multi-megabyte streaming path (issue #428): output far
    // larger than the 64-frame daemon queue and every pipe buffer
    // must stream frame-by-frame (never one giant frame, never a
    // deadlock), reassemble byte-exact, end with Exit 0, and not
    // stall a concurrent exec. A verbose Gradle build is the live
    // case this protects.
    const LINES: usize = 200_000;
    const LINE: &str = "kestrel-streaming-line\n"; // 23 bytes
    let mut daemon = Daemon::start();
    daemon.exec(
        40,
        "sh",
        &["-c", "yes kestrel-streaming-line | head -n 200000"],
        None,
        &[],
    );
    // A small exec issued while the large one is streaming.
    daemon.exec(41, "echo", &["fast"], None, &[]);
    let frames = daemon.collect(40);
    assert_eq!(
        frames.last().unwrap(),
        &Response::Exit { id: 40, code: 0 },
        "large exec must exit 0; frame count {}",
        frames.len()
    );
    let text = stream_text(&frames, 40, Stream::Stdout);
    assert_eq!(text.len(), LINE.len() * LINES);
    assert_eq!(text.matches('\n').count(), LINES);
    assert!(text.starts_with(LINE) && text.ends_with(LINE));
    // Streamed, not buffered into one frame: comfortably above the
    // daemon's 64-frame output queue capacity.
    let output_frames = frames
        .iter()
        .filter(|f| matches!(f, Response::Output { id: 40, .. }))
        .count();
    assert!(
        output_frames > 64,
        "expected chunked streaming, got {output_frames} frames"
    );
    // The concurrent echo completed during the stream, intact.
    assert!(frames
        .iter()
        .any(|f| matches!(f, Response::Exit { id: 41, code: 0 })));
    assert_eq!(stream_text(&frames, 41, Stream::Stdout), "fast\n");
    assert!(daemon.finish().success());
}

#[test]
fn graceful_shutdown_kills_children() {
    let mut daemon = Daemon::start();
    daemon.exec(12, "sleep", &["30"], None, &[]);
    // No terminal frame arrives while the child legitimately runs...
    assert!(
        daemon
            .responses
            .recv_timeout(Duration::from_millis(250))
            .is_err(),
        "sleep exec reported a terminal frame while still running"
    );
    // ...but closing stdin makes the daemon kill it and exit promptly
    // instead of waiting out the 30 seconds.
    let started = Instant::now();
    let status = daemon.finish();
    assert!(status.success(), "daemon exit status: {status}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "daemon took {:?} to exit after stdin EOF",
        started.elapsed()
    );
}
