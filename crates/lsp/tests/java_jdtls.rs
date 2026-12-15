//! End-to-end Java (jdtls) journey tests against a fake LSP server
//! (issue #258).
//!
//! Two shapes of the same Gradle Advent of Code session:
//!
//! 1. `java_journey_over_local_transport` — registry plan for a
//!    multi-module Gradle layout → `initialize` with the plan's
//!    params → server-initiated `workspace/configuration` answered
//!    by the bundled `SessionHandler` → `didOpen` a `.java` file →
//!    pushed diagnostics land in `DiagnosticsStore` → completion
//!    after `.` (trigger, `isIncomplete` refresh, lazy resolve) →
//!    hover and go-to-definition through `NavigationService`.
//! 2. `java_journey_over_remote_transport` — the same plan spawned
//!    through `RemoteLspTransport` over an in-memory fake daemon
//!    channel, asserting the `LspSpawn` the daemon receives
//!    (program `jdtls`, `-data` arg, cwd = Gradle root) and that
//!    client-view URIs are translated to remote URIs outbound and
//!    back inbound (diagnostics, hover echo).
//!
//! The fake server speaks the subset of jdtls-shaped traffic the
//! client depends on; no Java or network is involved.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use kestrel_buffer::Buffer;
use kestrel_lsp::remote::RemoteLspChannel;
use kestrel_lsp::transport::FrameDecoder;
use kestrel_lsp::{
    default_client_capabilities, encode_bytes, CompletionSession, CompletionTrigger, HoverInfo,
    LaunchPlan, LspClient, LspTransport, NavigationService, QueryOutcome, RemoteLspOptions,
    RemoteLspTransport, ServerRegistry, SessionHandler, TriggerPolicy, UriMapping,
};
use kestrel_remote_proto::{Request, Response};
use serde_json::{json, Value};
use tokio::io::{duplex, split, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Mutex as TokioMutex};

const JAVA_SRC: &str =
    "package aoc.day01;\n\npublic class Day01 {\n    int solve() {\n        return 42\n    }\n}\n";
const CLIENT_URI: &str = "file:///client/ws/sub/src/main/java/aoc/day01/Day01.java";
const REMOTE_URI: &str = "file:///remote/ws/sub/src/main/java/aoc/day01/Day01.java";
const TIMEOUT: Duration = Duration::from_secs(10);

fn pos(line: u32, character: u32) -> lsp_types::Position {
    lsp_types::Position { line, character }
}

/// The Gradle multi-module layout: settings at the root, build file
/// in the subproject, source below it. Tiered root detection (#256)
/// must root the plan at `/ws` (settings) — here expressed in the
/// remote test's `/remote/ws` equivalent.
fn gradle_plan() -> LaunchPlan {
    let present: HashSet<PathBuf> = ["/ws/settings.gradle.kts", "/ws/sub/build.gradle.kts"]
        .iter()
        .map(PathBuf::from)
        .collect();
    let registry = ServerRegistry::builtin();
    let settings = kestrel_settings::Settings::default();
    registry
        .launch_for_path(
            Path::new("/ws/sub/src/main/java/aoc/day01/Day01.java"),
            &settings,
            &|p: &Path| present.contains(p),
        )
        .expect("java launch plan")
}

