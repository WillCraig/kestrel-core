//! LSP client: JSON-RPC framing, request routing and capability handling.
//!
//! Three layers:
//!
//! * [`transport`] — hardened LSP base-protocol framing over any
//!   `AsyncRead`/`AsyncWrite` pair, plus a streaming [`transport::FrameDecoder`].
//! * [`client`] — [`LspClient`]: `initialize`/`initialized`/`shutdown`/`exit`
//!   lifecycle with capability negotiation, request/response correlation
//!   by id with cancellation and timeouts, server-request and
//!   notification handlers, and versioned document sync
//!   (`didOpen`/`didChange`/`didSave`/`didClose`), built on `lsp-types`.
//! * [`navigation`] — [`navigation::NavigationService`]: go-to
//!   definition/declaration/typeDefinition/implementation, references,
//!   hover (as markdown), signature help, document/workspace symbols,
//!   and rename (`prepareRename` plus a validated
//!   [`navigation::WorkspaceEditPlan`] application model), gated on
//!   the server capabilities negotiated at `initialize`.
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
pub mod navigation;
pub mod transport;

pub use client::{
    any_document_selector, default_client_capabilities, initialize_params,
    negotiate_position_encoding, rpc_method_not_found, workspace_configuration_response,
    ClientState, LspClient, LspError, LspHandler, NegotiatedCapabilities, Notification,
    NullHandler, RequestKey, ServerRequest, DEFAULT_INITIALIZE_TIMEOUT, DEFAULT_REQUEST_TIMEOUT,
    DEFAULT_SHUTDOWN_TIMEOUT, ERROR_INVALID_PARAMS, ERROR_METHOD_NOT_FOUND,
    ERROR_REQUEST_CANCELLED, MAX_PENDING_REQUESTS,
};
pub use navigation::{
    active_parameter, active_signature, normalize_document_symbols, normalize_goto_response,
    normalize_workspace_symbols, parameter_label_text, provider_supported, ClientNavigationService,
    DocumentEditPlan, DocumentSymbolNode, HoverInfo, LspRequester, NavigationError,
    NavigationFeature, NavigationService, NavigationTarget, PlannedOperation, PlannedTextEdit,
    PrepareRenameInfo, WorkspaceEditPlan, WorkspaceSymbolInfo,
};
pub use transport::{
    decode_message, encode_bytes, encode_message, request, FrameDecoder, FrameError, LspTransport,
    MessageReader, MessageWriter, TransportError, MAX_BODY_BYTES, MAX_HEADER_BYTES,
};
