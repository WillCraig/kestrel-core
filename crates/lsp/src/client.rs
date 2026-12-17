//! Async LSP client: lifecycle, request routing and document sync.
//!
//! [`LspClient`] runs over any `AsyncRead`/`AsyncWrite` pair — a local
//! pipe in tests, an SSH-spawned remote stream in production. A reader
//! task classifies inbound messages: responses are correlated to pending
//! requests by id, notifications and server-initiated requests are
//! delivered to an [`LspHandler`], and a writer task serializes outbound
//! messages in order.
//!
//! Lifecycle follows the LSP specification exactly: `initialize` request,
//! `initialized` notification, work, `shutdown` request, `exit`
//! notification. Requests before `initialize` completes (or after exit)
//! fail fast instead of being sent to a server that would reject them.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use kestrel_buffer::Buffer;

use lsp_types::{
    ChangeAnnotationWorkspaceEditClientCapabilities, ClientCapabilities, ClientInfo,
    CompletionClientCapabilities, CompletionItemCapability, CompletionItemCapabilityResolveSupport,
    CompletionItemKind, CompletionItemKindCapability, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentFilter, DocumentSymbolClientCapabilities, GeneralClientCapabilities, GotoCapability,
    HoverClientCapabilities, InitializeParams, InitializeResult, MarkupKind,
    ParameterInformationSettings, PositionEncodingKind, PrepareSupportDefaultBehavior,
    PublishDiagnosticsClientCapabilities, ReferenceClientCapabilities, RenameClientCapabilities,
    ResourceOperationKind, ServerCapabilities, ServerInfo, SignatureHelpClientCapabilities,
    SignatureInformationSettings, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentSyncCapability, TextDocumentSyncClientCapabilities,
    TextDocumentSyncKind, TextDocumentSyncSaveOptions, Uri, VersionedTextDocumentIdentifier,
    WindowClientCapabilities, WorkDoneProgressParams, WorkspaceClientCapabilities,
    WorkspaceEditClientCapabilities, WorkspaceFolder, WorkspaceSymbolClientCapabilities,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::diagnostics::{DiagnosticsStore, PUBLISH_DIAGNOSTICS_METHOD};
use crate::registry::LaunchPlan;
use crate::transport::{MessageReader, TransportError};

/// Default timeout for `initialize` when the caller does not pick one.
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for an ordinary request.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for `shutdown`.
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum number of simultaneously pending requests.
pub const MAX_PENDING_REQUESTS: usize = 1024;
/// Outbound message channel capacity (backpressure bound).
const OUTBOUND_CAPACITY: usize = 256;

/// JSON-RPC error code for a cancelled request (`$/cancelRequest`).
pub const ERROR_REQUEST_CANCELLED: i64 = -32800;
/// JSON-RPC error code for an unhandled method.
pub const ERROR_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC error code for invalid parameters.
pub const ERROR_INVALID_PARAMS: i64 = -32602;

/// Correlates requests with responses. Internally generated ids are
/// numbers; server-initiated requests may use either numbers or strings,
/// and their exact id is echoed back in the reply.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestKey {
    /// Numeric id.
    Number(i64),
    /// String id.
    Text(String),
}

impl RequestKey {
    /// The JSON value used on the wire for this id.
    pub fn to_json(&self) -> Value {
        match self {
            RequestKey::Number(n) => json!(n),
            RequestKey::Text(s) => json!(s),
        }
    }

    fn from_json(v: &Value) -> Option<RequestKey> {
        match v {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(RequestKey::Number(i))
                } else if let Some(u) = n.as_u64() {
                    i64::try_from(u).ok().map(RequestKey::Number)
                } else if let Some(f) = n.as_f64() {
                    if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                        Some(RequestKey::Number(f as i64))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Value::String(s) => Some(RequestKey::Text(s.clone())),
            _ => None,
        }
    }
}

impl fmt::Display for RequestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestKey::Number(n) => write!(f, "{n}"),
            RequestKey::Text(s) => write!(f, "{s:?}"),
        }
    }
}

/// Client lifecycle state, following the LSP specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    /// Created; `initialize` not yet sent.
    Uninitialized,
    /// `initialize` sent, awaiting the response.
    Initializing,
    /// Initialized; requests and document sync are allowed.
    Ready,
    /// `shutdown` sent, awaiting the response (then `exit` follows).
    ShuttingDown,
    /// Terminal: `exit` sent or the connection closed.
    Exited,
}

/// A notification received from the server.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// e.g. `window/logMessage`, `textDocument/publishDiagnostics`.
    pub method: String,
    /// Notification parameters (`null` when absent).
    pub params: Value,
}

/// A request initiated by the server (e.g. `workspace/configuration`).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerRequest {
    /// Id to echo in the reply.
    pub id: RequestKey,
    /// e.g. `workspace/configuration`.
    pub method: String,
    /// Request parameters (`null` when absent).
    pub params: Value,
}

/// Handles server-initiated traffic. Handlers must be cheap and
/// non-blocking: they run on the client's reader task.
pub trait LspHandler: Send + Sync + 'static {
    /// A server notification arrived.
    fn on_notification(&self, notification: &Notification) {
        let _ = notification;
    }

    /// The server sent a request. Return `Ok(Some(value))` to reply with
    /// that result, `Ok(None)` to reply with `null`, or an [`LspError`]
    /// (e.g. [`rpc_method_not_found`]) to reply with an error. The default
    /// implementation rejects every server request.
    fn on_server_request(&self, request: &ServerRequest) -> Result<Option<Value>, LspError> {
        let _ = request;
        Err(rpc_method_not_found(request.method.clone()))
    }

    /// The connection reached a terminal state (EOF, transport error, or
    /// local close via [`LspClient::close`]).
    fn on_close(&self, error: Option<&LspError>) {
        let _ = error;
    }
}

/// Handler that drops notifications and rejects server requests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullHandler;

impl LspHandler for NullHandler {}

/// Maximum notifications retained by [`SessionHandler`]'s log; the
/// oldest are dropped first, so a chatty server cannot grow it
/// without bound.
pub const MAX_SESSION_NOTIFICATIONS: usize = 256;

/// Supplies the live [`Buffer`] for a document URI (client view),
/// used by [`SessionHandler`] to anchor incoming diagnostics. The
/// shell backs this with its open editors and returns `None` for
/// documents it does not hold (their diagnostics are skipped, not
/// stored unanchored).
pub type BufferProvider = dyn Fn(&str) -> Option<Buffer> + Send + Sync;

/// The production session handler: everything a real remote server
/// (jdtls in particular) needs from the client side of one session
/// (issue #257).
///
/// * `workspace/configuration` requests are answered from the
///   launch plan's configuration document via
///   [`workspace_configuration_response`] — with [`NullHandler`] the
///   server gets -32601 and silently falls back to its own defaults
///   (for jdtls that means the interactive build-import prompt a
///   remote iPad client cannot answer).
/// * `window/workDoneProgress/create` and
///   `client/registerCapability` are acked with `null` (success).
/// * `textDocument/publishDiagnostics` notifications are routed
///   into a [`DiagnosticsStore`] anchored against the buffer the
///   [`BufferProvider`] returns for the diagnostic's URI; process
///   notifications are skipped when no buffer is held.
/// * Every notification is kept in a bounded recent log
///   ([`notifications`](SessionHandler::notifications)) for shell
///   debugging/presentation.
/// * Anything else still gets method-not-found, like
///   [`NullHandler`].
pub struct SessionHandler {
    configuration: Value,
    buffers: Arc<BufferProvider>,
    diagnostics: Arc<StdMutex<DiagnosticsStore>>,
    notifications: StdMutex<VecDeque<Notification>>,
}

impl SessionHandler {
    /// A handler answering `workspace/configuration` from
    /// `configuration` (usually a launch plan's document) and
    /// anchoring diagnostics against `buffers`.
    pub fn new(configuration: Value, buffers: Arc<BufferProvider>) -> Self {
        Self {
            configuration,
            buffers,
            diagnostics: Arc::new(StdMutex::new(DiagnosticsStore::new())),
            notifications: StdMutex::new(VecDeque::new()),
        }
    }

    /// A handler for `plan`: configuration comes from
    /// [`plan.configuration`](LaunchPlan::configuration).
    pub fn from_plan(plan: &LaunchPlan, buffers: Arc<BufferProvider>) -> Self {
        Self::new(plan.configuration.clone(), buffers)
    }

