//! Navigation requests: definition, references, hover, symbols, rename.
//!
//! [`NavigationService`] runs over any [`LspRequester`] — in production
//! an [`LspClient`] talking to a (possibly remote) server, in tests a
//! fake transport or the fake server in this module. It deliberately
//! does not depend on the language-server registry (issue #41): callers
//! hand it the transport and, optionally, the negotiated
//! [`ServerCapabilities`] from `initialize`; when capabilities are
//! supplied they gate requests locally, and a server replying
//! `-32601` (method not found) is mapped to the same
//! [`NavigationError::Unsupported`] outcome.
//!
//! Results are normalized into UI-presentable types rather than raw
//! `lsp-types` unions:
//!
//! * every go-to flavour (`definition`, `declaration`,
//!   `typeDefinition`, `implementation`) becomes `Vec<NavigationTarget>`
//!   merging the single-`Location`, `Location[]` and `LocationLink[]`
//!   wire shapes (`null` becomes an empty list);
//! * hover becomes markdown text ([`HoverInfo`]), with language-tagged
//!   code demoted to fenced blocks and arrays joined;
//! * document symbols become one tree type whether the server sent the
//!   flat `SymbolInformation[]` or hierarchical `DocumentSymbol[]`
//!   shape ([`DocumentSymbolNode`]);
//! * `rename` returns a [`WorkspaceEditPlan`]: the server's
//!   `WorkspaceEdit` validated (ranges well-formed, edits
//!   non-overlapping, annotation ids resolvable) and with each
//!   document's edits sorted into reverse document order, which is
//!   the order the editor must apply them in. Applying the plan to
//!   buffers is the editor's job; this crate only models it.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use lsp_types::{
    AnnotatedTextEdit, ChangeAnnotation, ChangeAnnotationIdentifier, DeclarationCapability,
    DocumentChangeOperation, DocumentChanges, DocumentSymbol, DocumentSymbolParams,
    DocumentSymbolResponse, GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents,
    HoverParams, HoverProviderCapability, ImplementationProviderCapability, Location, LocationLink,
    MarkedString, MarkupKind, OneOf, OptionalVersionedTextDocumentIdentifier, ParameterInformation,
    ParameterLabel, PartialResultParams, Position, PrepareRenameResponse, ReferenceContext,
    ReferenceParams, RenameParams, ResourceOp, ServerCapabilities, SignatureHelp,
    SignatureHelpContext, SignatureHelpParams, SignatureInformation, SymbolInformation, SymbolKind,
    SymbolTag, TextDocumentEdit, TextDocumentIdentifier, TextDocumentPositionParams, TextEdit,
    TypeDefinitionProviderCapability, Uri, WorkDoneProgressParams, WorkspaceEdit,
    WorkspaceLocation, WorkspaceSymbol, WorkspaceSymbolParams, WorkspaceSymbolResponse,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::client::{LspClient, LspError, ERROR_METHOD_NOT_FOUND};

/// Something that can send one LSP request and await its raw result.
///
/// This is the small seam between navigation and any concrete session:
/// [`LspClient`] is the production implementation, tests substitute a
/// fake, and the server registry (issue #41) can hand in a client it
/// launched without this module knowing how it was started.
pub trait LspRequester: Send + Sync + 'static {
    /// Sends `method` with `params` and resolves with the raw `result`
    /// value (which may be `null`).
    fn request_value<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, LspError>> + Send + 'a>>;
}

impl LspRequester for LspClient {
    fn request_value<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, LspError>> + Send + 'a>> {
        let this = self.clone();
        Box::pin(async move { this.request(method, params, timeout).await })
    }
}

impl<T: LspRequester + ?Sized> LspRequester for Arc<T> {
    fn request_value<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, LspError>> + Send + 'a>> {
        let this = Arc::clone(self);
        Box::pin(async move { LspRequester::request_value(&*this, method, params, timeout).await })
    }
}

/// A navigation feature, with its wire method name.
///
/// The exhaustive matches in this module mean a new variant cannot be
/// added silently: gating and the method name must be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationFeature {
    /// `textDocument/definition`
    Definition,
    /// `textDocument/declaration`
    Declaration,
    /// `textDocument/typeDefinition`
    TypeDefinition,
    /// `textDocument/implementation`
    Implementation,
    /// `textDocument/references`
    References,
    /// `textDocument/hover`
    Hover,
    /// `textDocument/signatureHelp`
    SignatureHelp,
    /// `textDocument/documentSymbol`
    DocumentSymbol,
    /// `workspace/symbol`
    WorkspaceSymbol,
    /// `textDocument/rename`
    Rename,
    /// `textDocument/prepareRename`
    PrepareRename,
}

impl NavigationFeature {
    /// The LSP method that implements this feature.
    pub fn method(self) -> &'static str {
        match self {
            NavigationFeature::Definition => "textDocument/definition",
            NavigationFeature::Declaration => "textDocument/declaration",
            NavigationFeature::TypeDefinition => "textDocument/typeDefinition",
            NavigationFeature::Implementation => "textDocument/implementation",
            NavigationFeature::References => "textDocument/references",
            NavigationFeature::Hover => "textDocument/hover",
            NavigationFeature::SignatureHelp => "textDocument/signatureHelp",
            NavigationFeature::DocumentSymbol => "textDocument/documentSymbol",
            NavigationFeature::WorkspaceSymbol => "workspace/symbol",
            NavigationFeature::Rename => "textDocument/rename",
            NavigationFeature::PrepareRename => "textDocument/prepareRename",
        }
    }
}

impl fmt::Display for NavigationFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.method())
    }
}

/// Why a navigation request could not be completed.
#[derive(Debug, Clone, PartialEq)]
pub enum NavigationError {
    /// The server did not advertise the feature (locally known from
    /// its capabilities, or it replied method-not-found).
    Unsupported {
        /// Feature that is unsupported.
        feature: NavigationFeature,
        /// Human-readable reason.
        reason: String,
    },
    /// The underlying LSP session failed (timeout, closed, RPC error
    /// other than method-not-found).
    Lsp(LspError),
    /// A document URI string could not be parsed.
    InvalidUri(String),
    /// A rename target name is empty or contains whitespace/control
    /// characters, so it cannot be an identifier in any supported
    /// language. The server is the authority on validity; this only
    /// rejects names that could never be accepted.
    InvalidName(String),
    /// The server returned a `WorkspaceEdit` that cannot be applied
    /// as modelled (inverted/overlapping ranges, dangling change
    /// annotation).
    InvalidWorkspaceEdit(String),
    /// A response did not deserialize into the expected typed shape.
    Deserialization {
        /// Feature whose response failed.
        feature: NavigationFeature,
        /// Deserialization error message.
        message: String,
    },
    /// Request parameters could not be serialized.
    Serialization(String),
}

impl fmt::Display for NavigationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NavigationError::Unsupported { feature, reason } => {
                write!(f, "{feature} is not supported by this server: {reason}")
            }
            NavigationError::Lsp(e) => write!(f, "{e}"),
            NavigationError::InvalidUri(u) => write!(f, "invalid URI: {u}"),
            NavigationError::InvalidName(n) => write!(f, "invalid new name: {n:?}"),
            NavigationError::InvalidWorkspaceEdit(m) => {
                write!(f, "invalid workspace edit: {m}")
            }
            NavigationError::Deserialization { feature, message } => {
                write!(f, "{feature} response could not be read: {message}")
            }
            NavigationError::Serialization(m) => write!(f, "serialization failed: {m}"),
        }
    }
}

impl std::error::Error for NavigationError {}

impl From<LspError> for NavigationError {
    fn from(e: LspError) -> Self {
        NavigationError::Lsp(e)
    }
}

fn map_lsp_error(feature: NavigationFeature, e: LspError) -> NavigationError {
    match e {
        LspError::Rpc {
            code: ERROR_METHOD_NOT_FOUND,
            ..
        } => NavigationError::Unsupported {
            feature,
            reason: "server replied method not found".to_string(),
        },
        other => NavigationError::Lsp(other),
    }
}

fn bool_or_options<T>(provider: &Option<OneOf<bool, T>>) -> bool {
    match provider {
        Some(OneOf::Left(true)) | Some(OneOf::Right(_)) => true,
        Some(OneOf::Left(false)) | None => false,
    }
}

/// Whether `capabilities` advertises `feature`.
///
/// A provider given as bare `false` (or absent) is unsupported; an
/// options object counts as supported. `PrepareRename` rides on the
/// rename provider: the `prepareProvider` flag only distinguishes the
/// options form, and a bare-`true` rename provider is not proof that
/// `prepareRename` is absent — worst case the server answers
/// method-not-found, which is mapped to `Unsupported` like any gate.
pub fn provider_supported(caps: &ServerCapabilities, feature: NavigationFeature) -> bool {
    match feature {
        NavigationFeature::Hover => match &caps.hover_provider {
            Some(HoverProviderCapability::Simple(b)) => *b,
            Some(HoverProviderCapability::Options(_)) => true,
            None => false,
        },
        NavigationFeature::SignatureHelp => caps.signature_help_provider.is_some(),
        NavigationFeature::Definition => bool_or_options(&caps.definition_provider),
        NavigationFeature::TypeDefinition => match &caps.type_definition_provider {
            Some(TypeDefinitionProviderCapability::Simple(b)) => *b,
            Some(TypeDefinitionProviderCapability::Options(_)) => true,
            None => false,
        },
        NavigationFeature::Implementation => match &caps.implementation_provider {
            Some(ImplementationProviderCapability::Simple(b)) => *b,
            Some(ImplementationProviderCapability::Options(_)) => true,
            None => false,
        },
        NavigationFeature::Declaration => match &caps.declaration_provider {
            Some(DeclarationCapability::Simple(b)) => *b,
            Some(DeclarationCapability::RegistrationOptions(_))
            | Some(DeclarationCapability::Options(_)) => true,
            None => false,
        },
        NavigationFeature::References => bool_or_options(&caps.references_provider),
        NavigationFeature::DocumentSymbol => bool_or_options(&caps.document_symbol_provider),
        NavigationFeature::WorkspaceSymbol => bool_or_options(&caps.workspace_symbol_provider),
        NavigationFeature::Rename | NavigationFeature::PrepareRename => {
            bool_or_options(&caps.rename_provider)
        }
    }
}

