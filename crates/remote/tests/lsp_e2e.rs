//! End-to-end tests for remote language servers (issue #42):
//!
//! 1. `lsp_client_over_daemon_manager` — a real [`LspClient`] talking
//!    through [`RemoteLspTransport`] to the daemon's [`LspManager`]
//!    bridge and finally to a fake LSP server *process* (python3,
//!    speaking real LSP framing). The client keeps its own URI view;
//!    the server must observe remote-host URIs, and everything it sends
//!    back (diagnostics, hover result URIs) must arrive translated.
//! 2. `lsp_over_daemon_stdio_binary` — the same session driven over the
//!    real `kestrel-remote --stdio` binary's framed protocol, proving
//!    the binary routes `LspSpawn`/`LspData`/`LspClose` to the manager.
//!
//! The daemon targets macOS/Linux hosts, so the file is `cfg(unix)`.

#![cfg(unix)]

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, sync_channel, Receiver};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_lsp::remote::{
    RemoteLspChannel, RemoteLspOptions, RemoteLspTransport, RemoteTransportError, UriMapping,
};
use kestrel_lsp::{
    default_client_capabilities, initialize_params, LspClient, LspError, LspHandler, Notification,
    ServerRequest,
};
use kestrel_remote::client::FrameStream;
use kestrel_remote::lsp::LspManager;
use kestrel_remote_proto::{encode, Capabilities, EnvEntry, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as TokioMutex};

const TIMEOUT: Duration = Duration::from_secs(15);

/// The same minimal fake LSP server as `kestrel-remote`'s unit tests:
/// real framing, `initialize` result, diagnostics on `didOpen`, and a
/// hover result echoing the URIs/env/cwd it actually observed.
const FAKE_LSP_SERVER: &str = r#"#!/usr/bin/env python3
import json, os, sys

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

root_uri = None
open_uri = None
while True:
    message = read_msg()
    if message is None:
        break
    method = message.get("method")
    msg_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        root_uri = params.get("rootUri")
        folders = params.get("workspaceFolders") or []
        if folders:
            root_uri = folders[0].get("uri")
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "capabilities": {"textDocumentSync": 1, "hoverProvider": True},
                "serverInfo": {"name": "fake-lsp", "version": "1.0"},
            },
        })
    elif method == "textDocument/didOpen":
        open_uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": open_uri,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 0},
                              "end": {"line": 0, "character": 1}},
                    "severity": 1,
                    "message": "fake diagnostic",
                }],
            },
        })
    elif method == "textDocument/hover":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "contents": {"kind": "plaintext", "value": "fake hover"},
                "rootUri": root_uri,
                "openUri": open_uri,
                "envMark": os.environ.get("KESTREL_LSP_MARK"),
                "cwd": os.getcwd(),
            },
        })
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": msg_id, "result": None})
    elif method == "exit":
        break
"#;

fn write_fake_server(dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("fake-lsp-server.py");
    std::fs::write(&path, FAKE_LSP_SERVER).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().to_string()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "kestrel-lsp-e2e-{tag}-{}-{nonce}",
        std::process::id()
    ))
}

#[derive(Default)]
struct RecordingHandler {
    notifications: StdMutex<Vec<Notification>>,
}

impl LspHandler for RecordingHandler {
    fn on_notification(&self, notification: &Notification) {
        self.notifications
            .lock()
            .unwrap()
            .push(notification.clone());
    }

    fn on_server_request(&self, request: &ServerRequest) -> Result<Option<Value>, LspError> {
        match request.method.as_str() {
            "window/workDoneProgress/create" => Ok(Some(Value::Null)),
            _ => Err(kestrel_lsp::rpc_method_not_found(request.method.clone())),
        }
    }
}

