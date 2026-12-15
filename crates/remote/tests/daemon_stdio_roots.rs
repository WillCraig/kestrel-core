//! Behaviour tests for `kestrel-remote --stdio --root <dir>...`
//! (issue #102): drive the real daemon binary over pipes with framed
//! protocol-v1 requests and assert that Exec/PtyOpen cwds and Fs paths
//! outside the configured roots are refused with `Forbidden` while
//! paths inside (or relative to the first root) run — plus the
//! startup diagnostics for bad flags and bad roots.
//!
//! The test programs (`echo`, `sh`) are Unix fixtures; CI runs on
//! ubuntu-latest and macos-latest.

#![cfg(unix)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_remote_proto::{
    decode, encode, Capabilities, ErrorCode, Request, Response, Stream, PROTOCOL_VERSION,
};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A running daemon binary with framed-response and stderr readers.
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Response>,
    stderr: Arc<Mutex<String>>,
}

impl Daemon {
    fn start(args: &[String]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .arg("--stdio")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
        let mut stderr_pipe = child.stderr.take().expect("stderr piped");
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr_pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stderr_sink
                        .lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&buf[..n])),
                }
            }
        });
        let mut daemon = Self {
            stdin: child.stdin.take(),
            child,
            responses: rx,
            stderr,
        };
        daemon.send(&Request::Hello {
            id: 0,
            protocol: PROTOCOL_VERSION,
            version: "daemon-roots-test".to_string(),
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

    fn exec(&mut self, id: u64, program: &str, args: &[&str], cwd: Option<&str>) {
        self.send(&Request::Exec {
            id,
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: vec![],
            stdin: None,
            timeout_ms: None,
        });
    }

    fn recv(&self) -> Response {
        self.responses
            .recv_timeout(TIMEOUT)
            .expect("timed out waiting for a daemon frame")
    }

    /// Collects frames for `id` until its terminal frame (protocol
    /// terminality: `Exit`/`Error`, but also unary results like
    /// `FsReadResult`).
    fn collect(&self, id: u64) -> Vec<Response> {
        let mut frames = Vec::new();
        loop {
            let frame = self.recv();
            let terminal = frame.id() == id && frame.is_terminal();
            frames.push(frame);
            if terminal {
                return frames;
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Polls stderr until `needle` appears (the reader thread races the
    /// handshake under load, so a single read can miss the startup line).
    fn wait_stderr(&self, needle: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if self.stderr_text().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "stderr never contained {needle:?}; got {:?}",
                self.stderr_text()
            );
            thread::sleep(Duration::from_millis(10));
        }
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

fn unique_temp_dir(label: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "kestrel-daemon-roots-{label}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `base/{proj,shared}` are the roots; `base/outside` must be refused.
fn fixture(label: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let base = unique_temp_dir(label);
    let proj = base.join("proj");
    let shared = base.join("shared");
    let outside = base.join("outside");
    for dir in [&proj, &shared, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::create_dir_all(proj.join("sub")).unwrap();
    (base, proj, shared, outside)
}

fn root_args(roots: &[&PathBuf]) -> Vec<String> {
    let mut args = Vec::new();
    for root in roots {
        args.push("--root".to_string());
        args.push(root.to_str().unwrap().to_string());
    }
    args
}

#[test]
fn exec_cwd_outside_roots_is_forbidden_inside_and_relative_run() {
    let (base, proj, shared, outside) = fixture("exec");
    let mut daemon = Daemon::start(&root_args(&[&proj, &shared]));
    daemon.wait_stderr("serving (roots:");

    // Outside absolute cwd: terminal Forbidden, nothing spawned (the
    // marker proves the shell never ran), daemon keeps serving.
    let marker = outside.join("marker");
    daemon.exec(
        1,
        "sh",
        &["-c", "touch marker"],
        Some(outside.to_str().unwrap()),
    );
    let frames = daemon.collect(1);
    assert!(
        matches!(
            frames.last().unwrap(),
            Response::Error { id: 1, code: ErrorCode::Forbidden, message } if message.contains("outside the daemon roots")
        ),
        "frames: {frames:?}"
    );
    assert_eq!(
        frames.len(),
        1,
        "forbidden exec must not stream: {frames:?}"
    );
    assert!(!marker.exists(), "forbidden exec must not spawn");

    // Escaping relative cwd is refused too.
    daemon.exec(2, "echo", &["no"], Some("../outside"));
    let frames = daemon.collect(2);
    assert!(matches!(
        frames.last().unwrap(),
        Response::Error {
            id: 2,
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // Inside the second root (absolute): runs.
    daemon.exec(3, "echo", &["in-shared"], Some(shared.to_str().unwrap()));
    let frames = daemon.collect(3);
    assert_eq!(stream_text(&frames, 3, Stream::Stdout), "in-shared\n");
    assert_eq!(frames.last().unwrap(), &Response::Exit { id: 3, code: 0 });

    // Relative cwd resolves against the first root.
    daemon.exec(4, "sh", &["-c", "pwd"], Some("sub"));
    let frames = daemon.collect(4);
    let pwd = stream_text(&frames, 4, Stream::Stdout);
    assert!(pwd.trim_end().ends_with("sub"), "pwd was {pwd:?}");
    assert!(pwd.contains("proj"), "pwd was {pwd:?}");

    // Missing cwd means the first root.
    daemon.exec(5, "sh", &["-c", "pwd"], None);
    let frames = daemon.collect(5);
    let pwd = stream_text(&frames, 5, Stream::Stdout);
    assert!(pwd.trim_end().ends_with("proj"), "pwd was {pwd:?}");

    assert!(daemon.finish().success());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn fs_paths_outside_roots_are_forbidden_inside_pass_the_gate() {
    let (base, proj, _shared, _outside) = fixture("fs");
    let mut daemon = Daemon::start(&root_args(&[&proj]));

    daemon.send(&Request::FsRead {
        id: 10,
        path: "/etc/passwd".to_string(),
        offset: None,
        max_bytes: None,
    });
    let frames = daemon.collect(10);
    assert!(matches!(
        frames.last().unwrap(),
        Response::Error {
            id: 10,
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    daemon.send(&Request::FsRead {
        id: 11,
        path: "../outside/secret.txt".to_string(),
        offset: None,
        max_bytes: None,
    });
    let frames = daemon.collect(11);
    assert!(matches!(
        frames.last().unwrap(),
        Response::Error {
            id: 11,
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // Inside the root the gate passes and DaemonFs (#49) serves the
    // read — relative to the first root, like every other path kind.
    std::fs::write(proj.join("notes.txt"), "from-inside\n").unwrap();
    daemon.send(&Request::FsRead {
        id: 12,
        path: "notes.txt".to_string(),
        offset: None,
        max_bytes: None,
    });
    let frames = daemon.collect(12);
    assert!(
        matches!(
            frames.last().unwrap(),
            Response::FsReadResult { id: 12, data, eof: true, .. } if data == "from-inside\n"
        ),
        "frames: {frames:?}"
    );

    assert!(daemon.finish().success());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn pty_cwd_outside_roots_is_forbidden() {
    let (base, proj, _shared, outside) = fixture("pty");
    let mut daemon = Daemon::start(&root_args(&[&proj]));

    daemon.send(&Request::PtyOpen {
        id: 20,
        command: Some("/bin/sh".to_string()),
        args: vec![],
        cwd: Some(outside.to_str().unwrap().to_string()),
        env: vec![],
        cols: 80,
        rows: 24,
    });
    let frames = daemon.collect(20);
    assert!(
        matches!(
            frames.last().unwrap(),
            Response::Error {
                id: 20,
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "frames: {frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f, Response::PtyOpened { .. })),
        "forbidden PTY must not open: {frames:?}"
    );
    assert!(daemon.finish().success());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn lsp_cwd_outside_roots_is_forbidden_before_spawn() {
    let (base, proj, _shared, outside) = fixture("lsp");
    let mut daemon = Daemon::start(&root_args(&[&proj]));

    daemon.send(&Request::LspSpawn {
        id: 30,
        program: "/bin/sh".to_string(),
        args: vec![],
        cwd: Some(outside.to_str().unwrap().to_string()),
        env: vec![],
    });
    let frames = daemon.collect(30);
    assert!(
        matches!(
            frames.last().unwrap(),
            Response::Error {
                id: 30,
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "frames: {frames:?}"
    );
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f, Response::LspSpawned { .. })),
        "forbidden LSP spawn must not start: {frames:?}"
    );
    assert!(daemon.finish().success());
    let _ = std::fs::remove_dir_all(&base);
}

/// Runs the binary to completion (for --help/--version/startup errors).
fn run_cli(args: &[&str]) -> (ExitStatus, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run kestrel-remote");
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn help_and_version_exit_zero() {
    let (status, stdout, _) = run_cli(&["--help"]);
    assert!(status.success(), "status: {status}");
    assert!(stdout.contains("--root <dir>"), "help was:\n{stdout}");
    assert!(stdout.contains("--version"), "help was:\n{stdout}");

    let (status, stdout, _) = run_cli(&["--version"]);
    assert!(status.success(), "status: {status}");
    assert!(
        stdout.starts_with("kestrel-remote "),
        "version output was {stdout:?}"
    );
}

#[test]
fn bad_flags_and_bad_roots_exit_two_with_stderr_diagnostics() {
    let (status, _, stderr) = run_cli(&[]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("usage:"), "stderr: {stderr}");

    let (status, _, stderr) = run_cli(&["--bogus"]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("unknown flag"), "stderr: {stderr}");

    let (status, _, stderr) = run_cli(&["--stdio", "--root"]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("missing value for --root"),
        "stderr: {stderr}"
    );

    let missing = "/definitely/not/a/kestrel-root";
    let (status, _, stderr) = run_cli(&["--stdio", "--root", missing]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains(missing), "stderr: {stderr}");
    assert!(stderr.contains("no such directory"), "stderr: {stderr}");

    let (base, proj, _shared, _outside) = fixture("startup");
    let file = proj.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let file_arg = file.to_str().unwrap().to_string();
    let (status, _, stderr) = run_cli(&["--stdio", "--root", &file_arg]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("not a directory"), "stderr: {stderr}");

    let proj_arg = proj.to_str().unwrap().to_string();
    let (status, _, stderr) = run_cli(&["--root", &proj_arg]);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("--root requires --stdio"),
        "stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&base);
}