    /// The diagnostics store, shared: query it (with the live
    /// buffer per URI) or discuss counts without the buffer.
    pub fn diagnostics(&self) -> Arc<StdMutex<DiagnosticsStore>> {
        Arc::clone(&self.diagnostics)
    }

    /// Applies one `publishDiagnostics` notification `params` value
    /// to the store, resolving the buffer through the provider.
    /// Returns `false` when no buffer is held for the URI or the
    /// params do not parse — the notification is dropped either
    /// way; [`on_notification`](LspHandler::on_notification) uses
    /// this same path.
    pub fn apply_diagnostics(&self, params: &Value) -> bool {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return false;
        };
        let Some(buffer) = (self.buffers)(uri) else {
            return false;
        };
        let mut store = self.diagnostics.lock().unwrap();
        store.apply_publish_notification(params, &buffer).is_ok()
    }

    /// Snapshot of the retained recent notifications, oldest first.
    pub fn notifications(&self) -> Vec<Notification> {
        self.notifications.lock().unwrap().iter().cloned().collect()
    }
}

impl LspHandler for SessionHandler {
    fn on_notification(&self, notification: &Notification) {
        if notification.method == PUBLISH_DIAGNOSTICS_METHOD {
            self.apply_diagnostics(&notification.params);
        }
        let mut log = self.notifications.lock().unwrap();
        if log.len() >= MAX_SESSION_NOTIFICATIONS {
            log.pop_front();
        }
        log.push_back(notification.clone());
    }

    fn on_server_request(&self, request: &ServerRequest) -> Result<Option<Value>, LspError> {
        match request.method.as_str() {
            "workspace/configuration" => {
                workspace_configuration_response(&request.params, &self.configuration).map(Some)
            }
            "window/workDoneProgress/create" | "client/registerCapability" => Ok(Some(Value::Null)),
            _ => Err(rpc_method_not_found(request.method.clone())),
        }
    }
}

/// Builds an `LspError` carrying JSON-RPC code -32601 (method not found).
pub fn rpc_method_not_found(method: String) -> LspError {
    LspError::Rpc {
        code: ERROR_METHOD_NOT_FOUND,
        message: format!("method not found: {method}"),
        data: None,
    }
}

/// Everything a client needs to know after capability negotiation.
#[derive(Debug, Clone, PartialEq)]
pub struct NegotiatedCapabilities {
    /// Raw server capabilities from the `initialize` result.
    pub capabilities: ServerCapabilities,
    /// Server name/version, when reported.
    pub server_info: Option<ServerInfo>,
    /// Text document sync kind the server asked for.
    pub sync_kind: TextDocumentSyncKind,
    /// Whether `didOpen`/`didClose` should be sent.
    pub open_close: bool,
    /// Whether `didSave` may carry the full document text.
    pub save_include_text: bool,
    /// Position encoding in effect for this session.
    pub position_encoding: PositionEncodingKind,
}

impl NegotiatedCapabilities {
    /// Derives the negotiated view from an `initialize` result and the
    /// encodings the client offered (in preference order).
    pub fn from_result(
        result: &InitializeResult,
        offered_encodings: &[PositionEncodingKind],
    ) -> Self {
        let (sync_kind, open_close, save_include_text) = match &result
            .capabilities
            .text_document_sync
        {
            Some(TextDocumentSyncCapability::Kind(kind)) => (*kind, true, false),
            Some(TextDocumentSyncCapability::Options(opts)) => {
                let save_include_text = matches!(
                    &opts.save,
                    Some(TextDocumentSyncSaveOptions::SaveOptions(save)) if save.include_text == Some(true)
                );
                (
                    opts.change.unwrap_or(TextDocumentSyncKind::NONE),
                    opts.open_close.unwrap_or(false),
                    save_include_text,
                )
            }
            None => (TextDocumentSyncKind::NONE, true, false),
        };
        Self {
            capabilities: result.capabilities.clone(),
            server_info: result.server_info.clone(),
            sync_kind,
            open_close,
            save_include_text,
            position_encoding: negotiate_position_encoding(
                offered_encodings,
                result.capabilities.position_encoding.as_ref(),
            ),
        }
    }
}

/// Picks the session position encoding. The server chooses from what the
/// client offered; a server pick the client never offered (other than the
/// mandatory `utf-16`) falls back to `utf-16`, as does an omitted pick.
pub fn negotiate_position_encoding(
    offered: &[PositionEncodingKind],
    server_pick: Option<&PositionEncodingKind>,
) -> PositionEncodingKind {
    match server_pick {
        Some(pick) if *pick == PositionEncodingKind::UTF16 || offered.iter().any(|o| o == pick) => {
            pick.clone()
        }
        _ => PositionEncodingKind::UTF16,
    }
}

/// What to do with one inbound message.
#[derive(Debug, PartialEq)]
enum Inbound {
    Response {
        id: RequestKey,
        result: Result<Value, LspError>,
    },
    Notification(Notification),
    ServerRequest(ServerRequest),
}

/// Classifies one JSON-RPC message. Pure and total: malformed messages
/// are `Err` (and dropped by the reader) rather than panics.
fn classify(value: &Value) -> Result<Inbound, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "message is not a JSON object".to_string())?;
    let method = obj.get("method").and_then(Value::as_str);
    let id_value = obj.get("id");
    match method {
        Some(method) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            match id_value {
                Some(id) => {
                    let key = RequestKey::from_json(id)
                        .ok_or_else(|| "request id is neither number nor string".to_string())?;
                    Ok(Inbound::ServerRequest(ServerRequest {
                        id: key,
                        method: method.to_string(),
                        params,
                    }))
                }
                None => Ok(Inbound::Notification(Notification {
                    method: method.to_string(),
                    params,
                })),
            }
        }
        None => {
            let id = id_value.ok_or_else(|| "message has neither method nor id".to_string())?;
            let key = RequestKey::from_json(id)
                .ok_or_else(|| "response id is neither number nor string".to_string())?;
            if let Some(result) = obj.get("result") {
                Ok(Inbound::Response {
                    id: key,
                    result: Ok(result.clone()),
                })
            } else if let Some(error) = obj.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32700);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string();
                let data = error.get("data").cloned();
                Ok(Inbound::Response {
                    id: key,
                    result: Err(LspError::Rpc {
                        code,
                        message,
                        data,
                    }),
                })
            } else {
                Err("response has neither result nor error".to_string())
            }
        }
    }
}

/// Answers a `workspace/configuration` request from a config value.
///
/// For each requested item, the item's `section` is resolved as a dotted
/// path into `config` (`"editor.fontSize"` → `config["editor"]["fontSize"]`).
/// A missing section (or a missing `section` field) yields `null` for that
/// item, or the whole `config` when no section is given.
pub fn workspace_configuration_response(params: &Value, config: &Value) -> Result<Value, LspError> {
    let invalid = || LspError::Rpc {
        code: ERROR_INVALID_PARAMS,
        message: "workspace/configuration requires params.items to be an array".to_string(),
        data: None,
    };
    let items = params
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let section = item.get("section").and_then(Value::as_str);
        let value = match section {
            None => config.clone(),
            Some("") => config.clone(),
            Some(path) => {
                let mut cur = config;
                let mut found = true;
                for part in path.split('.') {
                    match cur.get(part) {
                        Some(v) => cur = v,
                        None => {
                            found = false;
                            break;
                        }
                    }
                }
                if found {
                    cur.clone()
                } else {
                    Value::Null
                }
            }
        };
        out.push(value);
    }
    Ok(Value::Array(out))
}

/// Errors surfaced by [`LspClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum LspError {
    /// The server replied with a JSON-RPC error object.
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Human-readable server message.
        message: String,
        /// Optional server-supplied data.
        data: Option<Value>,
    },
    /// No response arrived within the caller's timeout; a
    /// `$/cancelRequest` notification was sent for the id.
    Timeout {
        /// Method that timed out.
        method: String,
        /// Id of the timed-out request.
        id: RequestKey,
    },
    /// The request was cancelled locally via [`LspClient::cancel`].
    Cancelled {
        /// Id of the cancelled request.
        id: RequestKey,
    },
    /// The connection closed (EOF, transport failure, or local close)
    /// with requests still outstanding.
    ConnectionClosed(String),
    /// The client is in a terminal state; no further messages are sent.
    Closed,
    /// The operation requires a state the client is not in.
    NotReady {
        /// Current state when the operation was attempted.
        state: ClientState,
    },
    /// The operation is not valid in the current state (for example a
    /// second `initialize`, or `exit` before `shutdown`).
    InvalidState(String),
    /// `MAX_PENDING_REQUESTS` requests are already outstanding.
    TooManyPending,
    /// A document sync operation named a URI that is not open.
    DocumentNotOpen(String),
    /// `didOpen` named a URI that is already open.
    DocumentAlreadyOpen(String),
    /// The document version would overflow `i32`.
    VersionOverflow(String),
    /// A change event does not satisfy the negotiated sync kind
    /// (for example a ranged change against a full-sync server).
    InvalidChange(String),
    /// A URI string could not be parsed.
    InvalidUri(String),
    /// A value could not be serialized for sending.
    Serialization(String),
    /// A response could not be deserialized into the requested type.
    Deserialization(String),
    /// Outbound framing/serialization failed in the writer task.
    Transport(String),
}