fn parse_uri(uri: &str) -> Result<Uri, NavigationError> {
    Uri::from_str(uri).map_err(|_| NavigationError::InvalidUri(uri.to_string()))
}

fn text_document_position(
    uri: &str,
    position: Position,
) -> Result<TextDocumentPositionParams, NavigationError> {
    Ok(TextDocumentPositionParams {
        text_document: TextDocumentIdentifier {
            uri: parse_uri(uri)?,
        },
        position,
    })
}

/// One go-to target: the merge of `Location` and `LocationLink`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationTarget {
    /// Document containing the target.
    pub uri: Uri,
    /// Full range enclosing the target (for a plain `Location` this is
    /// the same as `target_selection_range`).
    pub target_range: lsp_types::Range,
    /// Range to select/reveal inside the target document.
    pub target_selection_range: lsp_types::Range,
    /// Range in the *origin* document this link came from, when the
    /// server supplied links. The UI underlines this span at the
    /// invocation site.
    pub origin_selection_range: Option<lsp_types::Range>,
}

impl NavigationTarget {
    /// Builds a target from a plain `Location`.
    pub fn from_location(location: Location) -> Self {
        Self {
            uri: location.uri,
            target_range: location.range,
            target_selection_range: location.range,
            origin_selection_range: None,
        }
    }

    /// Builds a target from a `LocationLink`.
    pub fn from_link(link: LocationLink) -> Self {
        Self {
            uri: link.target_uri,
            target_range: link.target_range,
            target_selection_range: link.target_selection_range,
            origin_selection_range: link.origin_selection_range,
        }
    }

    /// The range to select in the target document.
    pub fn selection_range(&self) -> lsp_types::Range {
        self.target_selection_range
    }

    /// This target as a plain `Location` over its selection range.
    pub fn to_location(&self) -> Location {
        Location {
            uri: self.uri.clone(),
            range: self.target_selection_range,
        }
    }
}

/// Normalizes any go-to response shape, preserving order.
pub fn normalize_goto_response(response: GotoDefinitionResponse) -> Vec<NavigationTarget> {
    match response {
        GotoDefinitionResponse::Scalar(location) => vec![NavigationTarget::from_location(location)],
        GotoDefinitionResponse::Array(locations) => locations
            .into_iter()
            .map(NavigationTarget::from_location)
            .collect(),
        GotoDefinitionResponse::Link(links) => {
            links.into_iter().map(NavigationTarget::from_link).collect()
        }
    }
}

/// Hover content rendered as markdown for presentation.
///
/// Plain-text content is passed through unchanged (the UI renders it
/// verbatim); language-tagged code becomes a fenced code block; an
/// array of parts is joined with a blank line between parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverInfo {
    /// Markdown (or verbatim plain text) to display.
    pub markdown: String,
    /// Range in the document the hover describes, when supplied.
    pub range: Option<lsp_types::Range>,
}

fn marked_string_markdown(marked: &MarkedString) -> String {
    match marked {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString(ls) => {
            if ls.value.ends_with('\n') {
                format!("```{}\n{}```", ls.language, ls.value)
            } else {
                format!("```{}\n{}\n```", ls.language, ls.value)
            }
        }
    }
}

impl HoverInfo {
    /// Converts a wire `Hover` into display markdown.
    pub fn from_hover(hover: Hover) -> Self {
        let markdown = match &hover.contents {
            HoverContents::Scalar(marked) => marked_string_markdown(marked),
            HoverContents::Array(parts) => parts
                .iter()
                .map(marked_string_markdown)
                .collect::<Vec<_>>()
                .join("\n\n"),
            HoverContents::Markup(content) => match content.kind {
                MarkupKind::Markdown | MarkupKind::PlainText => content.value.clone(),
            },
        };
        Self {
            markdown,
            range: hover.range,
        }
    }
}

/// The signature the UI should highlight, if any.
pub fn active_signature(help: &SignatureHelp) -> Option<&SignatureInformation> {
    let index = help.active_signature.unwrap_or(0) as usize;
    help.signatures.get(index)
}

/// The active parameter of the active signature, if any.
pub fn active_parameter(help: &SignatureHelp) -> Option<&ParameterInformation> {
    // A per-signature `active_parameter` overrides the help-wide one.
    let signature = active_signature(help)?;
    let index = signature
        .active_parameter
        .or(help.active_parameter)
        .unwrap_or(0) as usize;
    signature.parameters.as_ref()?.get(index)
}

/// The display text of a parameter label.
///
/// A plain label is itself. Offsets are interpreted as character
/// indices into the signature label (matching how editors slice the
/// label for highlighting); out-of-range offsets fall back to the
/// whole label rather than panicking or slicing mid-character.
pub fn parameter_label_text(parameter: &ParameterInformation, signature_label: &str) -> String {
    match &parameter.label {
        ParameterLabel::Simple(s) => s.clone(),
        ParameterLabel::LabelOffsets([start, end]) => {
            let (start, end) = (*start as usize, *end as usize);
            let chars: Vec<char> = signature_label.chars().collect();
            if start <= end && end <= chars.len() {
                chars[start..end].iter().collect()
            } else {
                signature_label.to_string()
            }
        }
    }
}

/// One document-outline symbol, in a single tree shape regardless of
/// which wire form the server used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSymbolNode {
    /// Symbol name.
    pub name: String,
    /// Extra detail (usually the signature), when supplied.
    pub detail: Option<String>,
    /// Symbol kind.
    pub kind: SymbolKind,
    /// Tags (e.g. deprecated), never `None`.
    pub tags: Vec<SymbolTag>,
    /// Range enclosing the whole symbol.
    pub range: lsp_types::Range,
    /// Range to select when the symbol is picked (the name range).
    pub selection_range: lsp_types::Range,
    /// Name of the containing symbol, for flat responses.
    pub container_name: Option<String>,
    /// Child symbols, in server order.
    pub children: Vec<DocumentSymbolNode>,
}

impl DocumentSymbolNode {
    /// Converts a hierarchical `DocumentSymbol`, recursively.
    pub fn from_document_symbol(symbol: DocumentSymbol) -> Self {
        Self {
            name: symbol.name,
            detail: symbol.detail,
            kind: symbol.kind,
            tags: symbol.tags.unwrap_or_default(),
            range: symbol.range,
            selection_range: symbol.selection_range,
            container_name: None,
            children: symbol
                .children
                .unwrap_or_default()
                .into_iter()
                .map(Self::from_document_symbol)
                .collect(),
        }
    }

    /// Converts a flat `SymbolInformation` into a leaf node whose
    /// range and selection range are the symbol's location.
    pub fn from_symbol_information(info: SymbolInformation) -> Self {
        Self {
            name: info.name,
            detail: None,
            kind: info.kind,
            tags: info.tags.unwrap_or_default(),
            range: info.location.range,
            selection_range: info.location.range,
            container_name: info.container_name,
            children: Vec::new(),
        }
    }

    /// This node followed by all descendants, depth-first in server
    /// order (parents before children) — the shape an outline search
    /// or flat list UI wants.
    pub fn flatten(&self) -> Vec<&DocumentSymbolNode> {
        let mut out = vec![self];
        for child in &self.children {
            out.extend(child.flatten());
        }
        out
    }
}

/// Normalizes either document-symbol wire shape into a tree list.
pub fn normalize_document_symbols(response: DocumentSymbolResponse) -> Vec<DocumentSymbolNode> {
    match response {
        DocumentSymbolResponse::Flat(infos) => infos
            .into_iter()
            .map(DocumentSymbolNode::from_symbol_information)
            .collect(),
        DocumentSymbolResponse::Nested(symbols) => symbols
            .into_iter()
            .map(DocumentSymbolNode::from_document_symbol)
            .collect(),
    }
}

/// One workspace-wide symbol hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSymbolInfo {
    /// Symbol name.
    pub name: String,
    /// Symbol kind.
    pub kind: SymbolKind,
    /// Tags (e.g. deprecated), never `None`.
    pub tags: Vec<SymbolTag>,
    /// Name of the containing symbol, when supplied.
    pub container_name: Option<String>,
    /// Document containing the symbol.
    pub uri: Uri,
    /// Symbol range, when the server supplied one (the rangeless
    /// `WorkspaceLocation` form has none until resolved).
    pub range: Option<lsp_types::Range>,
}

impl WorkspaceSymbolInfo {
    /// Converts a flat `SymbolInformation`.
    pub fn from_symbol_information(info: SymbolInformation) -> Self {
        Self {
            name: info.name,
            kind: info.kind,
            tags: info.tags.unwrap_or_default(),
            container_name: info.container_name,
            uri: info.location.uri,
            range: Some(info.location.range),
        }
    }

