//! End-to-end tests for probing language-server availability on
//! the daemon host before spawn (issue #300).
//!
//! The shell choreography under test: ask the registry what to
//! probe ([`ServerDefinition::probe_request`]), run that probe
//! invocation on the daemon host over the capability-gated
//! `Exec` channel, parse the collected stdout
//! ([`ServerDefinition::available_from_probe_output`]), and only
//! spawn when [`ServerDefinition::build_launch_with_availability`]
//! yields a plan. The daemon here is the real
//! `kestrel-remote --stdio` binary; the host's PATH is faked with
//! a `jdtls` / `pyright-langserver` script so availability is
//! fully controlled.
//!
//! 1. `probe_then_spawn_jdtls` — `jdtls` on the host PATH: the
//!    probe finds it, the plan selects it (with the `-data`
//!    workspace arg), and the spawned server answers
//!    `initialize`. A probe `Exec` sent before `Hello` is refused
//!    `Forbidden` (the #293 capability gate the probe relies on).
//! 2. `missing_jdtls_yields_no_launch` — no `jdtls` on PATH: the
//!    probe exits 0 with empty stdout and the availability plan
//!    is `None`, where the blind default would have spawned
//!    `jdtls` and failed opaquely.
//! 3. `probe_falls_back_to_pyright_on_host` — only
//!    `pyright-langserver` present: the plan selects the fallback
//!    candidate, not the preferred `basedpyright-langserver`.
//!
//! The daemon targets macOS/Linux hosts, so the file is `cfg(unix)`.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::Duration;

use kestrel_lsp::registry::ServerRegistry;
use kestrel_remote_proto::{
    decode, encode, Capabilities, EnvEntry, ErrorCode, Request, Response, Stream, PROTOCOL_VERSION,
};

const TIMEOUT: Duration = Duration::from_secs(15);

/// Minimal fake language server: answers `initialize`, exits on
/// the `exit` notification (or EOF). Ignores argv (`-data …`).
const FAKE_SERVER: &str = r#"#!/usr/bin/env python3
import json, sys

def read_msg():
    headers = {}
    line = sys.stdin.buffer.readline()
    if not line:
        return None
    while line not in (b"\r\n", b"\n", b""):
        stripped = line.strip()
        if b":" in stripped:
            key, value = stripped.split(b":", 1)
            headers[key.lower()] = value.strip()
        line = sys.stdin.buffer.readline()
        if not line:
            return None
    length = int(headers.get(b"content-length", b"0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body) if body else {}

def send(obj):
    payload = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(payload) + payload)
    sys.stdout.buffer.flush()

while True:
    message = read_msg()
    if message is None:
        break
    method = message.get("method")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": message.get("id"),
            "result": {
                "capabilities": {},
                "serverInfo": {"name": "fake-probe-server", "version": "1.0"},
            },
        })
    elif method == "exit":
        break
"#;

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "kestrel-lsp-probe-e2e-{tag}-{}-{nonce}",
        std::process::id()
    ))
}

/// Writes an executable fake server at `dir/<name>`.
fn write_fake_server(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, FAKE_SERVER).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A spawned `kestrel-remote --stdio` daemon whose PATH is the
/// fake bin directory plus the system bins (`sh`, `python3`).
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Response>,
}

impl Daemon {
    fn spawn(fake_bin: &Path) -> Self {
        let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .arg("--stdio")
            .env("PATH", path_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kestrel-remote");
        let mut stdout = child.stdout.take().expect("stdout piped");
        let (tx, responses) = channel();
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
            responses,
        }
    }