impl fmt::Display for LspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LspError::Rpc { code, message, .. } => write!(f, "JSON-RPC error {code}: {message}"),
            LspError::Timeout { method, id } => write!(f, "request {method} ({id}) timed out"),
            LspError::Cancelled { id } => write!(f, "request {id} cancelled"),
            LspError::ConnectionClosed(m) => write!(f, "connection closed: {m}"),
            LspError::Closed => write!(f, "client is closed"),
            LspError::NotReady { state } => {
                write!(f, "client not ready (state: {state:?})")
            }
            LspError::InvalidState(m) => write!(f, "invalid state: {m}"),
            LspError::TooManyPending => write!(f, "too many pending requests"),
            LspError::DocumentNotOpen(u) => write!(f, "document not open: {u}"),
            LspError::DocumentAlreadyOpen(u) => write!(f, "document already open: {u}"),
            LspError::VersionOverflow(u) => write!(f, "document version overflow: {u}"),
            LspError::InvalidChange(m) => write!(f, "invalid change: {m}"),
            LspError::InvalidUri(u) => write!(f, "invalid URI: {u}"),
            LspError::Serialization(m) => write!(f, "serialization failed: {m}"),
            LspError::Deserialization(m) => write!(f, "deserialization failed: {m}"),
            LspError::Transport(m) => write!(f, "transport failed: {m}"),
        }
    }
}

impl std::error::Error for LspError {}

impl From<TransportError> for LspError {
    fn from(e: TransportError) -> Self {
        LspError::Transport(e.to_string())
    }
}

/// One outbound message. `flushed` (when set) resolves once the writer
/// task has written the frame to the stream — used so `exit` is actually
/// on the wire before tasks are torn down.
struct Outgoing {
    value: Value,
    flushed: Option<oneshot::Sender<()>>,
}

type Pending = HashMap<RequestKey, oneshot::Sender<Result<Value, LspError>>>;

struct Inner {
    out: mpsc::Sender<Outgoing>,
    pending: Arc<Mutex<Pending>>,
    state: Arc<Mutex<ClientState>>,
    negotiated: Mutex<Option<NegotiatedCapabilities>>,
    documents: Mutex<HashMap<String, i32>>,
    next_id: AtomicI64,
    handler: Arc<dyn LspHandler>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    writer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// An async LSP client. Cheap to clone; all clones share one connection.
///
/// Must be created inside a Tokio runtime (the reader/writer tasks are
/// spawned immediately).
#[derive(Clone)]
pub struct LspClient {
    inner: Arc<Inner>,
}

impl LspClient {
    /// Creates a client over connected reader/writer halves and starts
    /// its reader and writer tasks. `handler` receives notifications and
    /// answers server-initiated requests.
    pub fn new<R, W>(reader: R, writer: W, handler: Arc<dyn LspHandler>) -> Self
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (out_tx, out_rx) = mpsc::channel::<Outgoing>(OUTBOUND_CAPACITY);
        let pending = Arc::new(Mutex::new(Pending::new()));
        let state = Arc::new(Mutex::new(ClientState::Uninitialized));
        let writer_pending = Arc::clone(&pending);
        let writer_state = Arc::clone(&state);
        let writer_task = tokio::spawn(run_writer(writer, out_rx, writer_pending, writer_state));

        let reader_pending = Arc::clone(&pending);
        let reader_state = Arc::clone(&state);
        let reader_out = out_tx.clone();
        let reader_handler = Arc::clone(&handler);
        let reader_task = tokio::spawn(run_reader(
            reader,
            reader_pending,
            reader_state,
            reader_out,
            reader_handler,
        ));

        Self {
            inner: Arc::new(Inner {
                out: out_tx,
                pending,
                state,
                negotiated: Mutex::new(None),
                documents: Mutex::new(HashMap::new()),
                next_id: AtomicI64::new(1),
                handler,
                reader_task: Mutex::new(Some(reader_task)),
                writer_task: Mutex::new(Some(writer_task)),
            }),
        }
    }

    /// Current lifecycle state.
    pub async fn state(&self) -> ClientState {
        *self.inner.state.lock().await
    }

    /// Capabilities negotiated at `initialize` time, once ready.
    pub async fn negotiated(&self) -> Option<NegotiatedCapabilities> {
        self.inner.negotiated.lock().await.clone()
    }