    /// Converts a resolved `WorkspaceSymbol`.
    pub fn from_workspace_symbol(symbol: WorkspaceSymbol) -> Self {
        let (uri, range) = match symbol.location {
            OneOf::Left(location) => (location.uri, Some(location.range)),
            OneOf::Right(WorkspaceLocation { uri }) => (uri, None),
        };
        Self {
            name: symbol.name,
            kind: symbol.kind,
            tags: symbol.tags.unwrap_or_default(),
            container_name: symbol.container_name,
            uri,
            range,
        }
    }
}

/// Normalizes either workspace-symbol wire shape, preserving order.
pub fn normalize_workspace_symbols(response: WorkspaceSymbolResponse) -> Vec<WorkspaceSymbolInfo> {
    match response {
        WorkspaceSymbolResponse::Flat(infos) => infos
            .into_iter()
            .map(WorkspaceSymbolInfo::from_symbol_information)
            .collect(),
        WorkspaceSymbolResponse::Nested(symbols) => symbols
            .into_iter()
            .map(WorkspaceSymbolInfo::from_workspace_symbol)
            .collect(),
    }
}

/// What `prepareRename` decided about the symbol at a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareRenameInfo {
    /// Rename is allowed; select `range` as the initial text.
    /// `placeholder` is the server's current name for the symbol,
    /// when it provided one.
    Range {
        /// Range of the identifier being renamed.
        range: lsp_types::Range,
        /// Current name text at that range, when supplied.
        placeholder: Option<String>,
    },
    /// Rename is allowed under the client's default behaviour (we
    /// advertised `prepareSupportDefaultBehavior: identifier`):
    /// select the identifier at the position using the editor's own
    /// word rules.
    DefaultBehavior,
    /// Rename is not available at this position (the server returned
    /// `null`, or `defaultBehavior: false`).
    NotAvailable,
}

impl PrepareRenameInfo {
    /// Folds the wire response (including `null`) into this model.
    pub fn from_response(response: Option<PrepareRenameResponse>) -> Self {
        match response {
            None => PrepareRenameInfo::NotAvailable,
            Some(PrepareRenameResponse::Range(range)) => PrepareRenameInfo::Range {
                range,
                placeholder: None,
            },
            Some(PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }) => {
                PrepareRenameInfo::Range {
                    range,
                    placeholder: Some(placeholder),
                }
            }
            Some(PrepareRenameResponse::DefaultBehavior { default_behavior }) => {
                if default_behavior {
                    PrepareRenameInfo::DefaultBehavior
                } else {
                    PrepareRenameInfo::NotAvailable
                }
            }
        }
    }

    /// Whether rename may proceed at this position.
    pub fn is_renameable(&self) -> bool {
        !matches!(self, PrepareRenameInfo::NotAvailable)
    }
}

/// One text edit in an application-ready plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTextEdit {
    /// Range in the document (in the document's pre-edit coordinates).
    pub range: lsp_types::Range,
    /// Replacement text (empty string deletes).
    pub new_text: String,
    /// Change-annotation id attached by the server, when present.
    /// Resolved against the plan's annotation map by the caller;
    /// building the plan already validated that the id exists there.
    pub annotation_id: Option<ChangeAnnotationIdentifier>,
}

/// All edits for one document, in reverse document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentEditPlan {
    /// Document to edit.
    pub uri: Uri,
    /// Document version the edits were computed against, when the
    /// server supplied one. The editor should refuse to apply the
    /// plan if its buffer has moved past this version.
    pub expected_version: Option<i32>,
    /// Edits sorted descending by range start, so applying them in
    /// order never invalidates the ranges that follow.
    pub edits: Vec<PlannedTextEdit>,
}

/// One operation of a [`WorkspaceEditPlan`], in server order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedOperation {
    /// Text edits to one document.
    Edit(DocumentEditPlan),
    /// Create a file.
    CreateFile {
        /// Resource to create.
        uri: Uri,
        /// Overwrite if it already exists.
        overwrite: bool,
        /// Succeed silently if it already exists.
        ignore_if_exists: bool,
        /// Change-annotation id, when supplied.
        annotation_id: Option<ChangeAnnotationIdentifier>,
    },
    /// Rename/move a file.
    RenameFile {
        /// Existing location.
        old_uri: Uri,
        /// New location.
        new_uri: Uri,
        /// Overwrite the target if it exists.
        overwrite: bool,
        /// Succeed silently if the target already exists.
        ignore_if_exists: bool,
        /// Change-annotation id, when supplied.
        annotation_id: Option<ChangeAnnotationIdentifier>,
    },
    /// Delete a file.
    DeleteFile {
        /// Resource to delete.
        uri: Uri,
        /// Delete recursively.
        recursive: bool,
        /// Succeed silently if already gone.
        ignore_if_not_exists: bool,
        /// Change-annotation id, when supplied.
        annotation_id: Option<ChangeAnnotationIdentifier>,
    },
}

/// A validated, application-ready `WorkspaceEdit` (e.g. a rename).
///
/// Built by [`WorkspaceEditPlan::from_workspace_edit`], which enforces
/// the invariants a buffer applier relies on: every range's start is
/// not after its end, edits within a document do not overlap (two
/// edits sharing a start position count as overlapping — their
/// relative order would be ambiguous), and annotation ids resolve
/// against the annotations carried alongside the edit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceEditPlan {
    /// Operations in the order the server listed them. When the
    /// server sent the plain `changes` map, documents appear sorted
    /// by URI so the plan is deterministic.
    pub operations: Vec<PlannedOperation>,
    /// Change annotations keyed by identifier, as sent by the server.
    pub annotations: HashMap<ChangeAnnotationIdentifier, ChangeAnnotation>,
}

fn check_annotation(
    id: &Option<ChangeAnnotationIdentifier>,
    annotations: &HashMap<ChangeAnnotationIdentifier, ChangeAnnotation>,
) -> Result<(), NavigationError> {
    if let Some(id) = id {
        if !annotations.contains_key(id) {
            return Err(NavigationError::InvalidWorkspaceEdit(format!(
                "annotation id {id:?} is not defined by the workspace edit"
            )));
        }
    }
    Ok(())
}

fn finalize_document(
    uri: Uri,
    expected_version: Option<i32>,
    mut edits: Vec<PlannedTextEdit>,
) -> Result<DocumentEditPlan, NavigationError> {
    for edit in &edits {
        if edit.range.start > edit.range.end {
            return Err(NavigationError::InvalidWorkspaceEdit(format!(
                "edit range start {:?} is after its end {:?}",
                edit.range.start, edit.range.end
            )));
        }
    }
    edits.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| a.range.end.cmp(&b.range.end))
    });
    for pair in edits.windows(2) {
        let (prev, next) = (&pair[0], &pair[1]);
        if next.range.start < prev.range.end || next.range.start == prev.range.start {
            return Err(NavigationError::InvalidWorkspaceEdit(format!(
                "overlapping edits at {:?} and {:?}",
                prev.range, next.range
            )));
        }
    }
    edits.reverse();
    Ok(DocumentEditPlan {
        uri,
        expected_version,
        edits,
    })
}

fn plan_text_document_edit(
    edit: TextDocumentEdit,
    annotations: &HashMap<ChangeAnnotationIdentifier, ChangeAnnotation>,
) -> Result<DocumentEditPlan, NavigationError> {
    let mut planned = Vec::with_capacity(edit.edits.len());
    for raw in edit.edits {
        let planned_edit = match raw {
            OneOf::Left(TextEdit { range, new_text }) => PlannedTextEdit {
                range,
                new_text,
                annotation_id: None,
            },
            OneOf::Right(AnnotatedTextEdit {
                text_edit,
                annotation_id,
            }) => PlannedTextEdit {
                range: text_edit.range,
                new_text: text_edit.new_text,
                annotation_id: Some(annotation_id),
            },
        };
        check_annotation(&planned_edit.annotation_id, annotations)?;
        planned.push(planned_edit);
    }
    finalize_document(edit.text_document.uri, edit.text_document.version, planned)
}

fn plan_resource_operation(
    op: ResourceOp,
    annotations: &HashMap<ChangeAnnotationIdentifier, ChangeAnnotation>,
) -> Result<PlannedOperation, NavigationError> {
    match op {
        ResourceOp::Create(create) => {
            let annotation_id = create.annotation_id.clone();
            check_annotation(&annotation_id, annotations)?;
            let (overwrite, ignore_if_exists) = match &create.options {
                Some(o) => (
                    o.overwrite.unwrap_or(false),
                    o.ignore_if_exists.unwrap_or(false),
                ),
                None => (false, false),
            };
            Ok(PlannedOperation::CreateFile {
                uri: create.uri,
                overwrite,
                ignore_if_exists,
                annotation_id,
            })
        }
        ResourceOp::Rename(rename) => {
            let annotation_id = rename.annotation_id.clone();
            check_annotation(&annotation_id, annotations)?;
            let (overwrite, ignore_if_exists) = match &rename.options {
                Some(o) => (
                    o.overwrite.unwrap_or(false),
                    o.ignore_if_exists.unwrap_or(false),
                ),
                None => (false, false),
            };
            Ok(PlannedOperation::RenameFile {
                old_uri: rename.old_uri,
                new_uri: rename.new_uri,
                overwrite,
                ignore_if_exists,
                annotation_id,
            })
        }
        ResourceOp::Delete(delete) => {
            // lsp-types' DeleteFile carries no annotation id.
            let (recursive, ignore_if_not_exists) = match &delete.options {
                Some(o) => (
                    o.recursive.unwrap_or(false),
                    o.ignore_if_not_exists.unwrap_or(false),
                ),
                None => (false, false),
            };
            Ok(PlannedOperation::DeleteFile {
                uri: delete.uri,
                recursive,
                ignore_if_not_exists,
                annotation_id: None,
            })
        }
    }
}

