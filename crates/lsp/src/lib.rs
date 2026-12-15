//! LSP client: JSON-RPC framing, request routing and capability handling.
//!
//! Six layers:
//!
//! * [`transport`] — hardened LSP base-protocol framing over any
//!   `AsyncRead`/`AsyncWrite` pair, plus a streaming [`transport::FrameDecoder`].
//! * [`registry`] — which server to launch per language on the remote
//!   host: command candidates, root detection, `initializationOptions`,
//!   settings passthrough, and the crash-restart health policy.
//! * [`client`] — [`LspClient`]: `initialize`/`initialized`/`shutdown`/`exit`
//!   lifecycle with capability negotiation, request/response correlation
//!   by id with cancellation and timeouts, server-request and
//!   notification handlers, and versioned document sync
//!   (`didOpen`/`didChange`/`didSave`/`didClose`), built on `lsp-types`.
//! * [`remote`] — [`RemoteLspTransport`]: the same client over a
//!   language server spawned by the `kestrel-remote` daemon, piping LSP
//!   bytes inside protocol frames with optional client↔remote URI
//!   mapping ([`UriMapping`]).
//! * [`completion`] — trigger policy, a session that re-filters server
//!   items locally per keystroke (with `isIncomplete` refresh and lazy
//!   `completionItem/resolve`), and the snippet parser/expander.
//! * [`navigation`] — [`navigation::NavigationService`]: go-to
//!   definition/declaration/typeDefinition/implementation, references,
//!   hover (as markdown), signature help, document/workspace symbols,
//!   and rename (`prepareRename` plus a validated
//!   [`navigation::WorkspaceEditPlan`] application model), gated on
//!   the server capabilities negotiated at `initialize`.
//! * [`diagnostics`] — the per-document diagnostics store: push and
//!   pull reports converted from UTF-16 ranges to buffer anchors, with
//!   stale-version rejection, severity counts, and range/navigation
//!   queries.
//!
//! ```
//! use kestrel_lsp::{decode_message, encode_message};
//!
//! let framed = encode_message("{\"jsonrpc\":\"2.0\",\"id\":1}");
//! let (body, consumed) = decode_message(&framed).unwrap().unwrap();
//! assert_eq!(body, "{\"jsonrpc\":\"2.0\",\"id\":1}");
//! assert_eq!(consumed, framed.len());
//! ```

pub mod client;
pub mod completion;
pub mod diagnostics;
pub mod navigation;
pub mod registry;
pub mod remote;
pub mod transport;

pub use completion::{
    completion_params, expand_item, expand_snippet, fetch_completion, filter_text,
    CompletionInsertion, CompletionMatch, CompletionOptionsProvider, CompletionSession,
    CompletionTrigger, ExpandedSnippet, QueryOutcome, Snippet, SnippetNode, TabStop, TriggerPolicy,
    DEFAULT_COMPLETION_LIMIT,
};

pub use client::{
    any_document_selector, default_client_capabilities, initialize_params,
    negotiate_position_encoding, rpc_method_not_found, workspace_configuration_response,
    BufferProvider, ClientState, LspClient, LspError, LspHandler, NegotiatedCapabilities,
    Notification, NullHandler, RequestKey, ServerRequest, SessionHandler,
    DEFAULT_INITIALIZE_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, DEFAULT_SHUTDOWN_TIMEOUT,
    ERROR_INVALID_PARAMS, ERROR_METHOD_NOT_FOUND, ERROR_REQUEST_CANCELLED, MAX_PENDING_REQUESTS,
    MAX_SESSION_NOTIFICATIONS,
};
pub use diagnostics::{
    ApplyOutcome, DiagnosticsError, DiagnosticsStore, ResolvedDiagnostic, Severity, SeverityCounts,
    StoredDiagnostic, MAX_DIAGNOSTICS_PER_DOCUMENT, PUBLISH_DIAGNOSTICS_METHOD,
};
pub use navigation::{
    active_parameter, active_signature, normalize_document_symbols, normalize_goto_response,
    normalize_workspace_symbols, parameter_label_text, provider_supported, ClientNavigationService,
    DocumentEditPlan, DocumentSymbolNode, HoverInfo, LspRequester, NavigationError,
    NavigationFeature, NavigationService, NavigationTarget, PlannedOperation, PlannedTextEdit,
    PrepareRenameInfo, WorkspaceEditPlan, WorkspaceSymbolInfo,
};
pub use registry::{
    find_root, LaunchPlan, ProbeRequest, RestartDecision, RestartPolicy, ServerAvailability,
    ServerDefinition, ServerHealth, ServerHealthTracker, ServerRegistry, PROBE_OUTPUT_PREFIX,
};
pub use remote::{
    file_uri_to_path, path_to_file_uri, RemoteLspChannel, RemoteLspOptions, RemoteLspTransport,
    RemoteTransportError, UriMapping, Utf8ChunkEncoder,
};
pub use transport::{
    decode_message, encode_bytes, encode_message, request, FrameDecoder, FrameError, LspTransport,
    MessageReader, MessageWriter, TransportError, MAX_BODY_BYTES, MAX_HEADER_BYTES,
};