    /// Sends `initialize`, negotiates capabilities, then sends the
    /// `initialized` notification. On any failure the client sends
    /// `exit` on a best-effort basis and moves to [`ClientState::Exited`].
    pub async fn initialize(
        &self,
        params: InitializeParams,
        timeout: Duration,
    ) -> Result<InitializeResult, LspError> {
        {
            let mut state = self.inner.state.lock().await;
            if *state != ClientState::Uninitialized {
                return Err(LspError::InvalidState(format!(
                    "initialize called while {:?}",
                    *state
                )));
            }
            *state = ClientState::Initializing;
        }
        let offered = params
            .capabilities
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.clone())
            .unwrap_or_default();
        let params_value =
            serde_json::to_value(&params).map_err(|e| LspError::Serialization(e.to_string()))?;
        let result = match self.call_inner("initialize", params_value, timeout).await {
            Ok(v) => v,
            Err(e) => {
                self.fail_initialize().await;
                return Err(e);
            }
        };
        let parsed = serde_json::from_value::<InitializeResult>(result)
            .map_err(|e| LspError::Deserialization(format!("initialize result: {e}")));
        let parsed = match parsed {
            Ok(p) => p,
            Err(e) => {
                self.fail_initialize().await;
                return Err(e);
            }
        };
        *self.inner.negotiated.lock().await =
            Some(NegotiatedCapabilities::from_result(&parsed, &offered));
        {
            let mut state = self.inner.state.lock().await;
            *state = ClientState::Ready;
        }
        self.notify_unchecked("initialized", json!({})).await?;
        Ok(parsed)
    }

    async fn fail_initialize(&self) {
        {
            let mut state = self.inner.state.lock().await;
            *state = ClientState::Exited;
        }
        let _ = self
            .send_raw(json!({
                "jsonrpc": "2.0",
                "method": "exit",
                "params": null,
            }))
            .await;
    }

    /// Sends a request and awaits the response with `timeout`. On timeout
    /// a `$/cancelRequest` notification is sent and [`LspError::Timeout`]
    /// is returned; a late response for the id is dropped.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        self.require_ready().await?;
        self.call_inner(method, params, timeout).await
    }

    /// Sends a request and deserializes the response into `T`.
    pub async fn request_typed<T>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, LspError>
    where
        T: DeserializeOwned,
    {
        let value = self.request(method, params, timeout).await?;
        serde_json::from_value(value)
            .map_err(|e| LspError::Deserialization(format!("{method} response: {e}")))
    }

    /// Low-level request: registers the pending slot and returns the id
    /// plus a receiver for the outcome. Use [`LspClient::cancel`] to
    /// abandon it (the receiver then resolves with [`LspError::Cancelled`]).
    pub async fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(RequestKey, oneshot::Receiver<Result<Value, LspError>>), LspError> {
        self.require_ready().await?;
        self.send_request_inner(method, params).await
    }

    async fn send_request_inner(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(RequestKey, oneshot::Receiver<Result<Value, LspError>>), LspError> {
        let id = RequestKey::Number(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().await;
            if pending.len() >= MAX_PENDING_REQUESTS {
                return Err(LspError::TooManyPending);
            }
            pending.insert(id.clone(), tx);
        }
        let wire = json!({
            "jsonrpc": "2.0",
            "id": id.to_json(),
            "method": method,
            "params": params,
        });
        if self
            .inner
            .out
            .send(Outgoing {
                value: wire,
                flushed: None,
            })
            .await
            .is_err()
        {
            self.inner.pending.lock().await.remove(&id);
            return Err(LspError::Closed);
        }
        Ok((id, rx))
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        let (id, rx) = self.send_request_inner(method, params).await?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspError::ConnectionClosed(
                "response channel dropped".to_string(),
            )),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                let _ = self
                    .notify_unchecked("$/cancelRequest", json!({ "id": id.to_json() }))
                    .await;
                Err(LspError::Timeout {
                    method: method.to_string(),
                    id,
                })
            }
        }
    }

    /// Cancels a pending request: resolves its receiver with
    /// [`LspError::Cancelled`] and sends `$/cancelRequest`. Cancelling an
    /// unknown id still sends the notification (the server may not have
    /// seen the cancellation yet) and succeeds.
    pub async fn cancel(&self, id: &RequestKey) -> Result<(), LspError> {
        if let Some(tx) = self.inner.pending.lock().await.remove(id) {
            let _ = tx.send(Err(LspError::Cancelled { id: id.clone() }));
        }
        self.notify("$/cancelRequest", json!({ "id": id.to_json() }))
            .await
    }

    /// Sends a notification. Notifications require the ready state.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        self.require_ready().await?;
        self.notify_unchecked(method, params).await
    }

    async fn notify_unchecked(&self, method: &str, params: Value) -> Result<(), LspError> {
        self.send_raw(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    async fn send_raw(&self, value: Value) -> Result<(), LspError> {
        self.inner
            .out
            .send(Outgoing {
                value,
                flushed: None,
            })
            .await
            .map_err(|_| LspError::Closed)
    }

    /// Sends `shutdown`, awaits its response, then sends `exit` and moves
    /// to [`ClientState::Exited`] — even if the shutdown response errors
    /// or times out (the error is still returned). Await with
    /// [`LspClient::close`] to also stop the background tasks.
    pub async fn shutdown(&self, timeout: Duration) -> Result<Value, LspError> {
        {
            let mut state = self.inner.state.lock().await;
            if *state != ClientState::Ready {
                return Err(LspError::InvalidState(format!(
                    "shutdown called while {:?}",
                    *state
                )));
            }
            *state = ClientState::ShuttingDown;
        }
        let result = self.call_inner("shutdown", Value::Null, timeout).await;
        let _ = self.exit().await;
        result
    }

    /// Sends the `exit` notification. Only valid after `shutdown`
    /// (servers exit non-zero if `exit` arrives without it).
    pub async fn exit(&self) -> Result<(), LspError> {
        {
            let mut state = self.inner.state.lock().await;
            if *state != ClientState::ShuttingDown {
                return Err(LspError::InvalidState(format!(
                    "exit called while {:?}",
                    *state
                )));
            }
            *state = ClientState::Exited;
        }
        let (flushed_tx, flushed_rx) = oneshot::channel();
        self.inner
            .out
            .send(Outgoing {
                value: json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
                flushed: Some(flushed_tx),
            })
            .await
            .map_err(|_| LspError::Closed)?;
        // Wait (briefly) until the frame is on the wire so a following
        // close() cannot drop it.
        let _ = tokio::time::timeout(Duration::from_secs(1), flushed_rx).await;
        Ok(())
    }

    /// Tears the connection down without `shutdown`/`exit`: fails pending
    /// requests and stops the reader/writer tasks. Safe to call anytime.
    pub async fn close(&self) {
        {
            let mut state = self.inner.state.lock().await;
            *state = ClientState::Exited;
        }
        fail_all_pending(&self.inner.pending, || LspError::Closed).await;
        if let Some(task) = self.inner.reader_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.inner.writer_task.lock().await.take() {
            task.abort();
        }
        self.inner.handler.on_close(Some(&LspError::Closed));
    }

    async fn require_ready(&self) -> Result<(), LspError> {
        let state = self.state().await;
        if state == ClientState::Ready {
            Ok(())
        } else if state == ClientState::Exited {
            Err(LspError::Closed)
        } else {
            Err(LspError::NotReady { state })
        }
    }

    // --- Document synchronization -------------------------------------
    //
    // The client owns version numbering: `did_open` records the caller's
    // initial version, each successful `did_change` bumps it by one, and
    // the version on the wire is always the version *after* the change.

    /// `textDocument/didOpen`. Errors if the URI is already open.
    pub async fn did_open(
        &self,
        uri: &str,
        language_id: &str,
        version: i32,
        text: String,
    ) -> Result<(), LspError> {
        self.require_ready().await?;
        let parsed = parse_uri(uri)?;
        {
            let mut docs = self.inner.documents.lock().await;
            if docs.contains_key(uri) {
                return Err(LspError::DocumentAlreadyOpen(uri.to_string()));
            }
            docs.insert(uri.to_string(), version);
        }
        if self.negotiated().await.is_some_and(|n| n.open_close) {
            self.notify_unchecked(
                "textDocument/didOpen",
                serde_json::to_value(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: parsed,
                        language_id: language_id.to_string(),
                        version,
                        text,
                    },
                })
                .map_err(|e| LspError::Serialization(e.to_string()))?,
            )
            .await?;
        }
        Ok(())
    }

    /// `textDocument/didChange` with caller-built change events.
    ///
    /// Behaviour follows the negotiated sync kind: incremental servers
    /// receive all events; full-sync servers receive only the last
    /// range-less (whole-document) event; none-sync servers receive
    /// nothing. An empty `changes` slice is a no-op.
    pub async fn did_change(
        &self,
        uri: &str,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> Result<(), LspError> {
        self.require_ready().await?;
        if changes.is_empty() {
            return Ok(());
        }
        let negotiated = self.negotiated().await.ok_or(LspError::NotReady {
            state: self.state().await,
        })?;
        if negotiated.sync_kind == TextDocumentSyncKind::NONE {
            return Ok(());
        }
        let wire_changes = if negotiated.sync_kind == TextDocumentSyncKind::FULL {
            let last_full = changes
                .iter()
                .rev()
                .find(|c| c.range.is_none())
                .cloned()
                .ok_or_else(|| {
                    LspError::InvalidChange(
                        "full-sync server requires a range-less change".to_string(),
                    )
                })?;
            vec![last_full]
        } else {
            changes
        };
        let parsed = parse_uri(uri)?;
        let new_version = {
            let mut docs = self.inner.documents.lock().await;
            let current = docs
                .get(uri)
                .copied()
                .ok_or_else(|| LspError::DocumentNotOpen(uri.to_string()))?;
            let next = current
                .checked_add(1)
                .ok_or_else(|| LspError::VersionOverflow(uri.to_string()))?;
            docs.insert(uri.to_string(), next);
            next
        };
        self.notify_unchecked(
            "textDocument/didChange",
            serde_json::to_value(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: parsed,
                    version: new_version,
                },
                content_changes: wire_changes,
            })
            .map_err(|e| LspError::Serialization(e.to_string()))?,
        )
        .await?;
        Ok(())
    }

    /// Convenience `didChange` sending the whole document text.
    pub async fn did_change_full(&self, uri: &str, text: String) -> Result<(), LspError> {
        self.did_change(
            uri,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
        )
        .await
    }

    /// `textDocument/didSave`. The text is included only when the server
    /// negotiated `save.includeText`.
    pub async fn did_save(&self, uri: &str, include_text: Option<String>) -> Result<(), LspError> {
        self.require_ready().await?;
        {
            let docs = self.inner.documents.lock().await;
            if !docs.contains_key(uri) {
                return Err(LspError::DocumentNotOpen(uri.to_string()));
            }
        }
        let include = self.negotiated().await.is_some_and(|n| n.save_include_text);
        self.notify_unchecked(
            "textDocument/didSave",
            serde_json::to_value(DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: parse_uri(uri)?,
                },
                text: if include { include_text } else { None },
            })
            .map_err(|e| LspError::Serialization(e.to_string()))?,
        )
        .await
    }

    /// `textDocument/didClose`.
    pub async fn did_close(&self, uri: &str) -> Result<(), LspError> {
        self.require_ready().await?;
        let removed = self.inner.documents.lock().await.remove(uri).is_some();
        if !removed {
            return Err(LspError::DocumentNotOpen(uri.to_string()));
        }
        if self.negotiated().await.is_some_and(|n| n.open_close) {
            self.notify_unchecked(
                "textDocument/didClose",
                serde_json::to_value(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier {
                        uri: parse_uri(uri)?,
                    },
                })
                .map_err(|e| LspError::Serialization(e.to_string()))?,
            )
            .await?;
        }
        Ok(())
    }

    /// The locally tracked version of an open document, if any.
    pub async fn document_version(&self, uri: &str) -> Option<i32> {
        self.inner.documents.lock().await.get(uri).copied()
    }

    /// Whether `uri` is currently open.
    pub async fn is_open(&self, uri: &str) -> bool {
        self.inner.documents.lock().await.contains_key(uri)
    }
}