fn invalid_edit(message: String) -> NavigationError {
    NavigationError::InvalidWorkspaceEdit(message)
}

/// Reads one wire text edit directly, preserving `annotationId`.
///
/// This exists because `lsp-types`' untagged
/// `OneOf<TextEdit, AnnotatedTextEdit>` deserializes an annotated
/// edit as a plain `TextEdit` (the extra field is ignored), which
/// would silently drop the annotation on the wire path.
fn planned_edit_from_value(
    value: &Value,
    annotations: &HashMap<ChangeAnnotationIdentifier, ChangeAnnotation>,
) -> Result<PlannedTextEdit, NavigationError> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid_edit("text edit is not an object".to_string()))?;
    let range_value = obj
        .get("range")
        .ok_or_else(|| invalid_edit("text edit missing range".to_string()))?;
    let range: lsp_types::Range = serde_json::from_value(range_value.clone())
        .map_err(|e| invalid_edit(format!("text edit range: {e}")))?;
    let new_text = obj
        .get("newText")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_edit("text edit missing newText".to_string()))?
        .to_string();
    let annotation_id = match obj.get("annotationId") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(invalid_edit(
                "text edit annotationId is not a string".to_string(),
            ));
        }
    };
    check_annotation(&annotation_id, annotations)?;
    Ok(PlannedTextEdit {
        range,
        new_text,
        annotation_id,
    })
}

impl WorkspaceEditPlan {
    /// Validates and normalizes a wire `WorkspaceEdit`.
    ///
    /// `documentChanges` is preferred over `changes` when both are
    /// present, per the LSP specification. An edit carrying neither
    /// is an empty (but valid) plan.
    pub fn from_workspace_edit(edit: WorkspaceEdit) -> Result<Self, NavigationError> {
        let annotations = edit.change_annotations.unwrap_or_default();
        let mut operations = Vec::new();
        if let Some(document_changes) = edit.document_changes {
            match document_changes {
                DocumentChanges::Edits(edits) => {
                    for item in edits {
                        operations.push(PlannedOperation::Edit(plan_text_document_edit(
                            item,
                            &annotations,
                        )?));
                    }
                }
                DocumentChanges::Operations(items) => {
                    for item in items {
                        let operation = match item {
                            DocumentChangeOperation::Edit(text_edit) => PlannedOperation::Edit(
                                plan_text_document_edit(text_edit, &annotations)?,
                            ),
                            DocumentChangeOperation::Op(resource_op) => {
                                plan_resource_operation(resource_op, &annotations)?
                            }
                        };
                        operations.push(operation);
                    }
                }
            }
        } else if let Some(changes) = edit.changes {
            let mut uris: Vec<Uri> = changes.keys().cloned().collect();
            uris.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            for uri in uris {
                let raw_edits = changes.get(&uri).cloned().unwrap_or_default();
                let planned: Vec<PlannedTextEdit> = raw_edits
                    .into_iter()
                    .map(|TextEdit { range, new_text }| PlannedTextEdit {
                        range,
                        new_text,
                        annotation_id: None,
                    })
                    .collect();
                operations.push(PlannedOperation::Edit(finalize_document(
                    uri, None, planned,
                )?));
            }
        }
        Ok(Self {
            operations,
            annotations,
        })
    }

    /// Validates and normalizes a wire `WorkspaceEdit` JSON value —
    /// the path `rename` uses.
    ///
    /// Equivalent to [`WorkspaceEditPlan::from_workspace_edit`] on a
    /// parsed edit, except annotations are read from the JSON
    /// directly — the parsed form loses them, see the
    /// `planned_edit_from_value` helper. `null` is an empty plan.
    pub fn from_workspace_edit_value(value: Value) -> Result<Self, NavigationError> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let obj = value
            .as_object()
            .ok_or_else(|| invalid_edit("workspace edit is not an object".to_string()))?;
        let annotations: HashMap<ChangeAnnotationIdentifier, ChangeAnnotation> = match obj
            .get("changeAnnotations")
        {
            None => HashMap::new(),
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| invalid_edit(format!("changeAnnotations could not be read: {e}")))?,
        };
        let mut operations = Vec::new();
        if let Some(document_changes) = obj.get("documentChanges") {
            let items = document_changes
                .as_array()
                .ok_or_else(|| invalid_edit("documentChanges is not an array".to_string()))?;
            for item in items {
                if item.get("kind").is_some() {
                    // A create/rename/delete resource operation.
                    let parsed: DocumentChangeOperation = serde_json::from_value(item.clone())
                        .map_err(|e| {
                            invalid_edit(format!("document change could not be read: {e}"))
                        })?;
                    let operation = match parsed {
                        DocumentChangeOperation::Op(resource_op) => {
                            plan_resource_operation(resource_op, &annotations)?
                        }
                        DocumentChangeOperation::Edit(text_edit) => PlannedOperation::Edit(
                            plan_text_document_edit(text_edit, &annotations)?,
                        ),
                    };
                    operations.push(operation);
                } else {
                    let identifier_value = item.get("textDocument").ok_or_else(|| {
                        invalid_edit("document change missing textDocument".to_string())
                    })?;
                    let identifier: OptionalVersionedTextDocumentIdentifier =
                        serde_json::from_value(identifier_value.clone()).map_err(|e| {
                            invalid_edit(format!("textDocument could not be read: {e}"))
                        })?;
                    let edit_values = item
                        .get("edits")
                        .and_then(Value::as_array)
                        .ok_or_else(|| invalid_edit("document change missing edits".to_string()))?;
                    let mut planned = Vec::with_capacity(edit_values.len());
                    for edit_value in edit_values {
                        planned.push(planned_edit_from_value(edit_value, &annotations)?);
                    }
                    operations.push(PlannedOperation::Edit(finalize_document(
                        identifier.uri,
                        identifier.version,
                        planned,
                    )?));
                }
            }
        } else if let Some(changes) = obj.get("changes") {
            let map = changes
                .as_object()
                .ok_or_else(|| invalid_edit("changes is not an object".to_string()))?;
            let mut uri_strings: Vec<String> = map.keys().cloned().collect();
            uri_strings.sort();
            for uri_string in uri_strings {
                let uri = parse_uri(&uri_string)?;
                let edit_values = map[&uri_string]
                    .as_array()
                    .ok_or_else(|| invalid_edit("changes entry is not an array".to_string()))?;
                let mut planned = Vec::with_capacity(edit_values.len());
                for edit_value in edit_values {
                    planned.push(planned_edit_from_value(edit_value, &annotations)?);
                }
                operations.push(PlannedOperation::Edit(finalize_document(
                    uri, None, planned,
                )?));
            }
        }
        Ok(Self {
            operations,
            annotations,
        })
    }

    /// Whether the plan changes nothing.
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    /// Total number of text edits across all document operations.
    pub fn edit_count(&self) -> usize {
        self.operations
            .iter()
            .map(|op| match op {
                PlannedOperation::Edit(doc) => doc.edits.len(),
                PlannedOperation::CreateFile { .. }
                | PlannedOperation::RenameFile { .. }
                | PlannedOperation::DeleteFile { .. } => 0,
            })
            .sum()
    }
}

/// Navigation over one LSP session.
///
/// Generic over the [`LspRequester`] transport so the registry and
/// tests can substitute their own; [`NavigationService<LspClient>`]
/// is the production instantiation.
pub struct NavigationService<T: LspRequester> {
    transport: T,
    capabilities: Option<ServerCapabilities>,
    timeout: Duration,
}

impl<T: LspRequester> NavigationService<T> {
    /// Creates a service. `capabilities` should be the server
    /// capabilities negotiated at `initialize` when known; pass
    /// `None` to let the server decide (method-not-found replies are
    /// still mapped to [`NavigationError::Unsupported`]).
    pub fn new(transport: T, capabilities: Option<ServerCapabilities>) -> Self {
        Self {
            transport,
            capabilities,
            timeout: crate::client::DEFAULT_REQUEST_TIMEOUT,
        }
    }

    /// Overrides the per-request timeout (default
    /// [`crate::client::DEFAULT_REQUEST_TIMEOUT`]).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The underlying transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Replaces the capability snapshot used for local gating.
    pub fn set_capabilities(&mut self, capabilities: Option<ServerCapabilities>) {
        self.capabilities = capabilities;
    }

    async fn call_raw(
        &self,
        feature: NavigationFeature,
        params: Value,
    ) -> Result<Value, NavigationError> {
        if let Some(caps) = &self.capabilities {
            if !provider_supported(caps, feature) {
                return Err(NavigationError::Unsupported {
                    feature,
                    reason: format!("server did not advertise {}", feature.method()),
                });
            }
        }
        self.transport
            .request_value(feature.method(), params, self.timeout)
            .await
            .map_err(|e| map_lsp_error(feature, e))
    }

    async fn call_typed<R: DeserializeOwned>(
        &self,
        feature: NavigationFeature,
        params: Value,
    ) -> Result<R, NavigationError> {
        let value = self.call_raw(feature, params).await?;
        serde_json::from_value(value).map_err(|e| NavigationError::Deserialization {
            feature,
            message: e.to_string(),
        })
    }

    fn serialize<V: serde::Serialize>(value: &V) -> Result<Value, NavigationError> {
        serde_json::to_value(value).map_err(|e| NavigationError::Serialization(e.to_string()))
    }