fn jdtls_capabilities() -> Value {
    json!({
        "positionEncoding": "utf-16",
        "textDocumentSync": { "openClose": true, "change": 2, "save": { "includeText": true } },
        "completionProvider": { "triggerCharacters": ["."], "resolveProvider": true },
        "hoverProvider": true,
        "definitionProvider": true,
        "signatureHelpProvider": { "triggerCharacters": ["("] },
        "documentSymbolProvider": true,
    })
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if check() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// Local transport journey
// ---------------------------------------------------------------------------

type ServerTransport =
    LspTransport<ReadHalf<tokio::io::DuplexStream>, WriteHalf<tokio::io::DuplexStream>>;

async fn reply_to(server: &mut ServerTransport, id: Value, result: Value) {
    let _ = server
        .send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        .await;
}

/// Fake jdtls: records every message; answers requests in jdtls
/// shapes; on `initialized` it asks `workspace/configuration` (the
/// reply must come back through the client's `SessionHandler`); on
/// `didOpen` it pushes one error diagnostic on the `42`.
async fn fake_jdtls_local(
    mut server: ServerTransport,
    seen: Arc<StdMutex<Vec<Value>>>,
    replies: Arc<StdMutex<Vec<Value>>>,
) {
    let mut sent_config_request = false;
    loop {
        let msg = match server.recv().await {
            Ok(Some(m)) => m,
            Ok(None) | Err(_) => break,
        };
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let has_id = msg.get("id").is_some();
        if method.is_empty() && has_id {
            // A response to one of our server-initiated requests.
            replies.lock().unwrap().push(msg.clone());
            continue;
        }
        seen.lock().unwrap().push(msg.clone());
        let id = msg["id"].clone();
        match method.as_str() {
            "initialize" => {
                reply_to(
                    &mut server,
                    id,
                    json!({
                        "capabilities": jdtls_capabilities(),
                        "serverInfo": { "name": "fake-jdtls", "version": "1.0" },
                    }),
                )
                .await;
            }
            "initialized" => {
                if !sent_config_request {
                    sent_config_request = true;
                    let _ = server
                        .send(&json!({
                            "jsonrpc": "2.0",
                            "id": "cfg-1",
                            "method": "workspace/configuration",
                            "params": { "items": [{ "section": "java" }] },
                        }))
                        .await;
                }
            }
            "textDocument/didOpen" => {
                let _ = server
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": msg["params"]["textDocument"]["uri"],
                            "version": 1,
                            "diagnostics": [{
                                "range": {
                                    "start": { "line": 4, "character": 15 },
                                    "end": { "line": 4, "character": 17 },
                                },
                                "severity": 1,
                                "source": "jdtls",
                                "message": "';' expected",
                            }],
                        },
                    }))
                    .await;
            }
            "textDocument/completion" => {
                let kind = msg["params"]["context"]["triggerKind"]
                    .as_i64()
                    .unwrap_or(0);
                if kind == 3 {
                    reply_to(
                        &mut server,
                        id.clone(),
                        json!({ "isIncomplete": false, "items": [
                            { "label": "solve", "kind": 2 },
                            { "label": "solveFast", "kind": 2 },
                        ] }),
                    )
                    .await;
                } else {
                    reply_to(
                        &mut server,
                        id.clone(),
                        json!({ "isIncomplete": true, "items": [
                            { "label": "solve", "kind": 2 },
                            { "label": "solveAll", "kind": 2 },
                            { "label": "solveXyz", "kind": 2 },
                        ] }),
                    )
                    .await;
                }
            }
            "completionItem/resolve" => {
                reply_to(
                    &mut server,
                    id.clone(),
                    json!({
                        "label": msg["params"]["label"],
                        "detail": "int solveFast()",
                        "documentation": { "kind": "markdown", "value": "Resolves the day." },
                    }),
                )
                .await;
            }
            "textDocument/hover" => {
                reply_to(
                    &mut server,
                    id.clone(),
                    json!({
                        "contents": { "kind": "markdown", "value": "```java\nint solve()\n```\n\nReturns the answer." },
                        "range": {
                            "start": { "line": 3, "character": 8 },
                            "end": { "line": 3, "character": 13 },
                        },
                    }),
                )
                .await;
            }
            "textDocument/definition" => {
                reply_to(
                    &mut server,
                    id.clone(),
                    json!([{
                        "originSelectionRange": {
                            "start": { "line": 3, "character": 8 },
                            "end": { "line": 3, "character": 13 },
                        },
                        "targetUri": msg["params"]["textDocument"]["uri"],
                        "targetRange": {
                            "start": { "line": 2, "character": 0 },
                            "end": { "line": 6, "character": 1 },
                        },
                        "targetSelectionRange": {
                            "start": { "line": 3, "character": 8 },
                            "end": { "line": 3, "character": 13 },
                        },
                    }]),
                )
                .await;
            }
            "textDocument/signatureHelp" => {
                reply_to(
                    &mut server,
                    id.clone(),
                    json!({
                        "signatures": [{ "label": "solve()", "parameters": [] }],
                        "activeSignature": 0,
                        "activeParameter": 0,
                    }),
                )
                .await;
            }
            "shutdown" => reply_to(&mut server, id, Value::Null).await,
            "exit" => break,
            _ => {
                if has_id {
                    reply_to(&mut server, id, Value::Null).await;
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_journey_over_local_transport() {
    let plan = gradle_plan();
    assert_eq!(plan.command, "jdtls");
    assert_eq!(plan.root_path.as_deref(), Some(Path::new("/ws")));
    assert_eq!(plan.args, ["-data", "/ws/.gradle/jdtls-workspace"]);
    assert_eq!(plan.language_ids, ["java"]);

    let (client_side, server_side) = duplex(64 * 1024);
    let (cr, cw) = split(client_side);
    let (sr, sw) = split(server_side);
    let seen = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let replies = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let server_task = {
        let (seen, replies) = (Arc::clone(&seen), Arc::clone(&replies));
        tokio::spawn(fake_jdtls_local(LspTransport::new(sr, sw), seen, replies))
    };

    let buffers: Arc<kestrel_lsp::BufferProvider> = Arc::new(|_| Some(Buffer::from_text(JAVA_SRC)));
    let handler = Arc::new(SessionHandler::from_plan(&plan, buffers));
    let client = LspClient::new(cr, cw, handler.clone());
    let result = tokio::time::timeout(
        TIMEOUT,
        client.initialize(
            plan.initialize_params(default_client_capabilities()),
            TIMEOUT,
        ),
    )
    .await
    .expect("initialize timed out")
    .unwrap();
    assert_eq!(result.server_info.unwrap().name, "fake-jdtls");

    // The server saw the Gradle settings root as the workspace and
    // no initializationOptions (jdtls takes none).
    {
        let log = seen.lock().unwrap();
        let init = log
            .iter()
            .find(|m| m["method"] == "initialize")
            .expect("initialize recorded");
        assert_eq!(init["params"]["rootUri"], "file:///ws", "{init}");
        assert_eq!(
            init["params"]["workspaceFolders"][0]["uri"], "file:///ws",
            "{init}"
        );
        assert!(
            init["params"]
                .get("initializationOptions")
                .is_none_or(Value::is_null),
            "{init}"
        );
    }

    // workspace/configuration answered from the plan's java section.
    let replies2 = Arc::clone(&replies);
    wait_until("configuration reply", || {
        replies2.lock().unwrap().iter().any(|m| m["id"] == "cfg-1")
    })
    .await;
    {
        let log = replies.lock().unwrap();
        let cfg = log.iter().find(|m| m["id"] == "cfg-1").unwrap();
        assert_eq!(
            cfg["result"][0]["configuration"]["updateBuildConfiguration"], "automatic",
            "{cfg}"
        );
        assert_eq!(cfg["result"][0]["format"]["enabled"], true, "{cfg}");
    }

    // didOpen → diagnostics anchored in the store.
    let uri = "file:///ws/sub/src/main/java/aoc/day01/Day01.java";
    client
        .did_open(uri, "java", 1, JAVA_SRC.to_string())
        .await
        .unwrap();
    let store = handler.diagnostics();
    wait_until("diagnostics stored", || {
        store.lock().unwrap().stored(uri).len() == 1
    })
    .await;
    {
        let buffer = Buffer::from_text(JAVA_SRC);
        let guard = store.lock().unwrap();
        let resolved = guard.document(uri, &buffer);
        assert_eq!(resolved.len(), 1);
        assert_eq!(&buffer.text()[resolved[0].range.clone()], "42");
        assert_eq!(guard.counts_for(uri).errors, 1);
    }
    {
        let log = seen.lock().unwrap();
        let open = log
            .iter()
            .find(|m| m["method"] == "textDocument/didOpen")
            .expect("didOpen recorded");
        assert_eq!(open["params"]["textDocument"]["languageId"], "java");
        assert_eq!(open["params"]["textDocument"]["uri"], uri);
    }

    // Completion after '.': trigger kind 2, incomplete list, then a
    // kind-3 refresh on further typing, then lazy resolve.
    let negotiated = client.negotiated().await.unwrap();
    let policy = TriggerPolicy::from_provider(&negotiated).unwrap();
    assert!(policy.is_trigger_character("."));
    let mut session = CompletionSession::new(policy);
    session
        .request(
            &client,
            uri,
            pos(4, 17),
            CompletionTrigger::TriggerCharacter(".".to_string()),
            TIMEOUT,
        )
        .await
        .unwrap();
    assert!(session.is_active() && session.is_incomplete());
    let hits = session.refilter("solveA", 10);
    assert_eq!(hits[0].item.label, "solveAll");

    match session
        .handle_query_change(&client, uri, pos(4, 21), "solveF", 10, TIMEOUT)
        .await
        .unwrap()
    {
        QueryOutcome::Refreshed(hits) => {
            assert_eq!(hits[0].item.label, "solveFast");
        }
        other => panic!("expected Refreshed, got {other:?}"),
    }
    assert!(!session.is_incomplete());
    let resolved = session
        .resolve_index(&client, 1, TIMEOUT)
        .await
        .unwrap()
        .clone();
    match &resolved.documentation {
        Some(lsp_types::Documentation::MarkupContent(content)) => {
            assert_eq!(content.value, "Resolves the day.");
        }
        other => panic!("expected resolved documentation, got {other:?}"),
    }
    {
        let log = seen.lock().unwrap();
        let kinds: Vec<i64> = log
            .iter()
            .filter(|m| m["method"] == "textDocument/completion")
            .map(|m| m["params"]["context"]["triggerKind"].as_i64().unwrap_or(-1))
            .collect();
        assert_eq!(kinds, [2, 3], "trigger then incomplete-refresh");
    }

    // Hover + definition + signature help through NavigationService.
    let nav = NavigationService::from_initialized_client(client.clone()).await;
    let hover: Option<HoverInfo> = nav.hover(uri, pos(3, 9)).await.unwrap();
    let hover = hover.expect("hover result");
    assert!(
        hover.markdown.contains("```java\nint solve()"),
        "{}",
        hover.markdown
    );

    let targets = nav.definition(uri, pos(3, 9)).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].uri.as_str(), uri);
    assert_eq!(targets[0].selection_range().start, pos(3, 8));

    let help = nav
        .signature_help(uri, pos(3, 13))
        .await
        .unwrap()
        .expect("signature help");
    assert_eq!(help.signatures[0].label, "solve()");

    client.shutdown(TIMEOUT).await.unwrap();
    client.close().await;
    let _ = tokio::time::timeout(TIMEOUT, server_task).await;
}