fn parse_uri(uri: &str) -> Result<Uri, LspError> {
    Uri::from_str(uri).map_err(|_| LspError::InvalidUri(uri.to_string()))
}

async fn fail_all_pending<F>(pending: &Arc<Mutex<Pending>>, make: F)
where
    F: Fn() -> LspError,
{
    let mut map = pending.lock().await;
    for (_, tx) in map.drain() {
        let _ = tx.send(Err(make()));
    }
}

async fn run_writer<W>(
    writer: W,
    mut rx: mpsc::Receiver<Outgoing>,
    pending: Arc<Mutex<Pending>>,
    state: Arc<Mutex<ClientState>>,
) where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut writer = crate::transport::MessageWriter::new(writer);
    while let Some(outgoing) = rx.recv().await {
        match writer.send(&outgoing.value).await {
            Ok(()) => {
                if let Some(flushed) = outgoing.flushed {
                    let _ = flushed.send(());
                }
            }
            Err(e) => {
                if let Some(flushed) = outgoing.flushed {
                    let _ = flushed.send(());
                }
                {
                    let mut s = state.lock().await;
                    *s = ClientState::Exited;
                }
                let msg = e.to_string();
                fail_all_pending(&pending, || {
                    LspError::ConnectionClosed(format!("writer failed: {msg}"))
                })
                .await;
                return;
            }
        }
    }
}

async fn run_reader<R>(
    reader: R,
    pending: Arc<Mutex<Pending>>,
    state: Arc<Mutex<ClientState>>,
    out: mpsc::Sender<Outgoing>,
    handler: Arc<dyn LspHandler>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut messages = MessageReader::new(reader);
    let outcome: Result<(), LspError> = loop {
        match messages.recv().await {
            Ok(Some(value)) => match classify(&value) {
                Ok(Inbound::Response { id, result }) => {
                    let tx = pending.lock().await.remove(&id);
                    match tx {
                        Some(tx) => {
                            let _ = tx.send(result);
                        }
                        None => {
                            // Stale id: timed out, cancelled, or never known.
                        }
                    }
                }
                Ok(Inbound::Notification(notification)) => {
                    handler.on_notification(&notification);
                }
                Ok(Inbound::ServerRequest(request)) => {
                    let reply = match handler.on_server_request(&request) {
                        Ok(Some(result)) => json!({
                            "jsonrpc": "2.0",
                            "id": request.id.to_json(),
                            "result": result,
                        }),
                        Ok(None) => json!({
                            "jsonrpc": "2.0",
                            "id": request.id.to_json(),
                            "result": null,
                        }),
                        Err(LspError::Rpc {
                            code,
                            message,
                            data,
                        }) => json!({
                            "jsonrpc": "2.0",
                            "id": request.id.to_json(),
                            "error": {
                                "code": code,
                                "message": message,
                                "data": data,
                            },
                        }),
                        Err(other) => json!({
                            "jsonrpc": "2.0",
                            "id": request.id.to_json(),
                            "error": {
                                "code": -32603,
                                "message": other.to_string(),
                                "data": null,
                            },
                        }),
                    };
                    if out
                        .send(Outgoing {
                            value: reply,
                            flushed: None,
                        })
                        .await
                        .is_err()
                    {
                        break Ok(());
                    }
                }
                Err(_) => {
                    // Malformed message: framing stays synchronised, so
                    // drop it and keep reading.
                }
            },
            Ok(None) => break Ok(()),
            Err(e) => break Err(LspError::ConnectionClosed(e.to_string())),
        }
    };
    {
        let mut s = state.lock().await;
        *s = ClientState::Exited;
    }
    match &outcome {
        Ok(()) => {
            fail_all_pending(&pending, || {
                LspError::ConnectionClosed("server closed the stream".to_string())
            })
            .await;
            handler.on_close(None);
        }
        Err(e) => {
            fail_all_pending(&pending, || e.clone()).await;
            handler.on_close(Some(e));
        }
    }
}