    fn send(&mut self, req: &Request) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&encode(req)).expect("write request");
        stdin.flush().expect("flush request");
    }

    fn hello(&mut self, id: u64, capabilities: Capabilities) {
        self.send(&Request::Hello {
            id,
            protocol: PROTOCOL_VERSION,
            version: "probe-e2e".to_string(),
            capabilities,
            auth_token: None,
        });
        match self.recv() {
            Response::Pong {
                id: seen,
                capabilities,
                ..
            } => {
                assert_eq!(seen, id);
                assert!(capabilities.exec, "exec must be negotiated");
            }
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    fn recv(&self) -> Response {
        self.responses
            .recv_timeout(TIMEOUT)
            .expect("timed out waiting for a daemon frame")
    }

    /// Collects frames for `id` until `done` accepts the frames
    /// seen so far; returns every frame collected for that id.
    fn collect_until(&self, id: u64, mut done: impl FnMut(&[Response]) -> bool) -> Vec<Response> {
        let mut frames = Vec::new();
        while !done(&frames) {
            match self.recv() {
                frame if frame.id() == id => frames.push(frame),
                _ => {}
            }
        }
        frames
    }

    /// Runs one `Exec` to its terminal frame; returns
    /// (stdout, exit code). Panics on a terminal `Error`.
    fn exec(&mut self, id: u64, program: &str, args: &[&str]) -> (String, Option<i32>) {
        self.send(&Request::Exec {
            id,
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: None,
            env: Vec::<EnvEntry>::new(),
            stdin: None,
            timeout_ms: None,
        });
        let mut stdout = String::new();
        let frames = self.collect_until(id, |frames| {
            frames
                .last()
                .is_some_and(|f| matches!(f, Response::Exit { .. } | Response::Error { .. }))
        });
        let mut code = None;
        for frame in &frames {
            match frame {
                Response::Output {
                    stream: Stream::Stdout,
                    data,
                    ..
                } => stdout.push_str(data),
                Response::Exit { code: c, .. } => code = Some(*c),
                Response::Error { message, .. } => panic!("exec {id} failed: {message}"),
                other => panic!("unexpected exec frame {other:?}"),
            }
        }
        (stdout, code)
    }

    fn shutdown(mut self) {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    assert!(std::time::Instant::now() < deadline, "daemon did not exit");
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("waiting on daemon: {err}"),
            }
        }
    }
}

fn lsp_frame(method_id: (&str, Option<u64>), params: serde_json::Value) -> String {
    let (method, id) = method_id;
    let mut value = serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params });
    if let Some(id) = id {
        value["id"] = serde_json::json!(id);
    }
    let body = value.to_string();
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