// ---------------------------------------------------------------------------
// Remote transport journey (fake daemon channel)
// ---------------------------------------------------------------------------

struct FakeChannel {
    req_tx: mpsc::UnboundedSender<Request>,
    resp_rx: TokioMutex<mpsc::UnboundedReceiver<Response>>,
}

impl RemoteLspChannel for FakeChannel {
    async fn send_request(&self, req: Request) -> Result<(), kestrel_lsp::RemoteTransportError> {
        self.req_tx
            .send(req)
            .map_err(|_| kestrel_lsp::RemoteTransportError::Closed("daemon gone".to_string()))
    }

    async fn next_response(&self) -> Result<Option<Response>, kestrel_lsp::RemoteTransportError> {
        Ok(self.resp_rx.lock().await.recv().await)
    }
}

#[derive(Default)]
struct RemoteLog {
    spawn: Option<Value>,
    seen: Vec<Value>,
    closed: bool,
}

/// Fake daemon + fake jdtls behind it: records the `LspSpawn` it was
/// handed, then speaks just enough LSP (initialize/didOpen→
/// diagnostics/hover echo/shutdown) on the session pipe.
async fn fake_daemon(
    mut req_rx: mpsc::UnboundedReceiver<Request>,
    resp_tx: mpsc::UnboundedSender<Response>,
    log: Arc<StdMutex<RemoteLog>>,
) {
    let mut decoder = FrameDecoder::new();
    while let Some(req) = req_rx.recv().await {
        match req {
            Request::LspSpawn {
                id,
                program,
                args,
                cwd,
                env,
            } => {
                log.lock().unwrap().spawn = Some(json!({
                    "program": program, "args": args, "cwd": cwd, "env": env.len(),
                }));
                let _ = resp_tx.send(Response::LspSpawned { id });
            }
            Request::LspData { id, data } => {
                let bodies = decoder.feed(data.as_bytes()).unwrap_or_default();
                for body in bodies {
                    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    log.lock().unwrap().seen.push(value.clone());
                    let method = value["method"].as_str().unwrap_or("").to_string();
                    let framed = |result: Value| {
                        let payload =
                            json!({ "jsonrpc": "2.0", "id": value["id"], "result": result });
                        let bytes = serde_json::to_vec(&payload).unwrap();
                        let _ = resp_tx.send(Response::LspData {
                            id,
                            data: String::from_utf8_lossy(&encode_bytes(&bytes)).into_owned(),
                        });
                    };
                    match method.as_str() {
                        "initialize" => framed(json!({
                            "capabilities": jdtls_capabilities(),
                            "serverInfo": { "name": "fake-jdtls" },
                        })),
                        "textDocument/didOpen" => {
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "textDocument/publishDiagnostics",
                                "params": {
                                    "uri": value["params"]["textDocument"]["uri"],
                                    "diagnostics": [{
                                        "range": {
                                            "start": { "line": 4, "character": 15 },
                                            "end": { "line": 4, "character": 17 },
                                        },
                                        "severity": 1,
                                        "message": "';' expected",
                                    }],
                                },
                            });
                            let bytes = serde_json::to_vec(&notif).unwrap();
                            let _ = resp_tx.send(Response::LspData {
                                id,
                                data: String::from_utf8_lossy(&encode_bytes(&bytes)).into_owned(),
                            });
                        }
                        "textDocument/hover" => framed(json!({
                            "contents": { "kind": "markdown", "value": "```java\nint solve()\n```" },
                            "echoUri": value["params"]["textDocument"]["uri"],
                        })),
                        "shutdown" => framed(Value::Null),
                        _ => {}
                    }
                }
            }
            Request::LspClose { id } => {
                log.lock().unwrap().closed = true;
                let _ = resp_tx.send(Response::Exit { id, code: 0 });
            }
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_journey_over_remote_transport() {
    // Remote-shaped plan: root on the daemon host.
    let present: HashSet<PathBuf> = [
        "/remote/ws/settings.gradle.kts",
        "/remote/ws/sub/build.gradle.kts",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    let registry = ServerRegistry::builtin();
    let plan = registry
        .launch_for_path(
            Path::new("/remote/ws/sub/src/main/java/aoc/day01/Day01.java"),
            &kestrel_settings::Settings::default(),
            &|p: &Path| present.contains(p),
        )
        .expect("java launch plan");
    assert_eq!(plan.root_path.as_deref(), Some(Path::new("/remote/ws")));

    let (req_tx, req_rx) = mpsc::unbounded_channel::<Request>();
    let (resp_tx, resp_rx) = mpsc::unbounded_channel::<Response>();
    let log = Arc::new(StdMutex::new(RemoteLog::default()));
    let daemon = tokio::spawn(fake_daemon(req_rx, resp_tx, Arc::clone(&log)));

    let buffers: Arc<kestrel_lsp::BufferProvider> = Arc::new(|_| Some(Buffer::from_text(JAVA_SRC)));
    let handler = Arc::new(SessionHandler::from_plan(&plan, buffers));
    let mapping = UriMapping::new("file:///client/ws", "/remote/ws");
    let options = RemoteLspOptions::from_launch_plan(&plan, Some(mapping));
    let transport = tokio::time::timeout(
        TIMEOUT,
        RemoteLspTransport::connect(
            FakeChannel {
                req_tx,
                resp_rx: TokioMutex::new(resp_rx),
            },
            42,
            options,
        ),
    )
    .await
    .expect("connect timed out")
    .expect("connect to fake daemon");

    // The daemon received the jdtls spawn exactly as planned.
    {
        let guard = log.lock().unwrap();
        let spawn = guard.spawn.clone().expect("LspSpawn recorded");
        assert_eq!(spawn["program"], "jdtls", "{spawn}");
        assert_eq!(
            spawn["args"],
            json!(["-data", "/remote/ws/.gradle/jdtls-workspace"]),
            "{spawn}"
        );
        assert_eq!(spawn["cwd"], "/remote/ws", "{spawn}");
    }

    let (reader, writer) = split(transport);
    let client = LspClient::new(reader, writer, handler.clone());
    // Init params carry the remote root; UriMapping leaves them be
    // outbound (not under the client root) and translates document
    // URIs under the client root to the remote view.
    tokio::time::timeout(
        TIMEOUT,
        client.initialize(
            plan.initialize_params(default_client_capabilities()),
            TIMEOUT,
        ),
    )
    .await
    .expect("initialize timed out")
    .unwrap();

    client
        .did_open(CLIENT_URI, "java", 1, JAVA_SRC.to_string())
        .await
        .unwrap();

    // Diagnostics arrive keyed under the CLIENT uri even though the
    // server published the remote uri it was given.
    let store = handler.diagnostics();
    let log2 = Arc::clone(&log);
    wait_until("remote diagnostics stored", || {
        store.lock().unwrap().stored(CLIENT_URI).len() == 1
    })
    .await;
    {
        let guard = log2.lock().unwrap();
        let init = guard
            .seen
            .iter()
            .find(|m| m["method"] == "initialize")
            .expect("initialize recorded");
        assert_eq!(
            init["params"]["workspaceFolders"][0]["uri"], "file:///remote/ws",
            "{init}"
        );
        let open = guard
            .seen
            .iter()
            .find(|m| m["method"] == "textDocument/didOpen")
            .expect("didOpen recorded");
        assert_eq!(open["params"]["textDocument"]["uri"], REMOTE_URI, "{open}");
        assert_eq!(open["params"]["textDocument"]["languageId"], "java");
    }

    // Hover via the raw client: the server echoes the remote URI it
    // observed; the client must see its own view back.
    let hover = client
        .request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": CLIENT_URI },
                "position": { "line": 3, "character": 9 },
            }),
            TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(hover["echoUri"], CLIENT_URI, "{hover}");
    assert_eq!(
        hover["contents"]["value"], "```java\nint solve()\n```",
        "{hover}"
    );

    client.shutdown(TIMEOUT).await.unwrap();
    client.close().await;
    drop(client);
    let log3 = Arc::clone(&log);
    wait_until("lsp close recorded", || log3.lock().unwrap().closed).await;
    let _ = tokio::time::timeout(TIMEOUT, daemon).await;
}