/// The editor's default client capabilities.
///
/// UTF-16 position encoding only (mandatory in LSP, and what UIKit text
/// input uses). Document sync with `didSave`, publish-diagnostics with
/// related information, `workspace/configuration` answered by the
/// handler, and work-done progress enabled.
///
/// Navigation (issue #40) is advertised in full: hover and signature
/// help prefer markdown, go-to requests support `LocationLink`,
/// document symbols are hierarchical, rename supports
/// `prepareRename` (defaulting to selecting the identifier) and
/// change annotations, and workspace edits may use versioned
/// `documentChanges` with create/rename/delete resource operations
/// — everything [`crate::navigation`] consumes. `workspace/applyEdit`
/// is *not* advertised: this client answers rename edits as request
/// results, not as server-initiated apply requests.
pub fn default_client_capabilities() -> ClientCapabilities {
    let goto = GotoCapability {
        dynamic_registration: Some(false),
        link_support: Some(true),
    };
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            configuration: Some(true),
            workspace_edit: Some(WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![
                    ResourceOperationKind::Create,
                    ResourceOperationKind::Rename,
                    ResourceOperationKind::Delete,
                ]),
                change_annotation_support: Some(ChangeAnnotationWorkspaceEditClientCapabilities {
                    groups_on_label: Some(true),
                }),
                ..Default::default()
            }),
            symbol: Some(WorkspaceSymbolClientCapabilities {
                dynamic_registration: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }),
        text_document: Some(lsp_types::TextDocumentClientCapabilities {
            synchronization: Some(TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(false),
                will_save: Some(false),
                will_save_wait_until: Some(false),
                did_save: Some(true),
            }),
            hover: Some(HoverClientCapabilities {
                dynamic_registration: Some(false),
                content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
            }),
            signature_help: Some(SignatureHelpClientCapabilities {
                dynamic_registration: Some(false),
                context_support: Some(true),
                signature_information: Some(SignatureInformationSettings {
                    documentation_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                    parameter_information: Some(ParameterInformationSettings {
                        label_offset_support: Some(true),
                    }),
                    active_parameter_support: Some(true),
                }),
            }),
            references: Some(ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            document_symbol: Some(DocumentSymbolClientCapabilities {
                dynamic_registration: Some(false),
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            declaration: Some(goto),
            definition: Some(goto),
            type_definition: Some(goto),
            implementation: Some(goto),
            rename: Some(RenameClientCapabilities {
                dynamic_registration: Some(false),
                prepare_support: Some(true),
                prepare_support_default_behavior: Some(PrepareSupportDefaultBehavior::IDENTIFIER),
                honors_change_annotations: Some(true),
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                related_information: Some(true),
                ..Default::default()
            }),
            // Completion (issue #38): context (trigger kind/character),
            // snippets, commit characters, preselect/deprecated, label
            // details, insert/replace edits, and lazy resolve of
            // documentation/detail. Servers only send snippet insert
            // text and resolve data to clients that advertise these.
            completion: Some(CompletionClientCapabilities {
                context_support: Some(true),
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    commit_characters_support: Some(true),
                    documentation_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                    deprecated_support: Some(true),
                    preselect_support: Some(true),
                    insert_replace_support: Some(true),
                    label_details_support: Some(true),
                    resolve_support: Some(CompletionItemCapabilityResolveSupport {
                        properties: vec!["documentation".to_string(), "detail".to_string()],
                    }),
                    ..Default::default()
                }),
                completion_item_kind: Some(CompletionItemKindCapability {
                    value_set: Some(vec![
                        CompletionItemKind::TEXT,
                        CompletionItemKind::METHOD,
                        CompletionItemKind::FUNCTION,
                        CompletionItemKind::CONSTRUCTOR,
                        CompletionItemKind::FIELD,
                        CompletionItemKind::VARIABLE,
                        CompletionItemKind::CLASS,
                        CompletionItemKind::INTERFACE,
                        CompletionItemKind::MODULE,
                        CompletionItemKind::PROPERTY,
                        CompletionItemKind::UNIT,
                        CompletionItemKind::VALUE,
                        CompletionItemKind::ENUM,
                        CompletionItemKind::KEYWORD,
                        CompletionItemKind::SNIPPET,
                        CompletionItemKind::COLOR,
                        CompletionItemKind::FILE,
                        CompletionItemKind::REFERENCE,
                        CompletionItemKind::FOLDER,
                        CompletionItemKind::ENUM_MEMBER,
                        CompletionItemKind::CONSTANT,
                        CompletionItemKind::STRUCT,
                        CompletionItemKind::EVENT,
                        CompletionItemKind::OPERATOR,
                        CompletionItemKind::TYPE_PARAMETER,
                    ]),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(vec![PositionEncodingKind::UTF16]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Builds `InitializeParams` for Kestrel: no parent process (the iPad
/// cannot spawn one; the server runs remotely), the given workspace
/// folders, and Kestrel client info.
pub fn initialize_params(
    workspace_folders: Option<Vec<WorkspaceFolder>>,
    capabilities: ClientCapabilities,
) -> InitializeParams {
    InitializeParams {
        process_id: None,
        initialization_options: None,
        capabilities,
        trace: None,
        workspace_folders,
        client_info: Some(ClientInfo {
            name: "kestrel".to_string(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        }),
        locale: None,
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: None,
        },
        ..Default::default()
    }
}

/// A document selector matching any document (used by callers building
/// their own `InitializeParams`).
pub fn any_document_selector() -> Vec<DocumentFilter> {
    vec![DocumentFilter {
        language: None,
        scheme: None,
        pattern: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ServerRegistry;
    use crate::transport::LspTransport;
    use kestrel_syntax::Language;
    use std::path::Path;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{duplex, split, ReadHalf, WriteHalf};

    type ServerTransport =
        LspTransport<ReadHalf<tokio::io::DuplexStream>, WriteHalf<tokio::io::DuplexStream>>;

    #[derive(Default)]
    struct RecordingHandler {
        notifications: StdMutex<Vec<Notification>>,
        requests: StdMutex<Vec<ServerRequest>>,
        config: Value,
        answer_config: bool,
    }

    impl RecordingHandler {
        fn new(config: Value, answer_config: bool) -> Self {
            Self {
                config,
                answer_config,
                ..Default::default()
            }
        }
    }

    impl LspHandler for RecordingHandler {
        fn on_notification(&self, notification: &Notification) {
            self.notifications
                .lock()
                .unwrap()
                .push(notification.clone());
        }

        fn on_server_request(&self, request: &ServerRequest) -> Result<Option<Value>, LspError> {
            self.requests.lock().unwrap().push(request.clone());
            match request.method.as_str() {
                "workspace/configuration" if self.answer_config => {
                    workspace_configuration_response(&request.params, &self.config).map(Some)
                }
                "window/workDoneProgress/create" => Ok(Some(Value::Null)),
                _ => Err(rpc_method_not_found(request.method.clone())),
            }
        }
    }

    fn pair(handler: Arc<RecordingHandler>) -> (LspClient, ServerTransport) {
        let (client_side, server_side) = duplex(64 * 1024);
        let (cr, cw) = split(client_side);
        let (sr, sw) = split(server_side);
        let client = LspClient::new(cr, cw, handler);
        (client, LspTransport::new(sr, sw))
    }

    async fn next(server: &mut ServerTransport) -> Value {
        tokio::time::timeout(Duration::from_secs(5), server.recv())
            .await
            .expect("timed out waiting for client message")
            .unwrap()
            .expect("client closed stream")
    }

    /// Drives a server-side `initialize` handshake; returns the params
    /// the client sent. Runs inline (caller spawns it as a task).
    async fn server_initialize(server: &mut ServerTransport, capabilities: Value) -> Value {
        let req = next(server).await;
        assert_eq!(req["method"], "initialize", "server got: {req}");
        server
            .send(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "capabilities": capabilities,
                    "serverInfo": { "name": "fake-lsp", "version": "1.2.3" },
                },
            }))
            .await
            .unwrap();
        let initialized = next(server).await;
        assert_eq!(
            initialized["method"], "initialized",
            "server got: {initialized}"
        );
        req
    }

    async fn initialized_client(
        capabilities: Value,
    ) -> (
        LspClient,
        Arc<RecordingHandler>,
        tokio::task::JoinHandle<ServerTransport>,
    ) {
        let handler = Arc::new(RecordingHandler::default());
        let (client, mut server) = pair(handler.clone());
        let server_task = tokio::spawn(async move {
            server_initialize(&mut server, capabilities).await;
            server
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.initialize(
                initialize_params(
                    Some(vec![WorkspaceFolder {
                        uri: "file:///ws".parse().unwrap(),
                        name: "ws".to_string(),
                    }]),
                    default_client_capabilities(),
                ),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("initialize timed out")
        .unwrap();
        assert_eq!(result.server_info.as_ref().unwrap().name, "fake-lsp");
        let server = server_task.await.unwrap();
        let holder = tokio::spawn(async move { server });
        (client, handler, holder)
    }

    fn incremental_capabilities() -> Value {
        json!({
            "positionEncoding": "utf-16",
            "textDocumentSync": {
                "openClose": true,
                "change": 2,
                "save": { "includeText": true },
            },
            "hoverProvider": true,
        })
    }

    #[tokio::test]
    async fn lifecycle_negotiates_and_shuts_down_in_order() {
        let (client, _handler, server_task) = initialized_client(incremental_capabilities()).await;
        let negotiated = client.negotiated().await.unwrap();
        assert_eq!(negotiated.sync_kind, TextDocumentSyncKind::INCREMENTAL);
        assert!(negotiated.open_close);
        assert!(negotiated.save_include_text);
        assert_eq!(negotiated.position_encoding, PositionEncodingKind::UTF16);
        assert_eq!(client.state().await, ClientState::Ready);

        let log = Arc::new(StdMutex::new(Vec::<String>::new()));
        let mut server = server_task.await.unwrap();
        let log2 = log.clone();
        let server_task = tokio::spawn(async move {
            let shutdown = next(&mut server).await;
            assert_eq!(shutdown["method"], "shutdown");
            log2.lock().unwrap().push("shutdown".into());
            server
                .send(&json!({"jsonrpc": "2.0", "id": shutdown["id"], "result": null}))
                .await
                .unwrap();
            let exit = next(&mut server).await;
            assert_eq!(exit["method"], "exit");
            log2.lock().unwrap().push("exit".into());
            server
        });
        client.shutdown(Duration::from_secs(2)).await.unwrap();
        assert_eq!(client.state().await, ClientState::Exited);
        let _ = server_task.await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            ["shutdown".to_string(), "exit".to_string()]
        );
        assert_eq!(
            client
                .request("textDocument/hover", json!({}), Duration::from_secs(1))
                .await,
            Err(LspError::Closed)
        );
    }

    #[tokio::test]
    async fn requests_correlate_out_of_order_with_interleaved_notification() {
        let (client, handler, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let server_task = tokio::spawn(async move {
            let mut reqs = Vec::new();
            for _ in 0..3 {
                reqs.push(next(&mut server).await);
            }
            // Notification interleaved between request and responses.
            server
                .send(&json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": "file:///ws/a.rs", "diagnostics": [] },
                }))
                .await
                .unwrap();
            for (i, req) in reqs.iter().enumerate().rev() {
                server
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "echo": req["method"], "n": i },
                    }))
                    .await
                    .unwrap();
            }
            server
        });

        let mut handles = Vec::new();
        for method in [
            "textDocument/hover",
            "textDocument/completion",
            "textDocument/definition",
        ] {
            let client = client.clone();
            handles.push(tokio::spawn(async move {
                client
                    .request(method, json!({}), Duration::from_secs(5))
                    .await
                    .unwrap()
            }));
        }
        let mut results = Vec::new();
        for h in handles {
            results.push(h.await.unwrap());
        }
        let _ = server_task.await.unwrap();
        let methods: Vec<&str> = results.iter().filter_map(|r| r["echo"].as_str()).collect();
        assert_eq!(methods.len(), 3);
        // Wait (bounded) for the reader task to deliver the notification.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let delivered = {
                let notifs = handler.notifications.lock().unwrap();
                if notifs
                    .iter()
                    .any(|n| n.method == "textDocument/publishDiagnostics")
                {
                    true
                } else if tokio::time::Instant::now() >= deadline {
                    panic!("handler missed diagnostics: {notifs:?}");
                } else {
                    false
                }
            };
            if delivered {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn error_response_surfaces_rpc_error() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let server_task = tokio::spawn(async move {
            let req = next(&mut server).await;
            server
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32603, "message": "boom", "data": { "x": 1 } },
                }))
                .await
                .unwrap();
            server
        });
        let err = client
            .request("textDocument/hover", json!({}), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            LspError::Rpc {
                code: -32603,
                message: "boom".to_string(),
                data: Some(json!({ "x": 1 })),
            }
        );
        let _ = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_sends_cancel_request() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = oneshot::channel::<Value>();
        tokio::spawn(async move {
            let req = next(&mut server).await;
            // Never answer; expect $/cancelRequest with this id.
            let cancel = next(&mut server).await;
            let _ = done_tx.send(json!({"req": req, "cancel": cancel}));
            server
        });
        let err = client
            .request("slow/method", json!({}), Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(
            matches!(err, LspError::Timeout { ref method, .. } if method == "slow/method"),
            "{err:?}"
        );
        let seen = tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen["cancel"]["method"], "$/cancelRequest");
        assert_eq!(seen["cancel"]["params"]["id"], seen["req"]["id"]);
    }

    #[tokio::test]
    async fn manual_cancel_resolves_receiver_and_notifies_server() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = oneshot::channel::<String>();
        tokio::spawn(async move {
            let _req = next(&mut server).await;
            let cancel = next(&mut server).await;
            let _ = done_tx.send(cancel["method"].as_str().unwrap_or("").to_string());
            server
        });
        let (id, rx) = client.send_request("slow/method", json!({})).await.unwrap();
        client.cancel(&id).await.unwrap();
        let err = rx.await.unwrap().unwrap_err();
        assert_eq!(err, LspError::Cancelled { id });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), done_rx)
                .await
                .unwrap()
                .unwrap(),
            "$/cancelRequest"
        );
    }

    #[tokio::test]
    async fn server_requests_are_answered_and_unknown_methods_rejected() {
        let handler = Arc::new(RecordingHandler::new(
            json!({ "editor": { "fontSize": 14 } }),
            true,
        ));
        let (client, mut server) = pair(handler.clone());
        let (done_tx, done_rx) = oneshot::channel::<Vec<Value>>();
        tokio::spawn(async move {
            let init = next(&mut server).await;
            server
                .send(&json!({
                    "jsonrpc": "2.0", "id": init["id"],
                    "result": { "capabilities": { "textDocumentSync": 2 } },
                }))
                .await
                .unwrap();
            let _ = next(&mut server).await; // initialized
            server
                .send(&json!({
                    "jsonrpc": "2.0", "id": "srv-1",
                    "method": "workspace/configuration",
                    "params": { "items": [
                        { "section": "editor.fontSize" },
                        { "section": "missing.path" },
                    ] },
                }))
                .await
                .unwrap();
            let config_reply = next(&mut server).await;
            server
                .send(&json!({
                    "jsonrpc": "2.0", "id": 99,
                    "method": "client/registerCapability",
                    "params": { "registrations": [] },
                }))
                .await
                .unwrap();
            let unknown_reply = next(&mut server).await;
            let _ = done_tx.send(vec![config_reply, unknown_reply]);
            server
        });
        client
            .initialize(
                initialize_params(None, default_client_capabilities()),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let replies = tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replies[0]["id"], "srv-1");
        assert_eq!(replies[0]["result"], json!([14, null]));
        assert_eq!(replies[1]["id"], 99);
        assert_eq!(replies[1]["error"]["code"], ERROR_METHOD_NOT_FOUND);
        assert_eq!(handler.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn document_sync_incremental_tracks_versions() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = oneshot::channel::<Vec<Value>>();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..5 {
                seen.push(next(&mut server).await);
            }
            let _ = done_tx.send(seen);
            server
        });
        let uri = "file:///ws/main.rs";
        client
            .did_open(uri, "rust", 1, "fn main() {}\n".into())
            .await
            .unwrap();
        assert_eq!(
            client.did_open(uri, "rust", 1, "x".into()).await,
            Err(LspError::DocumentAlreadyOpen(uri.to_string()))
        );
        client
            .did_change(
                uri,
                vec![TextDocumentContentChangeEvent {
                    range: Some(lsp_types::Range {
                        start: lsp_types::Position {
                            line: 0,
                            character: 0,
                        },
                        end: lsp_types::Position {
                            line: 0,
                            character: 2,
                        },
                    }),
                    range_length: None,
                    text: "fn".into(),
                }],
            )
            .await
            .unwrap();
        client
            .did_change_full(uri, "fn main() { println!(); }\n".into())
            .await
            .unwrap();
        assert_eq!(client.document_version(uri).await, Some(3));
        client
            .did_save(uri, Some("fn main() { println!(); }\n".into()))
            .await
            .unwrap();
        client.did_close(uri).await.unwrap();
        assert!(!client.is_open(uri).await);
        assert_eq!(
            client.did_change_full(uri, "too late".into()).await,
            Err(LspError::DocumentNotOpen(uri.to_string()))
        );
        let seen = tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen[0]["method"], "textDocument/didOpen");
        assert_eq!(seen[0]["params"]["textDocument"]["version"], 1);
        assert_eq!(seen[1]["method"], "textDocument/didChange");
        assert_eq!(seen[1]["params"]["textDocument"]["version"], 2);
        assert_eq!(
            seen[1]["params"]["contentChanges"][0]["range"]["start"]["character"],
            0
        );
        assert_eq!(seen[2]["params"]["textDocument"]["version"], 3);
        assert!(seen[2]["params"]["contentChanges"][0]
            .get("range")
            .is_none());
        assert_eq!(seen[3]["method"], "textDocument/didSave");
        assert_eq!(seen[3]["params"]["text"], "fn main() { println!(); }\n");
        assert_eq!(seen[4]["method"], "textDocument/didClose");
    }

    #[tokio::test]
    async fn full_sync_coalesces_to_last_full_change() {
        let caps = json!({ "textDocumentSync": 1 });
        let (client, _h, server_task) = initialized_client(caps).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = oneshot::channel::<Vec<Value>>();
        tokio::spawn(async move {
            let open = next(&mut server).await;
            let change = next(&mut server).await;
            let _ = done_tx.send(vec![open, change]);
            server
        });
        let uri = "file:///ws/a.py";
        client
            .did_open(uri, "python", 7, "x = 1\n".into())
            .await
            .unwrap();
        let ranged = TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            }),
            range_length: None,
            text: "BAD".into(),
        };
        // Ranged-only change against a full-sync server is rejected locally.
        assert!(matches!(
            client.did_change(uri, vec![ranged.clone()]).await,
            Err(LspError::InvalidChange(_))
        ));
        client
            .did_change(
                uri,
                vec![
                    ranged,
                    TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: "x = 2\n".into(),
                    },
                ],
            )
            .await
            .unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .unwrap()
            .unwrap();
        let changes = &seen[1]["params"]["contentChanges"];
        assert_eq!(changes.as_array().unwrap().len(), 1);
        assert_eq!(changes[0]["text"], "x = 2\n");
        assert_eq!(seen[1]["params"]["textDocument"]["version"], 8);
    }

    #[tokio::test]
    async fn requests_before_initialize_and_double_initialize_fail() {
        let handler = Arc::new(RecordingHandler::default());
        let (client, mut server) = pair(handler);
        assert_eq!(
            client
                .request("textDocument/hover", json!({}), Duration::from_secs(1))
                .await,
            Err(LspError::NotReady {
                state: ClientState::Uninitialized
            })
        );
        assert!(matches!(
            client
                .notify("workspace/didChangeConfiguration", json!({}))
                .await,
            Err(LspError::NotReady { .. })
        ));
        let server_task = tokio::spawn(async move {
            server_initialize(&mut server, incremental_capabilities()).await;
            server
        });
        client
            .initialize(
                initialize_params(None, default_client_capabilities()),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(matches!(
            client
                .initialize(
                    initialize_params(None, default_client_capabilities()),
                    Duration::from_secs(1)
                )
                .await,
            Err(LspError::InvalidState(_))
        ));
        let _ = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn server_eof_fails_pending_requests() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        tokio::spawn(async move {
            let _req = next(&mut server).await;
            // Drop the transport: clean EOF with a request outstanding.
            drop(server);
        });
        let err = client
            .request("textDocument/hover", json!({}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::ConnectionClosed(_)), "{err:?}");
        assert_eq!(client.state().await, ClientState::Exited);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn shutdown_timeout_still_sends_exit() {
        let (client, _h, server_task) = initialized_client(incremental_capabilities()).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = oneshot::channel::<String>();
        tokio::spawn(async move {
            let shutdown = next(&mut server).await;
            assert_eq!(shutdown["method"], "shutdown");
            // Deliberately never respond to shutdown. The client first
            // sends $/cancelRequest for the timed-out id, then exit.
            let mut saw_cancel = false;
            let exit_method = loop {
                let msg = next(&mut server).await;
                match msg["method"].as_str() {
                    Some("$/cancelRequest") => saw_cancel = true,
                    Some(m) => break m.to_string(),
                    None => break String::new(),
                }
            };
            assert!(saw_cancel, "expected $/cancelRequest before exit");
            let _ = done_tx.send(exit_method);
            server
        });
        let err = client
            .shutdown(Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::Timeout { .. }), "{err:?}");
        assert_eq!(client.state().await, ClientState::Exited);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), done_rx)
                .await
                .unwrap()
                .unwrap(),
            "exit"
        );
    }

    #[test]
    fn negotiate_position_encoding_fallbacks() {
        let offered = vec![PositionEncodingKind::UTF16];
        assert_eq!(
            negotiate_position_encoding(&offered, None),
            PositionEncodingKind::UTF16
        );
        // Server picked an encoding the client never offered: fall back.
        assert_eq!(
            negotiate_position_encoding(&offered, Some(&PositionEncodingKind::UTF8),),
            PositionEncodingKind::UTF16
        );
        let offered_utf8 = vec![PositionEncodingKind::UTF8, PositionEncodingKind::UTF16];
        assert_eq!(
            negotiate_position_encoding(&offered_utf8, Some(&PositionEncodingKind::UTF8)),
            PositionEncodingKind::UTF8
        );
    }

    #[test]
    fn workspace_configuration_resolves_sections() {
        let config = json!({ "editor": { "fontSize": 13 }, "null_section": null });
        let params = json!({ "items": [
            { "section": "editor.fontSize" },
            { "section": "editor" },
            { "section": "nope" },
            {},
            { "section": "" },
            { "section": "null_section.deep" },
        ] });
        let out = workspace_configuration_response(&params, &config).unwrap();
        assert_eq!(
            out,
            json!([13, { "fontSize": 13 }, null, config, config, null])
        );
        assert!(matches!(
            workspace_configuration_response(&json!({}), &config),
            Err(LspError::Rpc {
                code: ERROR_INVALID_PARAMS,
                ..
            })
        ));
    }

    #[test]
    fn classify_never_panics_and_tolerates_shapes() {
        let samples = [
            json!(null),
            json!([]),
            json!({}),
            json!({"id": 1}),
            json!({"id": null, "result": 1}),
            json!({"method": "m"}),
            json!({"method": "m", "id": 2.5}),
            json!({"id": "x", "error": {}}),
            json!({"id": 1, "result": null}),
        ];
        for s in &samples {
            let _ = classify(s);
        }
        assert!(matches!(
            classify(&json!({"id": 1, "result": null})),
            Ok(Inbound::Response { .. })
        ));
    }

    #[test]
    fn default_capabilities_offer_utf16_only() {
        let caps = default_client_capabilities();
        let encodings = caps.general.unwrap().position_encodings.unwrap();
        assert_eq!(encodings, vec![PositionEncodingKind::UTF16]);
    }

    #[test]
    fn session_handler_answers_configuration_and_acks_progress() {
        // Issue #257: a Java plan's handler must serve jdtls's
        // workspace/configuration (incl. the automatic build-import
        // default) and ack dynamic-registration requests.
        let plan = ServerRegistry::builtin()
            .for_language(Language::Java)
            .unwrap()
            .build_launch(None, Some(Path::new("/ws/aoc")))
            .unwrap();
        let handler = SessionHandler::from_plan(&plan, Arc::new(|_| None));

        let config_req = ServerRequest {
            id: RequestKey::Number(7),
            method: "workspace/configuration".to_string(),
            params: json!({ "items": [
                { "section": "java.configuration" },
                { "section": "java.format" },
            ] }),
        };
        let result = handler.on_server_request(&config_req).unwrap().unwrap();
        assert_eq!(result[0]["updateBuildConfiguration"], "automatic");
        assert_eq!(result[1]["enabled"], true);

        for method in [
            "window/workDoneProgress/create",
            "client/registerCapability",
        ] {
            let req = ServerRequest {
                id: RequestKey::Number(8),
                method: method.to_string(),
                params: json!({}),
            };
            assert_eq!(handler.on_server_request(&req).unwrap(), Some(Value::Null));
        }

        let unknown = ServerRequest {
            id: RequestKey::Text("srv-1".to_string()),
            method: "java/unknown".to_string(),
            params: Value::Null,
        };
        assert_eq!(
            handler.on_server_request(&unknown),
            Err(rpc_method_not_found("java/unknown".to_string()))
        );
    }

    #[test]
    fn session_handler_routes_publish_diagnostics_into_store() {
        let plan = ServerRegistry::builtin()
            .for_language(Language::Java)
            .unwrap()
            .build_launch(None, Some(Path::new("/ws/aoc")))
            .unwrap();
        let uri = "file:///ws/aoc/Day01.java";
        let buffers: Arc<BufferProvider> = Arc::new(move |u: &str| {
            (u == uri).then(|| Buffer::from_text("class Day01 { int x }\n"))
        });
        let handler = SessionHandler::from_plan(&plan, buffers);

        let params = json!({
            "uri": uri,
            "diagnostics": [{
                "range": {
                    "start": { "line": 0, "character": 20 },
                    "end": { "line": 0, "character": 21 },
                },
                "severity": 1,
                "message": "';' expected",
            }],
        });
        assert!(handler.apply_diagnostics(&params));
        let store = handler.diagnostics();
        let guard = store.lock().unwrap();
        let stored = guard.stored(uri);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].diagnostic.message, "';' expected");
        assert_eq!(guard.counts_for(uri).errors, 1);
        drop(guard);

        // Unknown document / malformed params: dropped, not stored.
        assert!(!handler.apply_diagnostics(&json!({
            "uri": "file:///ws/aoc/Other.java",
            "diagnostics": [],
        })));
        assert!(!handler.apply_diagnostics(&json!({})));

        // The notification path does the same routing.
        handler.on_notification(&Notification {
            method: "textDocument/publishDiagnostics".to_string(),
            params: json!({ "uri": uri, "diagnostics": [] }),
        });
        assert_eq!(handler.diagnostics().lock().unwrap().stored(uri).len(), 0);
    }

    #[test]
    fn session_handler_notification_log_is_bounded() {
        let handler = SessionHandler::new(json!({}), Arc::new(|_| None));
        for i in 0..(MAX_SESSION_NOTIFICATIONS + 44) {
            handler.on_notification(&Notification {
                method: "window/logMessage".to_string(),
                params: json!({ "n": i }),
            });
        }
        let log = handler.notifications();
        assert_eq!(log.len(), MAX_SESSION_NOTIFICATIONS);
        assert_eq!(log[0].params["n"], 44);
        assert_eq!(
            log[log.len() - 1].params["n"],
            MAX_SESSION_NOTIFICATIONS + 43
        );
    }

    #[test]
    fn default_capabilities_advertise_navigation() {
        let caps = default_client_capabilities();
        let td = caps.text_document.as_ref().unwrap();
        let hover = td.hover.as_ref().unwrap();
        assert_eq!(
            hover.content_format.as_deref(),
            Some([MarkupKind::Markdown, MarkupKind::PlainText].as_slice())
        );
        let sig = td.signature_help.as_ref().unwrap();
        assert_eq!(sig.context_support, Some(true));
        assert_eq!(
            sig.signature_information
                .as_ref()
                .and_then(|s| s.active_parameter_support),
            Some(true)
        );
        for goto in [
            &td.definition,
            &td.declaration,
            &td.type_definition,
            &td.implementation,
        ] {
            let goto = goto.as_ref().unwrap();
            assert_eq!(goto.link_support, Some(true));
        }
        assert_eq!(
            td.document_symbol
                .as_ref()
                .and_then(|d| d.hierarchical_document_symbol_support),
            Some(true)
        );
        let rename = td.rename.as_ref().unwrap();
        assert_eq!(rename.prepare_support, Some(true));
        assert_eq!(rename.honors_change_annotations, Some(true));

        let ws = caps.workspace.as_ref().unwrap();
        // applyEdit requests are not supported (rename returns edits
        // as results), so it must stay unset.
        assert_eq!(ws.apply_edit, None);
        let edit = ws.workspace_edit.as_ref().unwrap();
        assert_eq!(edit.document_changes, Some(true));
        assert_eq!(
            edit.resource_operations.as_deref(),
            Some(
                [
                    ResourceOperationKind::Create,
                    ResourceOperationKind::Rename,
                    ResourceOperationKind::Delete,
                ]
                .as_slice()
            )
        );
        assert!(ws.symbol.is_some());
    }
}