    async fn goto(
        &self,
        feature: NavigationFeature,
        uri: &str,
        position: Position,
    ) -> Result<Vec<NavigationTarget>, NavigationError> {
        let params = GotoDefinitionParams {
            text_document_position_params: text_document_position(uri, position)?,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let value = self.call_raw(feature, Self::serialize(&params)?).await?;
        if value.is_null() {
            return Ok(Vec::new());
        }
        let response: GotoDefinitionResponse =
            serde_json::from_value(value).map_err(|e| NavigationError::Deserialization {
                feature,
                message: e.to_string(),
            })?;
        Ok(normalize_goto_response(response))
    }

    /// `textDocument/definition` at `position`.
    pub async fn definition(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Vec<NavigationTarget>, NavigationError> {
        self.goto(NavigationFeature::Definition, uri, position)
            .await
    }

    /// `textDocument/declaration` at `position`.
    pub async fn declaration(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Vec<NavigationTarget>, NavigationError> {
        self.goto(NavigationFeature::Declaration, uri, position)
            .await
    }

    /// `textDocument/typeDefinition` at `position`.
    pub async fn type_definition(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Vec<NavigationTarget>, NavigationError> {
        self.goto(NavigationFeature::TypeDefinition, uri, position)
            .await
    }

    /// `textDocument/implementation` at `position`.
    pub async fn implementation(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Vec<NavigationTarget>, NavigationError> {
        self.goto(NavigationFeature::Implementation, uri, position)
            .await
    }

    /// `textDocument/references` at `position`. `include_declaration`
    /// controls whether the declaration itself is in the result.
    pub async fn references(
        &self,
        uri: &str,
        position: Position,
        include_declaration: bool,
    ) -> Result<Vec<Location>, NavigationError> {
        let params = ReferenceParams {
            text_document_position: text_document_position(uri, position)?,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: ReferenceContext {
                include_declaration,
            },
        };
        let response: Option<Vec<Location>> = self
            .call_typed(NavigationFeature::References, Self::serialize(&params)?)
            .await?;
        Ok(response.unwrap_or_default())
    }

    /// `textDocument/hover` at `position`, as display markdown.
    /// Returns `None` when the server has nothing to say.
    pub async fn hover(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Option<HoverInfo>, NavigationError> {
        let params = HoverParams {
            text_document_position_params: text_document_position(uri, position)?,
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let hover: Option<Hover> = self
            .call_typed(NavigationFeature::Hover, Self::serialize(&params)?)
            .await?;
        Ok(hover.map(HoverInfo::from_hover))
    }

    /// `textDocument/signatureHelp` at `position` with no context
    /// (the form servers that were not offered
    /// `signatureHelp.contextSupport` expect).
    pub async fn signature_help(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<Option<SignatureHelp>, NavigationError> {
        self.signature_help_with_context(uri, position, None).await
    }

    /// `textDocument/signatureHelp` with an explicit context (trigger
    /// kind/character and the currently-showing help, for retriggers).
    pub async fn signature_help_with_context(
        &self,
        uri: &str,
        position: Position,
        context: Option<SignatureHelpContext>,
    ) -> Result<Option<SignatureHelp>, NavigationError> {
        let params = SignatureHelpParams {
            context,
            text_document_position_params: text_document_position(uri, position)?,
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        self.call_typed(NavigationFeature::SignatureHelp, Self::serialize(&params)?)
            .await
    }

    /// `textDocument/documentSymbol` for `uri`, normalized to a tree.
    pub async fn document_symbols(
        &self,
        uri: &str,
    ) -> Result<Vec<DocumentSymbolNode>, NavigationError> {
        let params = DocumentSymbolParams {
            text_document: TextDocumentIdentifier {
                uri: parse_uri(uri)?,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let response: Option<DocumentSymbolResponse> = self
            .call_typed(NavigationFeature::DocumentSymbol, Self::serialize(&params)?)
            .await?;
        Ok(response.map(normalize_document_symbols).unwrap_or_default())
    }

    /// `workspace/symbol` for `query`, normalized to a hit list.
    pub async fn workspace_symbols(
        &self,
        query: &str,
    ) -> Result<Vec<WorkspaceSymbolInfo>, NavigationError> {
        let params = WorkspaceSymbolParams {
            partial_result_params: PartialResultParams::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            query: query.to_string(),
        };
        let response: Option<WorkspaceSymbolResponse> = self
            .call_typed(
                NavigationFeature::WorkspaceSymbol,
                Self::serialize(&params)?,
            )
            .await?;
        Ok(response
            .map(normalize_workspace_symbols)
            .unwrap_or_default())
    }

    /// `textDocument/prepareRename` at `position`.
    pub async fn prepare_rename(
        &self,
        uri: &str,
        position: Position,
    ) -> Result<PrepareRenameInfo, NavigationError> {
        let params = text_document_position(uri, position)?;
        let response: Option<PrepareRenameResponse> = self
            .call_typed(NavigationFeature::PrepareRename, Self::serialize(&params)?)
            .await?;
        Ok(PrepareRenameInfo::from_response(response))
    }

    /// `textDocument/rename` at `position` to `new_name`, returned as
    /// a validated [`WorkspaceEditPlan`] ready for the editor to
    /// apply (see its docs for the invariants).
    pub async fn rename(
        &self,
        uri: &str,
        position: Position,
        new_name: &str,
    ) -> Result<WorkspaceEditPlan, NavigationError> {
        if new_name.is_empty()
            || new_name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(NavigationError::InvalidName(new_name.to_string()));
        }
        let params = RenameParams {
            text_document_position: text_document_position(uri, position)?,
            new_name: new_name.to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let value = self
            .call_raw(NavigationFeature::Rename, Self::serialize(&params)?)
            .await?;
        WorkspaceEditPlan::from_workspace_edit_value(value)
    }
}

impl NavigationService<LspClient> {
    /// Creates a service over an `LspClient` with no capability
    /// snapshot (the server still gets the final word via
    /// method-not-found mapping).
    pub fn from_client(client: LspClient) -> Self {
        Self::new(client, None)
    }

    /// Creates a service over an *initialized* client, adopting the
    /// capabilities negotiated during `initialize` for local gating.
    /// Before initialization completes the snapshot is empty and
    /// gating is skipped.
    pub async fn from_initialized_client(client: LspClient) -> Self {
        let capabilities = client.negotiated().await.map(|n| n.capabilities);
        Self::new(client, capabilities)
    }
}

/// The production navigation service type.
pub type ClientNavigationService = NavigationService<LspClient>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{initialize_params, NullHandler, ERROR_INVALID_PARAMS};
    use crate::transport::LspTransport;
    use serde_json::json;
    use std::collections::HashMap as StdHashMap;
    use tokio::io::{duplex, split, ReadHalf, WriteHalf};

    type ServerTransport =
        LspTransport<ReadHalf<tokio::io::DuplexStream>, WriteHalf<tokio::io::DuplexStream>>;

    fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }

    fn range(sl: u32, sc: u32, el: u32, ec: u32) -> lsp_types::Range {
        lsp_types::Range::new(pos(sl, sc), pos(el, ec))
    }

    fn test_uri() -> Uri {
        "file:///ws/main.rs".parse().unwrap()
    }

    #[test]
    fn goto_shapes_normalize_preserving_links_and_order() {
        let scalar: GotoDefinitionResponse = serde_json::from_value(json!({
            "uri": "file:///ws/a.rs",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}},
        }))
        .unwrap();
        let out = normalize_goto_response(scalar);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].target_range, range(1, 2, 1, 5));
        assert_eq!(out[0].target_selection_range, range(1, 2, 1, 5));
        assert_eq!(out[0].origin_selection_range, None);
        assert_eq!(out[0].to_location().range, range(1, 2, 1, 5));

        let linked: GotoDefinitionResponse = serde_json::from_value(json!([{
            "originSelectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
            "targetUri": "file:///ws/b.rs",
            "targetRange": {"start": {"line": 4, "character": 0}, "end": {"line": 9, "character": 1}},
            "targetSelectionRange": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 7}},
        }]))
        .unwrap();
        let out = normalize_goto_response(linked);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].uri.as_str(), "file:///ws/b.rs");
        assert_eq!(out[0].target_range, range(4, 0, 9, 1));
        assert_eq!(out[0].selection_range(), range(4, 2, 4, 7));
        assert_eq!(out[0].origin_selection_range, Some(range(0, 0, 0, 3)));
    }

    #[test]
    fn hover_wire_shapes_become_markdown() {
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"contents": {"kind": "markdown", "value": "# hi"}}),
                "# hi",
            ),
            (
                json!({"contents": {"kind": "plaintext", "value": "plain"}}),
                "plain",
            ),
            (json!({"contents": "just a string"}), "just a string"),
            (
                json!({"contents": {"language": "rust", "value": "fn f()"}}),
                "```rust\nfn f()\n```",
            ),
            (
                json!({"contents": {"language": "rust", "value": "fn f()\n"}}),
                "```rust\nfn f()\n```",
            ),
            (
                json!({"contents": ["one", {"language": "py", "value": "x = 1"}]}),
                "one\n\n```py\nx = 1\n```",
            ),
        ];
        for (wire, want) in cases {
            let hover: Hover = serde_json::from_value(wire.clone()).unwrap();
            let info = HoverInfo::from_hover(hover);
            assert_eq!(info.markdown, want, "wire: {wire}");
        }
        let with_range: Hover = serde_json::from_value(json!({
            "contents": {"kind": "markdown", "value": "x"},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
        }))
        .unwrap();
        assert_eq!(
            HoverInfo::from_hover(with_range).range,
            Some(range(0, 0, 0, 1))
        );
    }

    #[test]
    fn signature_helpers_resolve_active_and_offsets() {
        let help: SignatureHelp = serde_json::from_value(json!({
            "signatures": [
                {"label": "f(a: i32)", "parameters": [{"label": [2, 3]}]},
                {"label": "f(a: i32, b: i32)", "parameters": [{"label": "a: i32"}, {"label": [10, 11]}]},
            ],
            "activeSignature": 1,
            "activeParameter": 1,
        }))
        .unwrap();
        let sig = active_signature(&help).unwrap();
        assert_eq!(sig.label, "f(a: i32, b: i32)");
        let param = active_parameter(&help).unwrap();
        assert_eq!(parameter_label_text(param, &sig.label), "b");

        // Per-signature active_parameter wins over the help-wide one.
        let help2: SignatureHelp = serde_json::from_value(json!({
            "signatures": [{"label": "g(x)", "activeParameter": 0, "parameters": [{"label": "x"}]}],
            "activeParameter": 9,
        }))
        .unwrap();
        assert_eq!(
            parameter_label_text(active_parameter(&help2).unwrap(), "g(x)"),
            "x"
        );

        // Out-of-range offsets fall back to the whole label, never panic.
        let help3: SignatureHelp = serde_json::from_value(json!({
            "signatures": [{"label": "h()", "parameters": [{"label": [99, 200]}]}],
        }))
        .unwrap();
        let p3 = active_parameter(&help3).unwrap();
        assert_eq!(parameter_label_text(p3, "h()"), "h()");

        // No signatures: helpers return None.
        let empty: SignatureHelp = serde_json::from_value(json!({"signatures": []})).unwrap();
        assert!(active_signature(&empty).is_none());
        assert!(active_parameter(&empty).is_none());
    }

    #[test]
    fn document_symbols_flat_and_nested_normalize() {
        let flat: DocumentSymbolResponse = serde_json::from_value(json!([{
            "name": "main", "kind": 12,
            "location": {"uri": "file:///ws/a.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}}},
            "containerName": "mod1",
        }]))
        .unwrap();
        let nodes = normalize_document_symbols(flat);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].container_name.as_deref(), Some("mod1"));
        assert_eq!(nodes[0].selection_range, range(0, 0, 0, 4));
        assert!(nodes[0].children.is_empty());
        assert_eq!(nodes[0].flatten().len(), 1);

        let nested: DocumentSymbolResponse = serde_json::from_value(json!([{
            "name": "outer", "kind": 5,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 20, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 6}, "end": {"line": 0, "character": 11}},
            "children": [{
                "name": "inner", "kind": 12, "detail": "fn inner()",
                "range": {"start": {"line": 2, "character": 4}, "end": {"line": 3, "character": 5}},
                "selectionRange": {"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 12}},
            }],
        }]))
        .unwrap();
        let nodes = normalize_document_symbols(nested);
        assert_eq!(nodes.len(), 1);
        let flat_names: Vec<&str> = nodes[0].flatten().iter().map(|n| n.name.as_str()).collect();
        assert_eq!(flat_names, ["outer", "inner"]);
        assert_eq!(nodes[0].children[0].detail.as_deref(), Some("fn inner()"));
    }

    #[test]
    fn workspace_symbols_flat_and_rangeless_normalize() {
        let flat: WorkspaceSymbolResponse = serde_json::from_value(json!([{
            "name": "foo", "kind": 12,
            "location": {"uri": "file:///ws/a.rs", "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}}},
        }]))
        .unwrap();
        let hits = normalize_workspace_symbols(flat);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri.as_str(), "file:///ws/a.rs");
        assert_eq!(hits[0].range, Some(range(1, 0, 1, 3)));

        let nested: WorkspaceSymbolResponse = serde_json::from_value(json!([{
            "name": "bar", "kind": 5, "location": {"uri": "file:///ws/b.rs"},
        }]))
        .unwrap();
        let hits = normalize_workspace_symbols(nested);
        assert_eq!(hits[0].range, None);
        assert_eq!(hits[0].uri.as_str(), "file:///ws/b.rs");
    }

    #[test]
    fn prepare_rename_response_folds_to_model() {
        assert_eq!(
            PrepareRenameInfo::from_response(None),
            PrepareRenameInfo::NotAvailable
        );
        let r: Option<PrepareRenameResponse> = serde_json::from_value(json!({
            "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3},
        }))
        .unwrap();
        assert_eq!(
            PrepareRenameInfo::from_response(r),
            PrepareRenameInfo::Range {
                range: range(0, 0, 0, 3),
                placeholder: None,
            }
        );
        let r: Option<PrepareRenameResponse> = serde_json::from_value(json!({
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
            "placeholder": "old",
        }))
        .unwrap();
        assert_eq!(
            PrepareRenameInfo::from_response(r),
            PrepareRenameInfo::Range {
                range: range(0, 0, 0, 3),
                placeholder: Some("old".to_string()),
            }
        );
        for (wire, want) in [
            (
                json!({"defaultBehavior": true}),
                PrepareRenameInfo::DefaultBehavior,
            ),
            (
                json!({"defaultBehavior": false}),
                PrepareRenameInfo::NotAvailable,
            ),
        ] {
            let r: Option<PrepareRenameResponse> = serde_json::from_value(wire).unwrap();
            assert_eq!(PrepareRenameInfo::from_response(r), want);
        }
        assert!(PrepareRenameInfo::DefaultBehavior.is_renameable());
        assert!(!PrepareRenameInfo::NotAvailable.is_renameable());
    }

    fn caps_from_json(value: Value) -> ServerCapabilities {
        serde_json::from_value::<InitializeResultLike>(value)
            .unwrap()
            .capabilities
    }

    // Helper so capability JSON can be written in wire form in tests.
    #[derive(serde::Deserialize)]
    struct InitializeResultLike {
        capabilities: ServerCapabilities,
    }

    #[test]
    fn provider_gating_reads_every_provider_form() {
        let none = caps_from_json(json!({"capabilities": {}}));
        for feature in [
            NavigationFeature::Definition,
            NavigationFeature::Declaration,
            NavigationFeature::TypeDefinition,
            NavigationFeature::Implementation,
            NavigationFeature::References,
            NavigationFeature::Hover,
            NavigationFeature::SignatureHelp,
            NavigationFeature::DocumentSymbol,
            NavigationFeature::WorkspaceSymbol,
            NavigationFeature::Rename,
            NavigationFeature::PrepareRename,
        ] {
            assert!(!provider_supported(&none, feature), "{feature}");
        }

        let all = caps_from_json(json!({"capabilities": {
            "hoverProvider": true,
            "signatureHelpProvider": {"triggerCharacters": ["("]},
            "definitionProvider": true,
            "declarationProvider": true,
            "typeDefinitionProvider": {"id": "x"},
            "implementationProvider": false,
            "referencesProvider": {},
            "documentSymbolProvider": true,
            "workspaceSymbolProvider": {"resolveProvider": true},
            "renameProvider": {"prepareProvider": true},
        }}));
        assert!(provider_supported(&all, NavigationFeature::Hover));
        assert!(provider_supported(&all, NavigationFeature::SignatureHelp));
        assert!(provider_supported(&all, NavigationFeature::Definition));
        assert!(provider_supported(&all, NavigationFeature::Declaration));
        assert!(provider_supported(&all, NavigationFeature::TypeDefinition));
        assert!(!provider_supported(&all, NavigationFeature::Implementation));
        assert!(provider_supported(&all, NavigationFeature::References));
        assert!(provider_supported(&all, NavigationFeature::DocumentSymbol));
        assert!(provider_supported(&all, NavigationFeature::WorkspaceSymbol));
        assert!(provider_supported(&all, NavigationFeature::Rename));
        assert!(provider_supported(&all, NavigationFeature::PrepareRename));
    }

    /// Builds a `WorkspaceEdit`'s wire JSON with the given `changes`.
    fn edit_from(wire: Value) -> WorkspaceEdit {
        serde_json::from_value(wire).unwrap()
    }

    #[test]
    fn plan_from_changes_map_sorts_descending_and_documents_by_uri() {
        let edit = edit_from(json!({"changes": {
            "file:///ws/b.rs": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "b1"},
            ],
            "file:///ws/a.rs": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "a-top"},
                {"range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 3}}, "newText": "a-bottom"},
                {"range": {"start": {"line": 2, "character": 1}, "end": {"line": 2, "character": 1}}, "newText": "a-insert"},
            ],
        }}));
        let plan = WorkspaceEditPlan::from_workspace_edit(edit).unwrap();
        assert_eq!(plan.edit_count(), 4);
        // Documents sorted by URI regardless of map order.
        match &plan.operations[0] {
            PlannedOperation::Edit(doc) => {
                assert_eq!(doc.uri.as_str(), "file:///ws/a.rs");
                assert_eq!(doc.expected_version, None);
                let texts: Vec<&str> = doc.edits.iter().map(|e| e.new_text.as_str()).collect();
                assert_eq!(texts, ["a-bottom", "a-insert", "a-top"]);
            }
            other => panic!("expected edit op, got {other:?}"),
        }
    }

    #[test]
    fn plan_prefers_document_changes_and_preserves_operation_order() {
        let plan = WorkspaceEditPlan::from_workspace_edit_value(json!({
            "changes": {"file:///ws/ignored.rs": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "x"},
            ]},
            "documentChanges": [
                {"kind": "create", "uri": "file:///ws/new.rs"},
                {
                    "textDocument": {"uri": "file:///ws/a.rs", "version": 7},
                    "edits": [
                        {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "n", "annotationId": "rename1"},
                    ],
                },
                {"kind": "rename", "oldUri": "file:///ws/old.rs", "newUri": "file:///ws/new2.rs", "options": {"ignoreIfExists": true}},
                {"kind": "delete", "uri": "file:///ws/gone.rs", "options": {"recursive": true}},
            ],
            "changeAnnotations": {"rename1": {"label": "Rename symbol"}},
        }))
        .unwrap();
        assert_eq!(plan.operations.len(), 4);
        assert!(matches!(
            &plan.operations[0],
            PlannedOperation::CreateFile {
                overwrite: false,
                ignore_if_exists: false,
                ..
            }
        ));
        match &plan.operations[1] {
            PlannedOperation::Edit(doc) => {
                assert_eq!(doc.expected_version, Some(7));
                assert_eq!(doc.edits[0].annotation_id.as_deref(), Some("rename1"));
            }
            other => panic!("expected edit op, got {other:?}"),
        }
        assert!(matches!(
            &plan.operations[2],
            PlannedOperation::RenameFile {
                ignore_if_exists: true,
                overwrite: false,
                ..
            }
        ));
        assert!(matches!(
            &plan.operations[3],
            PlannedOperation::DeleteFile {
                recursive: true,
                ignore_if_not_exists: false,
                ..
            }
        ));
        assert_eq!(plan.annotations["rename1"].label, "Rename symbol");
    }

    #[test]
    fn plan_rejects_overlaps_inverted_ranges_and_dangling_annotations() {
        let overlapping = edit_from(json!({"changes": {"file:///ws/a.rs": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}}, "newText": "x"},
            {"range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 4}}, "newText": "y"},
        ]}}));
        assert!(matches!(
            WorkspaceEditPlan::from_workspace_edit(overlapping),
            Err(NavigationError::InvalidWorkspaceEdit(_))
        ));

        let same_start = edit_from(json!({"changes": {"file:///ws/a.rs": [
            {"range": {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 2}}, "newText": "x"},
            {"range": {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 4}}, "newText": "y"},
        ]}}));
        assert!(matches!(
            WorkspaceEditPlan::from_workspace_edit(same_start),
            Err(NavigationError::InvalidWorkspaceEdit(_))
        ));

        let inverted = edit_from(json!({"changes": {"file:///ws/a.rs": [
            {"range": {"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 2}}, "newText": "x"},
        ]}}));
        assert!(matches!(
            WorkspaceEditPlan::from_workspace_edit(inverted),
            Err(NavigationError::InvalidWorkspaceEdit(_))
        ));

        let dangling = WorkspaceEditPlan::from_workspace_edit_value(json!({"documentChanges": [{
            "textDocument": {"uri": "file:///ws/a.rs", "version": null},
            "edits": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "x", "annotationId": "missing"},
            ],
        }]}))
        .unwrap_err();
        assert!(matches!(dangling, NavigationError::InvalidWorkspaceEdit(_)));

        // An empty WorkspaceEdit is a valid empty plan.
        let plan = WorkspaceEditPlan::from_workspace_edit(WorkspaceEdit::default()).unwrap();
        assert!(plan.is_empty());
        assert_eq!(plan.edit_count(), 0);
    }

    mod proptests {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn goto_normalization_preserves_order_and_count() {
            const NAME_CHARS: &[char] = &[
                'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', '0', '1', '2', '3', '4', '5',
                '6', '7', '8', '9',
            ];
            property(
                gens::tuple((
                    gens::string_of(gens::constant_from(NAME_CHARS.iter().copied()), 1..=8),
                    gens::usize_range(0..=5),
                )),
                |_cx, (name, n): (String, usize)| {
                    let locs: Vec<Location> = (0..n)
                        .map(|i| {
                            let uri: Uri = format!("file:///ws/{name}{i}.rs").parse().unwrap();
                            Location::new(uri, range(i as u32, 0, i as u32, 3))
                        })
                        .collect();
                    let normalized =
                        normalize_goto_response(GotoDefinitionResponse::Array(locs.clone()));
                    prop_assert_eq!(normalized.len(), locs.len());
                    for (got, want) in normalized.iter().zip(&locs) {
                        prop_assert_eq!(got.uri.as_str(), want.uri.as_str());
                        prop_assert_eq!(got.target_selection_range, want.range);
                        prop_assert_eq!(got.origin_selection_range, None);
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn arbitrary_changes_yield_descending_nonoverlapping_plans_or_rejection() {
            const TEXT_CHARS: &[char] = &[
                'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
            ];
            property(
                gens::vec(
                    gens::tuple((
                        gens::u32_range(0..=19),
                        gens::u32_range(0..=19),
                        gens::string_of(gens::constant_from(TEXT_CHARS.iter().copied()), 0..=3),
                    )),
                    0..8,
                ),
                |_cx, edits: Vec<(u32, u32, String)>| {
                    let text_edits: Vec<TextEdit> = edits
                        .iter()
                        .map(|(s, e, t)| TextEdit {
                            range: range(0, *s, 0, *e),
                            new_text: t.clone(),
                        })
                        .collect();
                    let edit_values: Vec<Value> = text_edits
                        .iter()
                        .map(|e| {
                            json!({"range": serde_json::to_value(e.range).unwrap(), "newText": e.new_text})
                        })
                        .collect();
                    let edit = json!({"changes": {test_uri().as_str(): edit_values}});
                    match WorkspaceEditPlan::from_workspace_edit_value(edit) {
                        Ok(plan) => {
                            prop_assert_eq!(plan.operations.len(), 1);
                            let planned = match &plan.operations[0] {
                                PlannedOperation::Edit(doc) => &doc.edits,
                                other => {
                                    panic!("not an edit op: {other:?}");
                                }
                            };
                            prop_assert_eq!(planned.len(), text_edits.len());
                            for pair in planned.windows(2) {
                                prop_assert!(pair[0].range.start > pair[1].range.start);
                                prop_assert!(pair[0].range.start >= pair[1].range.end);
                            }
                            let mut got: Vec<String> =
                                planned.iter().map(|e| e.new_text.clone()).collect();
                            got.sort();
                            let mut want: Vec<String> =
                                text_edits.iter().map(|e| e.new_text.clone()).collect();
                            want.sort();
                            prop_assert_eq!(got, want);
                        }
                        Err(NavigationError::InvalidWorkspaceEdit(_)) => {}
                        Err(other) => {
                            panic!("unexpected error: {other:?}");
                        }
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }

    // ---- Fake-server behaviour tests ------------------------------------

    #[derive(Clone)]
    enum FakeReply {
        Result(Value),
        Error { code: i64, message: String },
    }

    fn all_providers_caps() -> Value {
        json!({
            "textDocumentSync": 2,
            "hoverProvider": true,
            "signatureHelpProvider": {"triggerCharacters": ["("]},
            "definitionProvider": true,
            "declarationProvider": true,
            "typeDefinitionProvider": true,
            "implementationProvider": true,
            "referencesProvider": true,
            "documentSymbolProvider": true,
            "workspaceSymbolProvider": true,
            "renameProvider": {"prepareProvider": true},
        })
    }

    /// Serves `initialize`, then answers each request from `replies`
    /// (missing methods get `null`), recording request messages.
    /// Returns when the client side reaches EOF.
    async fn run_fake_server(
        mut server: ServerTransport,
        caps: Value,
        replies: StdHashMap<String, FakeReply>,
    ) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let msg = match server.recv().await {
                Ok(Some(m)) => m,
                Ok(None) | Err(_) => break,
            };
            if msg["method"] == "initialize" {
                server
                    .send(&json!({
                        "jsonrpc": "2.0", "id": msg["id"],
                        "result": {"capabilities": caps, "serverInfo": {"name": "fake-lsp", "version": "0"}},
                    }))
                    .await
                    .unwrap();
                continue;
            }
            if msg.get("id").is_none() {
                continue;
            }
            seen.push(msg.clone());
            let Some(method) = msg["method"].as_str() else {
                continue;
            };
            let reply = match replies.get(method) {
                Some(FakeReply::Result(v)) => {
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": v})
                }
                Some(FakeReply::Error { code, message }) => json!({
                    "jsonrpc": "2.0", "id": msg["id"],
                    "error": {"code": code, "message": message},
                }),
                None => json!({"jsonrpc": "2.0", "id": msg["id"], "result": null}),
            };
            if server.send(&reply).await.is_err() {
                break;
            }
        }
        seen
    }

    async fn fake_service(
        caps: Value,
        replies: StdHashMap<String, FakeReply>,
    ) -> (
        NavigationService<LspClient>,
        tokio::task::JoinHandle<Vec<Value>>,
    ) {
        let (client_side, server_side) = duplex(64 * 1024);
        let (cr, cw) = split(client_side);
        let (sr, sw) = split(server_side);
        let server = LspTransport::new(sr, sw);
        let server_task = tokio::spawn(run_fake_server(server, caps, replies));
        let client = LspClient::new(cr, cw, Arc::new(NullHandler));
        client
            .initialize(
                initialize_params(None, crate::client::default_client_capabilities()),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        (
            NavigationService::from_initialized_client(client).await,
            server_task,
        )
    }

    async fn finish(
        service: NavigationService<LspClient>,
        server_task: tokio::task::JoinHandle<Vec<Value>>,
    ) -> Vec<Value> {
        service.transport().close().await;
        drop(service);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("fake server did not exit")
            .unwrap()
    }

    fn replies(pairs: Vec<(&str, FakeReply)>) -> StdHashMap<String, FakeReply> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[tokio::test]
    async fn goto_family_references_hover_and_signature_over_fake_server() {
        let service_replies = replies(vec![
            (
                "textDocument/definition",
                FakeReply::Result(json!([{
                    "originSelectionRange": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 7}},
                    "targetUri": "file:///ws/lib.rs",
                    "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 6, "character": 1}},
                    "targetSelectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
                }])),
            ),
            (
                "textDocument/declaration",
                FakeReply::Result(json!({
                    "uri": "file:///ws/lib.rs",
                    "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 3}},
                })),
            ),
            (
                "textDocument/typeDefinition",
                FakeReply::Result(Value::Null),
            ),
            ("textDocument/implementation", FakeReply::Result(json!([]))),
            (
                "textDocument/references",
                FakeReply::Result(json!([
                    {"uri": "file:///ws/main.rs", "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 7}}},
                    {"uri": "file:///ws/lib.rs", "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}}},
                ])),
            ),
            (
                "textDocument/hover",
                FakeReply::Result(json!({
                    "contents": {"kind": "markdown", "value": "```rust\nfn helper()\n```\n\nDoes things."},
                    "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 7}},
                })),
            ),
            (
                "textDocument/signatureHelp",
                FakeReply::Result(json!({
                    "signatures": [{"label": "helper(x: i32) -> i32", "parameters": [{"label": [7, 13]}]}],
                    "activeSignature": 0,
                    "activeParameter": 0,
                })),
            ),
        ]);
        let (service, server_task) = fake_service(all_providers_caps(), service_replies).await;
        let uri = "file:///ws/main.rs";
        let at = pos(3, 5);

        let defs = service.definition(uri, at).await.unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].uri.as_str(), "file:///ws/lib.rs");
        assert_eq!(defs[0].selection_range(), range(0, 3, 0, 6));
        assert_eq!(defs[0].origin_selection_range, Some(range(3, 4, 3, 7)));

        let decls = service.declaration(uri, at).await.unwrap();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].target_range, range(2, 0, 2, 3));

        // `null` from the server is an empty result, not an error.
        assert!(service.type_definition(uri, at).await.unwrap().is_empty());
        assert!(service.implementation(uri, at).await.unwrap().is_empty());

        let refs = service.references(uri, at, true).await.unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].range, range(3, 4, 3, 7));

        let hover = service.hover(uri, at).await.unwrap().unwrap();
        assert!(hover.markdown.contains("fn helper()"));
        assert_eq!(hover.range, Some(range(3, 4, 3, 7)));

        let help = service.signature_help(uri, at).await.unwrap().unwrap();
        let sig = active_signature(&help).unwrap();
        let param = active_parameter(&help).unwrap();
        assert_eq!(parameter_label_text(param, &sig.label), "x: i32");

        let seen = finish(service, server_task).await;
        let methods: Vec<&str> = seen.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(
            methods,
            [
                "textDocument/definition",
                "textDocument/declaration",
                "textDocument/typeDefinition",
                "textDocument/implementation",
                "textDocument/references",
                "textDocument/hover",
                "textDocument/signatureHelp",
            ]
        );
        // Position and includeDeclaration reached the wire.
        let def_req = &seen[0];
        assert_eq!(def_req["params"]["textDocument"]["uri"], uri);
        assert_eq!(def_req["params"]["position"]["line"], 3);
        assert_eq!(def_req["params"]["position"]["character"], 5);
        let ref_req = &seen[4];
        assert_eq!(ref_req["params"]["context"]["includeDeclaration"], true);
    }

    #[tokio::test]
    async fn document_and_workspace_symbols_over_fake_server() {
        let service_replies = replies(vec![
            (
                "textDocument/documentSymbol",
                FakeReply::Result(json!([{
                    "name": "Widget", "kind": 5,
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 9, "character": 1}},
                    "selectionRange": {"start": {"line": 0, "character": 6}, "end": {"line": 0, "character": 12}},
                    "children": [{
                        "name": "render", "kind": 6,
                        "range": {"start": {"line": 2, "character": 4}, "end": {"line": 4, "character": 5}},
                        "selectionRange": {"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 13}},
                    }],
                }])),
            ),
            (
                "workspace/symbol",
                FakeReply::Result(json!([{
                    "name": "render", "kind": 6,
                    "location": {"uri": "file:///ws/main.rs", "range": {"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 13}}},
                    "containerName": "Widget",
                }])),
            ),
        ]);
        let (service, server_task) = fake_service(all_providers_caps(), service_replies).await;

        let symbols = service
            .document_symbols("file:///ws/main.rs")
            .await
            .unwrap();
        assert_eq!(symbols.len(), 1);
        let names: Vec<&str> = symbols[0]
            .flatten()
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(names, ["Widget", "render"]);

        let hits = service.workspace_symbols("render").await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].container_name.as_deref(), Some("Widget"));
        assert_eq!(hits[0].range, Some(range(2, 7, 2, 13)));

        let seen = finish(service, server_task).await;
        assert_eq!(seen[1]["params"]["query"], "render");
    }

    #[tokio::test]
    async fn prepare_rename_then_rename_produces_validated_plan() {
        let service_replies = replies(vec![
            (
                "textDocument/prepareRename",
                FakeReply::Result(json!({
                    "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 10}},
                    "placeholder": "helper",
                })),
            ),
            (
                "textDocument/rename",
                FakeReply::Result(json!({"documentChanges": [{
                    "textDocument": {"uri": "file:///ws/main.rs", "version": 4},
                    "edits": [
                        {"range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 10}}, "newText": "assist"},
                        {"range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}}, "newText": "assist"},
                    ],
                }]})),
            ),
        ]);
        let (service, server_task) = fake_service(all_providers_caps(), service_replies).await;
        let uri = "file:///ws/main.rs";
        let at = pos(3, 5);

        let prepared = service.prepare_rename(uri, at).await.unwrap();
        assert_eq!(
            prepared,
            PrepareRenameInfo::Range {
                range: range(3, 4, 3, 10),
                placeholder: Some("helper".to_string()),
            }
        );

        let plan = service.rename(uri, at, "assist").await.unwrap();
        assert_eq!(plan.edit_count(), 2);
        match &plan.operations[0] {
            PlannedOperation::Edit(doc) => {
                assert_eq!(doc.expected_version, Some(4));
                // Server sent line 3 first; plan applies line 3 (lower
                // in the document) before line 0.
                assert_eq!(doc.edits[0].range.start, pos(3, 4));
                assert_eq!(doc.edits[1].range.start, pos(0, 3));
                assert!(doc.edits.iter().all(|e| e.new_text == "assist"));
            }
            other => panic!("expected edit op, got {other:?}"),
        }

        let seen = finish(service, server_task).await;
        assert_eq!(seen[1]["params"]["newName"], "assist");
    }

    #[tokio::test]
    async fn unsupported_capability_gates_locally_without_a_request() {
        // Server advertises nothing but sync.
        let caps = json!({"textDocumentSync": 2});
        let (service, server_task) = fake_service(caps, replies(vec![])).await;
        let err = service
            .hover("file:///ws/main.rs", pos(0, 0))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            NavigationError::Unsupported {
                feature: NavigationFeature::Hover,
                ..
            }
        ));
        let seen = finish(service, server_task).await;
        assert!(
            seen.is_empty(),
            "gated request must not reach the server: {seen:?}"
        );
    }

    #[tokio::test]
    async fn method_not_found_maps_to_unsupported_and_other_rpcs_propagate() {
        let service_replies = replies(vec![
            (
                "textDocument/hover",
                FakeReply::Error {
                    code: ERROR_METHOD_NOT_FOUND,
                    message: "no hover here".to_string(),
                },
            ),
            (
                "textDocument/rename",
                FakeReply::Error {
                    code: ERROR_INVALID_PARAMS,
                    message: "bad name".to_string(),
                },
            ),
        ]);
        let (service, server_task) = fake_service(all_providers_caps(), service_replies).await;
        let uri = "file:///ws/main.rs";

        let err = service.hover(uri, pos(0, 0)).await.unwrap_err();
        assert!(matches!(
            err,
            NavigationError::Unsupported {
                feature: NavigationFeature::Hover,
                ..
            }
        ));

        let err = service
            .rename(uri, pos(0, 0), "new_name")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            NavigationError::Lsp(LspError::Rpc {
                code: ERROR_INVALID_PARAMS,
                ..
            })
        ));

        // Locally-invalid names never reach the server.
        let err = service
            .rename(uri, pos(0, 0), "not valid")
            .await
            .unwrap_err();
        assert!(matches!(err, NavigationError::InvalidName(_)));
        assert!(matches!(
            service.rename(uri, pos(0, 0), "").await,
            Err(NavigationError::InvalidName(_))
        ));

        // A malformed URI is rejected locally too.
        assert!(matches!(
            service.hover("not a uri", pos(0, 0)).await,
            Err(NavigationError::InvalidUri(_))
        ));

        let seen = finish(service, server_task).await;
        let methods: Vec<&str> = seen.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["textDocument/hover", "textDocument/rename"]);
    }

    #[tokio::test]
    async fn overlapping_rename_edit_from_server_is_rejected() {
        let service_replies = replies(vec![(
            "textDocument/rename",
            FakeReply::Result(json!({"changes": {"file:///ws/main.rs": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}}, "newText": "x"},
                {"range": {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 8}}, "newText": "y"},
            ]}})),
        )]);
        let (service, server_task) = fake_service(all_providers_caps(), service_replies).await;
        let err = service
            .rename("file:///ws/main.rs", pos(0, 1), "renamed")
            .await
            .unwrap_err();
        assert!(matches!(err, NavigationError::InvalidWorkspaceEdit(_)));
        let _ = finish(service, server_task).await;
    }
}