/// Bridges the daemon manager's synchronous response channel onto the
/// async [`RemoteLspChannel`] seam: requests go straight to
/// `LspManager::handle`, responses are forwarded by a thread onto an
/// async mpsc. (Production wiring demultiplexes a `DaemonChannel` the
/// same way, per session id.)
struct ManagerChannel {
    manager: Arc<LspManager>,
    resp_rx: TokioMutex<mpsc::UnboundedReceiver<Response>>,
}

impl RemoteLspChannel for ManagerChannel {
    async fn send_request(&self, req: Request) -> Result<(), RemoteTransportError> {
        self.manager.handle(&req);
        Ok(())
    }

    async fn next_response(&self) -> Result<Option<Response>, RemoteTransportError> {
        Ok(self.resp_rx.lock().await.recv().await)
    }
}

fn manager_channel() -> (ManagerChannel, Arc<LspManager>) {
    let (sync_tx, sync_rx) = sync_channel::<Response>(64);
    let manager = Arc::new(LspManager::new(sync_tx));
    let (resp_tx, resp_rx) = mpsc::unbounded_channel::<Response>();
    thread::spawn(move || {
        while let Ok(resp) = sync_rx.recv() {
            if resp_tx.send(resp).is_err() {
                break;
            }
        }
    });
    (
        ManagerChannel {
            manager: Arc::clone(&manager),
            resp_rx: TokioMutex::new(resp_rx),
        },
        manager,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lsp_client_over_daemon_manager() {
    let dir = temp_dir("client");
    let program = write_fake_server(&dir);
    let remote_uri = format!("file://{}", dir.display());
    let client_uri_open = "file:///client/ws/src/main.rs".to_string();

    let (channel, manager) = manager_channel();
    let mapping = UriMapping::new("file:///client/ws", &remote_uri);
    let transport = RemoteLspTransport::connect(
        channel,
        42,
        RemoteLspOptions::new(program)
            .cwd(dir.to_str().unwrap())
            .env(vec![EnvEntry {
                key: "KESTREL_LSP_MARK".to_string(),
                value: "e2e-mark".to_string(),
            }])
            .uri_mapping(mapping),
    )
    .await
    .expect("connect to daemon-managed fake server");
    assert_eq!(manager.running_count(), 1);

    let handler = Arc::new(RecordingHandler::default());
    let (reader, writer) = tokio::io::split(transport);
    let client = LspClient::new(reader, writer, handler.clone());

    // initialize: the client offers its own root view…
    let result = tokio::time::timeout(
        TIMEOUT,
        client.initialize(
            initialize_params(
                Some(vec![lsp_types::WorkspaceFolder {
                    uri: "file:///client/ws".parse().unwrap(),
                    name: "ws".to_string(),
                }]),
                default_client_capabilities(),
            ),
            Duration::from_secs(10),
        ),
    )
    .await
    .expect("initialize timed out")
    .unwrap();
    assert_eq!(result.server_info.unwrap().name, "fake-lsp");

    client
        .did_open(&client_uri_open, "rust", 1, "fn main() {}\n".to_string())
        .await
        .unwrap();

    // Diagnostics arrive in the client view (the server published the
    // remote URI it was given).
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let found = handler
            .notifications
            .lock()
            .unwrap()
            .iter()
            .find(|n| n.method == "textDocument/publishDiagnostics")
            .cloned();
        if let Some(diag) = found {
            assert_eq!(diag.params["uri"], client_uri_open);
            break;
        }
        assert!(Instant::now() < deadline, "no diagnostics notification");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Hover: the server echoes the remote root/open URIs it observed;
    // the client must see its own view again, plus the env/cwd that
    // were launched with the process on the host.
    let hover = tokio::time::timeout(
        TIMEOUT,
        client.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": client_uri_open },
                "position": { "line": 0, "character": 0 },
            }),
            Duration::from_secs(10),
        ),
    )
    .await
    .expect("hover timed out")
    .unwrap();
    assert_eq!(hover["rootUri"], "file:///client/ws");
    assert_eq!(hover["openUri"], client_uri_open);
    assert_eq!(hover["envMark"], "e2e-mark");
    // `getcwd()` resolves symlinks (macOS reports /private/var/…), so
    // compare against the canonicalized directory.
    assert_eq!(
        hover["cwd"].as_str().unwrap(),
        std::fs::canonicalize(&dir).unwrap().to_str().unwrap()
    );

    // Clean LSP shutdown, then transport teardown (LspClose) — the
    // daemon session must drain to zero running sessions.
    client.shutdown(Duration::from_secs(5)).await.unwrap();
    client.close().await;
    drop(client);
    let deadline = Instant::now() + TIMEOUT;
    while manager.running_count() != 0 {
        assert!(Instant::now() < deadline, "daemon session never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A spawned `kestrel-remote --stdio` daemon plus a reader thread
/// decoding its stdout frames (mirrors `daemon_stdio_pty.rs`).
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
            let mut stream = FrameStream::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        stream.push(&chunk[..n]);
                        loop {
                            match stream.next_message::<Response>() {
                                Ok(Some(resp)) => {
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

    /// Collects `LspData` text and messages for session `id` until
    /// `done` accepts the collected frames.
    fn collect_until(
        &self,
        id: u64,
        mut done: impl FnMut(&[Response], &str) -> bool,
    ) -> (Vec<Response>, String) {
        let mut frames = Vec::new();
        let mut text = String::new();
        let deadline = Instant::now() + TIMEOUT;
        while !done(&frames, &text) {
            assert!(Instant::now() < deadline, "timed out; frames={frames:?}");
            match self.frames.recv_timeout(deadline - Instant::now()) {
                Ok(frame) if frame.id() == id => {
                    if let Response::LspData { data, .. } = &frame {
                        text.push_str(data);
                    }
                    frames.push(frame);
                }
                Ok(_) => {}
                Err(err) => panic!("waiting for session {id}: {err}; frames={frames:?}"),
            }
        }
        (frames, text)
    }

    fn shutdown(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    assert!(Instant::now() < deadline, "daemon did not exit");
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("waiting on daemon: {err}"),
            }
        }
    }
}

fn lsp_frame(value: &Value) -> String {
    let body = value.to_string();
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

#[test]
fn lsp_over_daemon_stdio_binary() {
    let dir = temp_dir("stdio");
    let program = write_fake_server(&dir);
    let mut daemon = Daemon::spawn();

    daemon.send(&Request::Hello {
        id: 1,
        protocol: PROTOCOL_VERSION,
        version: "e2e".to_string(),
        capabilities: Capabilities {
            lsp: true,
            ..Default::default()
        },
        auth_token: None,
    });
    match daemon.next() {
        Response::Pong {
            id: 1,
            capabilities,
            ..
        } => assert!(capabilities.lsp, "daemon must negotiate the lsp capability"),
        other => panic!("expected Pong, got {other:?}"),
    }

    daemon.send(&Request::LspSpawn {
        id: 7,
        program,
        args: vec![],
        cwd: Some(dir.to_str().unwrap().to_string()),
        env: vec![],
    });
    let (frames, _) = daemon.collect_until(7, |frames, _| {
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
        data: lsp_frame(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": null, "capabilities": {} },
        })),
    });
    let (_, text) = daemon.collect_until(7, |_, text| text.contains("fake-lsp"));
    assert!(
        text.contains("hoverProvider"),
        "initialize result: {text:?}"
    );

    // exit notification + LspClose: the fake server exits 0 itself and
    // the stream ends with exactly one Exit for the session.
    daemon.send(&Request::LspData {
        id: 7,
        data: lsp_frame(&json!({ "jsonrpc": "2.0", "method": "exit" })),
    });
    daemon.send(&Request::LspClose { id: 7 });
    let (frames, _) = daemon.collect_until(7, |frames, _| frames.iter().any(|f| f.is_terminal()));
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
    let _ = std::fs::remove_dir_all(&dir);
}