#[test]
fn probe_then_spawn_jdtls() {
    let base = temp_dir("jdtls");
    let fake_bin = base.join("bin");
    let root = base.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("build.gradle.kts"), "plugins {}\n").unwrap();
    write_fake_server(&fake_bin, "jdtls");

    let registry = ServerRegistry::builtin();
    let java = registry
        .for_path(Path::new("/ws/src/main/java/aoc/day01/Day01.java"))
        .unwrap();
    let request = java.probe_request(None).expect("jdtls probe request");
    assert_eq!(request.candidates, ["jdtls"]);
    let probe_program = request.program.clone().expect("probe runs a program");
    let probe_args: Vec<&str> = request.args.iter().map(String::as_str).collect();

    let mut daemon = Daemon::spawn(&fake_bin);

    // Sequencing with #293: a probe Exec before Hello (no
    // negotiated capabilities) is refused, never run.
    daemon.send(&Request::Exec {
        id: 90,
        program: probe_program.clone(),
        args: probe_args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        stdin: None,
        timeout_ms: None,
    });
    match daemon.recv() {
        Response::Error {
            id: 90,
            code: ErrorCode::Forbidden,
            ..
        } => {}
        other => panic!("pre-Hello probe exec must be Forbidden, got {other:?}"),
    }

    daemon.hello(
        1,
        Capabilities {
            exec: true,
            lsp: true,
            ..Default::default()
        },
    );

    // Probe round-trip over Exec, then the availability plan.
    let (stdout, code) = daemon.exec(10, &probe_program, &probe_args);
    assert_eq!(code, Some(0), "probe stdout: {stdout:?}");
    let available = java.available_from_probe_output(&stdout);
    assert_eq!(available, ["jdtls"]);
    let available_refs: Vec<&str> = available.iter().map(String::as_str).collect();
    let plan = java
        .build_launch_with_availability(None, Some(&root), &available_refs)
        .expect("jdtls probed available: plan must build");
    assert_eq!(plan.command, "jdtls");
    assert_eq!(plan.server_id, "jdtls");
    assert!(plan.args.windows(2).any(|w| {
        w[0] == "-data"
            && w[1]
                == root
                    .join(".gradle/jdtls-workspace")
                    .to_string_lossy()
                    .into_owned()
    }));

    // Spawn through the probed plan and answer initialize.
    daemon.send(&Request::LspSpawn {
        id: 7,
        program: plan.command.clone(),
        args: plan.args.clone(),
        cwd: Some(root.to_str().unwrap().to_string()),
        env: Vec::new(),
    });
    let frames = daemon.collect_until(7, |frames| {
        frames
            .first()
            .is_some_and(|f| matches!(f, Response::LspSpawned { id: 7 }))
    });
    assert!(matches!(
        frames.first(),
        Some(Response::LspSpawned { id: 7 })
    ));

    daemon.send(&Request::LspData {
        id: 7,
        data: lsp_frame(
            ("initialize", Some(1)),
            serde_json::json!({ "capabilities": {} }),
        ),
    });
    let mut text = String::new();
    while !text.contains("fake-probe-server") {
        match daemon.recv() {
            Response::LspData { id: 7, data } => text.push_str(&data),
            Response::LspData { .. } => {}
            other => panic!("unexpected frame while awaiting initialize: {other:?}"),
        }
    }

    daemon.send(&Request::LspData {
        id: 7,
        data: lsp_frame(("exit", None), serde_json::json!(null)),
    });
    daemon.send(&Request::LspClose { id: 7 });
    let frames = daemon.collect_until(7, |frames| frames.iter().any(|f| f.is_terminal()));
    assert_eq!(
        frames.iter().filter(|f| f.is_terminal()).count(),
        1,
        "frames: {frames:?}"
    );
    assert!(matches!(
        frames.last(),
        Some(Response::Exit { id: 7, code: 0 })
    ));

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn missing_jdtls_yields_no_launch() {
    let base = temp_dir("missing");
    let fake_bin = base.join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap(); // deliberately no jdtls
    let root = base.join("ws");
    std::fs::create_dir_all(&root).unwrap();

    let registry = ServerRegistry::builtin();
    let java = registry
        .for_path(Path::new("/ws/src/main/java/aoc/day01/Day01.java"))
        .unwrap();
    let request = java.probe_request(None).expect("probe request exists");
    let probe_program = request.program.clone().expect("probe runs a program");
    let probe_args: Vec<&str> = request.args.iter().map(String::as_str).collect();

    let mut daemon = Daemon::spawn(&fake_bin);
    daemon.hello(
        1,
        Capabilities {
            exec: true,
            lsp: true,
            ..Default::default()
        },
    );

    let (stdout, code) = daemon.exec(10, &probe_program, &probe_args);
    assert_eq!(code, Some(0), "probe script exits 0 even when absent");
    assert_eq!(stdout, "", "no available: markers without jdtls");
    let available = java.available_from_probe_output(&stdout);
    assert!(available.is_empty());
    // The fix: no plan, nothing spawned. The blind default still
    // returns a jdtls plan — that is the opaque failure #300 is
    // about, kept visible here as the contrast.
    assert!(java
        .build_launch_with_availability(
            None,
            Some(&root),
            &available.iter().map(String::as_str).collect::<Vec<_>>()
        )
        .is_none());
    assert_eq!(
        java.build_launch(None, Some(&root)).unwrap().command,
        "jdtls"
    );

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn probe_falls_back_to_pyright_on_host() {
    let base = temp_dir("pyright");
    let fake_bin = base.join("bin");
    write_fake_server(&fake_bin, "pyright-langserver"); // no basedpyright

    let registry = ServerRegistry::builtin();
    let python = registry.for_path(Path::new("/app/app/mod.py")).unwrap();
    let request = python.probe_request(None).expect("python probe request");
    assert_eq!(
        request.candidates,
        ["basedpyright-langserver", "pyright-langserver"]
    );
    let probe_program = request.program.clone().expect("probe runs a program");
    let probe_args: Vec<&str> = request.args.iter().map(String::as_str).collect();

    let mut daemon = Daemon::spawn(&fake_bin);
    daemon.hello(
        1,
        Capabilities {
            exec: true,
            ..Default::default()
        },
    );

    let (stdout, code) = daemon.exec(10, &probe_program, &probe_args);
    assert_eq!(code, Some(0), "probe stdout: {stdout:?}");
    let available = python.available_from_probe_output(&stdout);
    assert_eq!(available, ["pyright-langserver"]);
    let available_refs: Vec<&str> = available.iter().map(String::as_str).collect();
    let plan = python
        .build_launch_with_availability(None, None, &available_refs)
        .expect("fallback probed available: plan must build");
    assert_eq!(plan.command, "pyright-langserver");
    assert_eq!(plan.args, ["--stdio"]);

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&base);
}
