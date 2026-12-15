//! LSP request-parameter builders and response normalizers for the
//! shell (issue #260), over the pure logic in `kestrel-lsp`: the
//! shell keeps its own JSON-RPC client (over the remote frame
//! bridge in [`crate::remote`] or a local transport), and these
//! exports build the params documents it must send and normalize
//! the result documents it receives into display-ready shapes.
//!
//! - [`kestrel_lsp_initialize_params_json`] turns launch-plan JSON
//!   (see [`crate::remote::kestrel_lsp_launch_plan`]) plus optional
//!   caller capabilities into an `initialize` params document.
//! - [`kestrel_lsp_completion_params_json`] /
//!   [`kestrel_lsp_position_params_json`] build position-based
//!   request params (completion, hover, definition, signature help
//!   all share the latter shape).
//! - [`kestrel_lsp_normalize_hover_json`] reduces a `Hover` result
//!   to display markdown; [`kestrel_lsp_normalize_goto_json`]
//!   reduces any `GotoDefinitionResponse` variant to a flat target
//!   array. JSON `null` results (server returned nothing) are
//!   well-defined empty answers, not errors.
//! - `kestrel_lsp_did_*_params_json` builders (issue #298) cover the
//!   text-document sync notifications (full-sync model).
//!
//! All JSON in/out; outs are zeroed on error per the crate
//! contract. Nothing here performs I/O.

use std::ffi::c_char;
use std::path::Path;
use std::str::FromStr;

use kestrel_lsp::client::{default_client_capabilities, initialize_params};
use kestrel_lsp::completion::{completion_params, CompletionTrigger};
use kestrel_lsp::navigation::{normalize_goto_response, HoverInfo};
use serde_json::{json, Value};

use crate::{
    guard_status, json_out, optional_string, required_string, string_out, KestrelStatus,
    KestrelString,
};

/// Zeroes `out` after the standard null check. Returns the status
/// to report when `out` is null.
/// # Safety
/// When `out` is non-null the caller guarantees it is writable for
/// one [`KestrelString`].
unsafe fn zero_out_checked(out: *mut KestrelString) -> Result<(), KestrelStatus> {
    if out.is_null() {
        return Err(KestrelStatus::InvalidArgument);
    }
    // SAFETY: caller guarantees `out` writable.
    unsafe { *out = KestrelString::EMPTY };
    Ok(())
}

/// Required string argument with the launch-plan discrimination:
/// null pointer → [`KestrelStatus::NullString`], invalid UTF-8 →
/// [`KestrelStatus::InvalidUtf8`].
/// # Safety
/// `text` must be a valid NUL-terminated string or null.
unsafe fn required_arg(text: *const c_char) -> Result<String, KestrelStatus> {
    // SAFETY: caller guarantees `text` NUL-terminated or null.
    unsafe { required_string(text) }.map_err(|_| {
        if text.is_null() {
            KestrelStatus::NullString
        } else {
            KestrelStatus::InvalidUtf8
        }
    })
}

/// Optional string argument; invalid UTF-8 →
/// [`KestrelStatus::InvalidUtf8`].
/// # Safety
/// `text` must be a valid NUL-terminated string or null.
unsafe fn optional_arg(text: *const c_char) -> Result<Option<String>, KestrelStatus> {
    // SAFETY: caller guarantees `text` NUL-terminated or null.
    unsafe { optional_string(text) }.map_err(|_| KestrelStatus::InvalidUtf8)
}

fn initialize_params_impl(
    plan_json: &str,
    capabilities_json: Option<&str>,
    out: *mut KestrelString,
) -> KestrelStatus {
    let invalid = KestrelStatus::InvalidArgument;
    let plan: Value = match serde_json::from_str(plan_json) {
        Ok(value) => value,
        Err(_) => return invalid,
    };
    let Some(plan_obj) = plan.as_object() else {
        return invalid;
    };
    let root_path = match plan_obj.get("root_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(root)) if !root.is_empty() => Some(root.clone()),
        Some(_) => return invalid,
    };
    let capabilities = match capabilities_json {
        None => default_client_capabilities(),
        Some(text) if text.trim().is_empty() => default_client_capabilities(),
        Some(text) => {
            let value: Value = match serde_json::from_str(text) {
                Ok(value) => value,
                Err(_) => return invalid,
            };
            match serde_json::from_value(value) {
                Ok(caps) => caps,
                Err(_) => return invalid,
            }
        }
    };
    let folder = match &root_path {
        Some(root) => {
            let uri_text = kestrel_lsp::remote::path_to_file_uri(root);
            let uri = match lsp_types::Uri::from_str(&uri_text) {
                Ok(uri) => uri,
                Err(_) => return invalid,
            };
            let name = Path::new(root)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "workspace".to_string());
            Some(lsp_types::WorkspaceFolder { uri, name })
        }
        None => None,
    };
    let mut params = initialize_params(folder.as_ref().cloned().map(|f| vec![f]), capabilities);
    #[allow(deprecated)]
    {
        // Older servers (and jdtls fallbacks) still read rootUri.
        params.root_uri = folder.as_ref().map(|f| f.uri.clone());
    }
    match plan_obj.get("initialization_options") {
        Some(value) if !value.is_null() => {
            params.initialization_options = Some(value.clone());
        }
        _ => {}
    }
    match serde_json::to_value(&params) {
        Ok(document) => {
            // SAFETY: `out` checked writable by the caller wrapper.
            unsafe { json_out(out, &document) }
        }
        Err(_) => invalid,
    }
}

/// Builds an `initialize` request params document from launch-plan
/// JSON (the output of
/// [`kestrel_lsp_launch_plan`](crate::remote::kestrel_lsp_launch_plan)
/// / `kestrel_lsp_launch_plan_with_settings`): `root_path` becomes
/// `rootUri` + one workspace folder, `initialization_options` is
/// forwarded when non-null. `capabilities_json` (nullable) supplies
/// caller `ClientCapabilities` JSON; null/empty uses the engine
/// defaults ([`default_client_capabilities`]). Malformed inputs
/// report [`KestrelStatus::InvalidArgument`] with `out` zeroed.
///
/// # Safety
/// `plan_json` must be a valid NUL-terminated string or null
/// (reported); `capabilities_json` likewise or null; `out` must be
/// writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_initialize_params_json(
    plan_json: *const c_char,
    capabilities_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let plan_json = match unsafe { required_arg(plan_json) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let capabilities = match unsafe { optional_arg(capabilities_json) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        initialize_params_impl(&plan_json, capabilities.as_deref(), out)
    })
}

fn completion_params_impl(
    uri: &str,
    line: u32,
    character: u32,
    trigger: CompletionTrigger,
    out: *mut KestrelString,
) -> KestrelStatus {
    let position = lsp_types::Position { line, character };
    match completion_params(uri, position, &trigger) {
        Ok(params) => match serde_json::to_value(&params) {
            Ok(document) => {
                // SAFETY: `out` checked writable by the caller wrapper.
                unsafe { json_out(out, &document) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        },
        Err(_) => KestrelStatus::InvalidArgument,
    }
}

/// Builds `CompletionParams` JSON for `uri` at (`line`,
/// `character`). `trigger_kind`: 1 = manual, 2 = trigger character
/// (`trigger_character` required, non-empty), 3 = incomplete-list
/// refresh; any other value reports
/// [`KestrelStatus::InvalidArgument`]. An unparsable `uri` likewise.
///
/// # Safety
/// `uri`/`trigger_character` must be valid NUL-terminated strings
/// or null (`trigger_character` only; reported when required);
/// `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_completion_params_json(
    uri: *const c_char,
    line: u32,
    character: u32,
    trigger_kind: i32,
    trigger_character: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let trigger = match trigger_kind {
            1 => CompletionTrigger::Manual,
            2 => {
                let ch = match unsafe { optional_arg(trigger_character) } {
                    Ok(text) => text,
                    Err(status) => return status,
                };
                match ch {
                    Some(ch) if !ch.is_empty() => CompletionTrigger::TriggerCharacter(ch),
                    _ => return KestrelStatus::InvalidArgument,
                }
            }
            3 => CompletionTrigger::IncompleteRefresh,
            _ => return KestrelStatus::InvalidArgument,
        };
        completion_params_impl(&uri, line, character, trigger, out)
    })
}

fn position_params_impl(
    uri: &str,
    line: u32,
    character: u32,
    out: *mut KestrelString,
) -> KestrelStatus {
    let parsed = match lsp_types::Uri::from_str(uri) {
        Ok(uri) => uri,
        Err(_) => return KestrelStatus::InvalidArgument,
    };
    let params = lsp_types::TextDocumentPositionParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: parsed },
        position: lsp_types::Position { line, character },
    };
    match serde_json::to_value(&params) {
        Ok(document) => {
            // SAFETY: `out` checked writable by the caller wrapper.
            unsafe { json_out(out, &document) }
        }
        Err(_) => KestrelStatus::InvalidArgument,
    }
}

/// Builds `TextDocumentPositionParams` JSON — the shared params
/// shape for hover, definition, references, and signature help.
///
/// # Safety
/// `uri` must be a valid NUL-terminated string or null (reported);
/// `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_position_params_json(
    uri: *const c_char,
    line: u32,
    character: u32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        position_params_impl(&uri, line, character, out)
    })
}

/// Normalizes a `Hover` result JSON document to display markdown
/// written to `out` as a plain (non-JSON) string: `MarkupContent`
/// verbatim, `MarkedString` language blocks fenced, arrays joined.
/// JSON `null` (no hover) yields an empty string with
/// [`KestrelStatus::Ok`]. Malformed JSON or a non-Hover document
/// reports [`KestrelStatus::InvalidArgument`] with `out` zeroed.
///
/// # Safety
/// `response_json` must be a valid NUL-terminated string or null
/// (reported); `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_normalize_hover_json(
    response_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let text = match unsafe { required_arg(response_json) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => return KestrelStatus::InvalidArgument,
        };
        if value.is_null() {
            // SAFETY: `out` checked writable above.
            return unsafe { string_out(out, b"") };
        }
        let hover: lsp_types::Hover = match serde_json::from_value(value) {
            Ok(hover) => hover,
            Err(_) => return KestrelStatus::InvalidArgument,
        };
        let markdown = HoverInfo::from_hover(hover).markdown;
        // SAFETY: `out` checked writable above.
        unsafe { string_out(out, markdown.as_bytes()) }
    })
}

/// Normalizes any `GotoDefinitionResponse` JSON variant (scalar
/// `Location`, array, or `LocationLink` array) to a flat JSON array
/// of `{uri, target_range, target_selection_range,
/// origin_selection_range|null}`. JSON `null` yields `"[]"` with
/// [`KestrelStatus::Ok`]. Malformed JSON or a non-conforming
/// document reports [`KestrelStatus::InvalidArgument`] with `out`
/// zeroed.
///
/// # Safety
/// `response_json` must be a valid NUL-terminated string or null
/// (reported); `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_normalize_goto_json(
    response_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let text = match unsafe { required_arg(response_json) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => return KestrelStatus::InvalidArgument,
        };
        if value.is_null() {
            // SAFETY: `out` checked writable above.
            return unsafe { string_out(out, b"[]") };
        }
        let response: lsp_types::GotoDefinitionResponse = match serde_json::from_value(value) {
            Ok(response) => response,
            Err(_) => return KestrelStatus::InvalidArgument,
        };
        let targets = normalize_goto_response(response);
        let mut items = Vec::with_capacity(targets.len());
        for target in &targets {
            let uri = serde_json::to_value(&target.uri).unwrap_or(Value::Null);
            let target_range = serde_json::to_value(target.target_range).unwrap_or(Value::Null);
            let target_selection_range =
                serde_json::to_value(target.target_selection_range).unwrap_or(Value::Null);
            let origin_selection_range =
                serde_json::to_value(target.origin_selection_range).unwrap_or(Value::Null);
            items.push(json!({
                "uri": uri,
                "target_range": target_range,
                "target_selection_range": target_selection_range,
                "origin_selection_range": origin_selection_range,
            }));
        }
        // SAFETY: `out` checked writable above.
        unsafe { json_out(out, &Value::Array(items)) }
    })
}

// ---------------------------------------------------------------------------
// Text-document sync notification params (issue #298)
// ---------------------------------------------------------------------------

fn parse_uri_arg(text: &str) -> Result<lsp_types::Uri, KestrelStatus> {
    lsp_types::Uri::from_str(text).map_err(|_| KestrelStatus::InvalidArgument)
}

/// Removes object keys whose value is JSON `null`. Full-sync change
/// events must omit `range`/`rangeLength` entirely rather than send
/// nulls some servers reject.
fn prune_null_keys(value: &mut Value, keys: &[&str]) {
    if let Value::Object(map) = value {
        for key in keys {
            if matches!(map.get(*key), Some(Value::Null)) {
                map.remove(*key);
            }
        }
    }
}

/// Builds `DidOpenTextDocumentParams` JSON for a newly opened
/// buffer, ready to wrap as a `textDocument/didOpen` notification.
///
/// # Safety
/// `uri`/`language_id`/`text` must be valid NUL-terminated strings
/// or null (reported); `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_did_open_params_json(
    uri: *const c_char,
    language_id: *const c_char,
    version: i32,
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let language_id = match unsafe { required_arg(language_id) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        if language_id.is_empty() {
            return KestrelStatus::InvalidArgument;
        }
        let text = match unsafe { required_arg(text) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let parsed = match parse_uri_arg(&uri) {
            Ok(uri) => uri,
            Err(status) => return status,
        };
        let params = lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem {
                uri: parsed,
                language_id,
                version,
                text,
            },
        };
        match serde_json::to_value(&params) {
            Ok(document) => {
                // SAFETY: `out` checked writable above.
                unsafe { json_out(out, &document) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

/// Builds `DidChangeTextDocumentParams` JSON carrying one
/// full-document content change (the whole buffer `text`, no
/// `range`), matching full-sync (`textDocumentSyncKind` 1)
/// declarations. Incremental range sync remains the shell's own
/// construction when it negotiates it.
///
/// # Safety
/// `uri`/`text` must be valid NUL-terminated strings or null
/// (reported); `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_did_change_params_json(
    uri: *const c_char,
    version: i32,
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let text = match unsafe { required_arg(text) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let parsed = match parse_uri_arg(&uri) {
            Ok(uri) => uri,
            Err(status) => return status,
        };
        let params = lsp_types::DidChangeTextDocumentParams {
            text_document: lsp_types::VersionedTextDocumentIdentifier {
                uri: parsed,
                version,
            },
            content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
        };
        match serde_json::to_value(&params) {
            Ok(mut document) => {
                if let Some(change) = document
                    .get_mut("contentChanges")
                    .and_then(Value::as_array_mut)
                    .and_then(|changes| changes.first_mut())
                {
                    prune_null_keys(change, &["range", "rangeLength"]);
                }
                // SAFETY: `out` checked writable above.
                unsafe { json_out(out, &document) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

/// Builds `DidCloseTextDocumentParams` JSON (`textDocument/didClose`).
///
/// # Safety
/// `uri` must be a valid NUL-terminated string or null (reported);
/// `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_did_close_params_json(
    uri: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let parsed = match parse_uri_arg(&uri) {
            Ok(uri) => uri,
            Err(status) => return status,
        };
        let params = lsp_types::DidCloseTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: parsed },
        };
        match serde_json::to_value(&params) {
            Ok(document) => {
                // SAFETY: `out` checked writable above.
                unsafe { json_out(out, &document) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

/// Builds `DidSaveTextDocumentParams` JSON (`textDocument/didSave`).
/// `text_or_null` is included as the `text` field only when
/// non-null (servers that did not negotiate save-text omit it).
///
/// # Safety
/// `uri`/`text_or_null` must be valid NUL-terminated strings or
/// null (`text_or_null` only; reported); `out` must be writable or
/// null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_did_save_params_json(
    uri: *const c_char,
    text_or_null: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let uri = match unsafe { required_arg(uri) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let text = match unsafe { optional_arg(text_or_null) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let parsed = match parse_uri_arg(&uri) {
            Ok(uri) => uri,
            Err(status) => return status,
        };
        let params = lsp_types::DidSaveTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: parsed },
            text,
        };
        match serde_json::to_value(&params) {
            Ok(mut document) => {
                prune_null_keys(&mut document, &["text"]);
                // SAFETY: `out` checked writable above.
                unsafe { json_out(out, &document) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

/// Normalizes a `WorkspaceEdit` result (rename, code actions that
/// return edits) into a flat operations JSON array the shell can
/// apply: each operation is `{kind:"text_edits", uri,
/// expected_version, edits:[{range, new_text, annotation_id}]}` or
/// `{kind:"create_file"|"rename_file"|"delete_file", ...flags}` in
/// the validated plan order — text edits within a document are in
/// descending range order, safe to apply sequentially. JSON `null`
/// yields `"[]"` with [`KestrelStatus::Ok`]. Malformed documents and
/// edits that fail plan validation (overlapping ranges, reversed
/// ranges, undefined annotation ids) report
/// [`KestrelStatus::InvalidArgument`] with `out` zeroed.
///
/// The matching request params are
/// [`kestrel_lsp_position_params_json`] plus a `newText` field the
/// shell adds.
///
/// # Safety
/// `response_json` must be a valid NUL-terminated string or null
/// (reported); `out` must be writable or null (reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_normalize_workspace_edit_json(
    response_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if let Err(status) = unsafe { zero_out_checked(out) } {
            return status;
        }
        let text = match unsafe { required_arg(response_json) } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => return KestrelStatus::InvalidArgument,
        };
        let plan =
            match kestrel_lsp::navigation::WorkspaceEditPlan::from_workspace_edit_value(value) {
                Ok(plan) => plan,
                Err(_) => return KestrelStatus::InvalidArgument,
            };
        let mut operations = Vec::with_capacity(plan.operations.len());
        for operation in &plan.operations {
            let item = match operation {
                kestrel_lsp::navigation::PlannedOperation::Edit(doc) => {
                    let edits: Vec<Value> = doc
                        .edits
                        .iter()
                        .map(|edit| {
                            json!({
                                "range": serde_json::to_value(edit.range).unwrap_or(Value::Null),
                                "new_text": edit.new_text,
                                "annotation_id": serde_json::to_value(&edit.annotation_id)
                                    .unwrap_or(Value::Null),
                            })
                        })
                        .collect();
                    json!({
                        "kind": "text_edits",
                        "uri": serde_json::to_value(&doc.uri).unwrap_or(Value::Null),
                        "expected_version": doc.expected_version,
                        "edits": edits,
                    })
                }
                kestrel_lsp::navigation::PlannedOperation::CreateFile {
                    uri,
                    overwrite,
                    ignore_if_exists,
                    annotation_id,
                } => json!({
                    "kind": "create_file",
                    "uri": serde_json::to_value(uri).unwrap_or(Value::Null),
                    "overwrite": overwrite,
                    "ignore_if_exists": ignore_if_exists,
                    "annotation_id": serde_json::to_value(annotation_id).unwrap_or(Value::Null),
                }),
                kestrel_lsp::navigation::PlannedOperation::RenameFile {
                    old_uri,
                    new_uri,
                    overwrite,
                    ignore_if_exists,
                    annotation_id,
                } => json!({
                    "kind": "rename_file",
                    "old_uri": serde_json::to_value(old_uri).unwrap_or(Value::Null),
                    "new_uri": serde_json::to_value(new_uri).unwrap_or(Value::Null),
                    "overwrite": overwrite,
                    "ignore_if_exists": ignore_if_exists,
                    "annotation_id": serde_json::to_value(annotation_id).unwrap_or(Value::Null),
                }),
                kestrel_lsp::navigation::PlannedOperation::DeleteFile {
                    uri,
                    recursive,
                    ignore_if_not_exists,
                    annotation_id,
                } => json!({
                    "kind": "delete_file",
                    "uri": serde_json::to_value(uri).unwrap_or(Value::Null),
                    "recursive": recursive,
                    "ignore_if_not_exists": ignore_if_not_exists,
                    "annotation_id": serde_json::to_value(annotation_id).unwrap_or(Value::Null),
                }),
            };
            operations.push(item);
        }
        // SAFETY: `out` checked writable above.
        unsafe { json_out(out, &Value::Array(operations)) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    /// Reads a core-owned out-string and frees it.
    /// # Safety-caller: `out` was just written by an export.
    unsafe fn read_out(out: &KestrelString) -> String {
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(
            unsafe { crate::kestrel_string_free(out) },
            KestrelStatus::Ok
        );
        String::from_utf8(bytes).unwrap()
    }

    fn c(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    const URI: &str = "file:///ws/sub/src/main/java/aoc/day01/Day01.java";

    fn initialize(plan: &str, caps: Option<&str>) -> (KestrelStatus, String) {
        let mut out = KestrelString::EMPTY;
        let caps_c = caps.map(c);
        let status = unsafe {
            kestrel_lsp_initialize_params_json(
                c(plan).as_ptr(),
                caps_c.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                &mut out,
            )
        };
        let text = if out.ptr.is_null() {
            String::new()
        } else {
            unsafe { read_out(&out) }
        };
        (status, text)
    }

    #[test]
    fn initialize_params_from_launch_plan() {
        let (status, text) = initialize(
            r#"{"root_path":"/ws","initialization_options":{"java":{"x":1}}}"#,
            None,
        );
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["rootUri"], "file:///ws");
        assert_eq!(doc["workspaceFolders"][0]["uri"], "file:///ws");
        assert_eq!(doc["workspaceFolders"][0]["name"], "ws");
        assert_eq!(doc["initializationOptions"]["java"]["x"], 1);
        assert_eq!(doc["clientInfo"]["name"], "kestrel");
        assert!(doc["capabilities"].is_object());

        // Caller capabilities win over defaults.
        let (status, text) = initialize(
            r#"{"root_path":"/ws"}"#,
            Some(r#"{"textDocument":{"hover":{}}}"#),
        );
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["capabilities"], json!({"textDocument": {"hover": {}}}));

        // Null root: no folders, no rootUri.
        let (status, text) = initialize(r#"{"root_path":null}"#, None);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert!(doc["workspaceFolders"].is_null());
        assert!(doc["rootUri"].is_null());

        // Malformed plan / capabilities JSON.
        for (plan, caps) in [
            ("[]", None),
            ("not json", None),
            (r#"{"root_path":3}"#, None),
            (r#"{"root_path":"/ws"}"#, Some("not json")),
            (r#"{"root_path":"/ws"}"#, Some(r#"{"textDocument":3}"#)),
        ] {
            let (status, text) = initialize(plan, caps);
            assert_eq!(
                status,
                KestrelStatus::InvalidArgument,
                "plan={plan} caps={caps:?}"
            );
            assert!(text.is_empty(), "plan={plan} caps={caps:?}");
        }
    }

    #[test]
    fn completion_params_by_trigger_kind() {
        let call = |kind: i32, ch: Option<&str>| {
            let mut out = KestrelString::EMPTY;
            let ch_c = ch.map(c);
            let status = unsafe {
                kestrel_lsp_completion_params_json(
                    c(URI).as_ptr(),
                    4,
                    10,
                    kind,
                    ch_c.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                    &mut out,
                )
            };
            let text = if out.ptr.is_null() {
                String::new()
            } else {
                unsafe { read_out(&out) }
            };
            (status, text)
        };

        let (status, text) = call(2, Some("."));
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["textDocument"]["uri"], URI);
        assert_eq!(doc["position"], json!({"line": 4, "character": 10}));
        assert_eq!(doc["context"]["triggerKind"], 2);
        assert_eq!(doc["context"]["triggerCharacter"], ".");

        let (status, text) = call(1, None);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["context"]["triggerKind"], 1);
        assert!(doc["context"]["triggerCharacter"].is_null());

        let (status, text) = call(3, None);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["context"]["triggerKind"], 3);

        // Kind 2 without a character, unknown kinds: InvalidArgument.
        assert_eq!(call(2, None).0, KestrelStatus::InvalidArgument);
        assert_eq!(call(2, Some("")).0, KestrelStatus::InvalidArgument);
        assert_eq!(call(99, None).0, KestrelStatus::InvalidArgument);
        assert_eq!(call(0, None).0, KestrelStatus::InvalidArgument);

        // Bad URI rejected.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_completion_params_json(
                    c("not a uri").as_ptr(),
                    0,
                    0,
                    1,
                    std::ptr::null(),
                    &mut out,
                )
            },
            KestrelStatus::InvalidArgument
        );
    }

    #[test]
    fn position_params_shape_and_errors() {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_position_params_json(c(URI).as_ptr(), 7, 3, &mut out) },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc["textDocument"]["uri"], URI);
        assert_eq!(doc["position"], json!({"line": 7, "character": 3}));

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_position_params_json(c("::bad").as_ptr(), 0, 0, &mut out) },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null());

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_position_params_json(std::ptr::null(), 0, 0, &mut out) },
            KestrelStatus::NullString
        );
    }

    fn hover(text: &str) -> (KestrelStatus, String) {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_lsp_normalize_hover_json(c(text).as_ptr(), &mut out) };
        let body = if out.ptr.is_null() {
            String::new()
        } else {
            unsafe { read_out(&out) }
        };
        (status, body)
    }

    #[test]
    fn hover_normalizer_shapes() {
        let (status, text) = hover(r#"{"contents":{"kind":"markdown","value":"**solve**"}}"#);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(text, "**solve**");

        let (status, text) = hover(r#"{"contents":{"language":"java","value":"int solve()"}}"#);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(text, "```java\nint solve()\n```");

        let (status, text) = hover(r#"{"contents":["first","second"]}"#);
        assert_eq!(status, KestrelStatus::Ok);
        assert!(text.contains("first") && text.contains("second"), "{text}");

        // Null result: empty answer, Ok.
        let (status, text) = hover("null");
        assert_eq!(status, KestrelStatus::Ok);
        assert!(text.is_empty());

        for bad in ["not json", "{}", r#"{"contents":3}"#] {
            assert_eq!(hover(bad).0, KestrelStatus::InvalidArgument, "{bad}");
        }
    }

    fn goto(text: &str) -> (KestrelStatus, String) {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_lsp_normalize_goto_json(c(text).as_ptr(), &mut out) };
        let body = if out.ptr.is_null() {
            String::new()
        } else {
            unsafe { read_out(&out) }
        };
        (status, body)
    }

    const RANGE: &str = r#"{"start":{"line":1,"character":2},"end":{"line":1,"character":6}}"#;

    #[test]
    fn goto_normalizer_variants() {
        // LocationLink array (what jdtls returns).
        let link = format!(
            r#"[{{"targetUri":"file:///ws/B.java","targetRange":{RANGE},"targetSelectionRange":{RANGE},"originSelectionRange":{RANGE}}}]"#
        );
        let (status, text) = goto(&link);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc.as_array().unwrap().len(), 1);
        assert_eq!(doc[0]["uri"], "file:///ws/B.java");
        assert_eq!(doc[0]["target_selection_range"]["start"]["character"], 2);
        assert_eq!(doc[0]["origin_selection_range"]["end"]["character"], 6);

        // Scalar Location.
        let scalar = format!(r#"{{"uri":"file:///ws/B.java","range":{RANGE}}}"#);
        let (status, text) = goto(&scalar);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc.as_array().unwrap().len(), 1);
        assert!(doc[0]["origin_selection_range"].is_null());

        // Null result → "[]".
        let (status, text) = goto("null");
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(text, "[]");

        for bad in ["not json", "{}"] {
            assert_eq!(goto(bad).0, KestrelStatus::InvalidArgument, "{bad}");
        }
    }

    #[test]
    fn did_open_params_shape_and_errors() {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_open_params_json(
                    c(URI).as_ptr(),
                    c("java").as_ptr(),
                    3,
                    c("class Day01 {}\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc["textDocument"]["uri"], URI);
        assert_eq!(doc["textDocument"]["languageId"], "java");
        assert_eq!(doc["textDocument"]["version"], 3);
        assert_eq!(doc["textDocument"]["text"], "class Day01 {}\n");

        // Empty language id rejected; null language id reported.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_open_params_json(
                    c(URI).as_ptr(),
                    c("").as_ptr(),
                    1,
                    c("").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::InvalidArgument
        );
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_open_params_json(
                    c(URI).as_ptr(),
                    std::ptr::null(),
                    1,
                    c("").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::NullString
        );

        // Bad URI rejected with a zeroed out.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe {
                kestrel_lsp_did_open_params_json(
                    c("::bad").as_ptr(),
                    c("java").as_ptr(),
                    1,
                    c("").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null() && out.len == 0);
    }

    #[test]
    fn did_change_close_save_params_shapes() {
        // didChange: one full-document change, range keys omitted.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_change_params_json(
                    c(URI).as_ptr(),
                    4,
                    c("class Day02 {}\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc["textDocument"]["uri"], URI);
        assert_eq!(doc["textDocument"]["version"], 4);
        let changes = doc["contentChanges"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["text"], "class Day02 {}\n");
        assert!(changes[0].get("range").is_none(), "{doc}");
        assert!(changes[0].get("rangeLength").is_none(), "{doc}");

        // didClose: bare identifier.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_did_close_params_json(c(URI).as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc, json!({"textDocument": {"uri": URI}}));

        // didSave without text: no text field.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_save_params_json(c(URI).as_ptr(), std::ptr::null(), &mut out)
            },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc["textDocument"]["uri"], URI);
        assert!(doc.get("text").is_none(), "{doc}");

        // didSave with text: field present.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_did_save_params_json(c(URI).as_ptr(), c("saved\n").as_ptr(), &mut out)
            },
            KestrelStatus::Ok
        );
        let doc: Value = serde_json::from_str(&unsafe { read_out(&out) }).unwrap();
        assert_eq!(doc["text"], "saved\n");

        // Null out reported.
        assert_eq!(
            unsafe { kestrel_lsp_did_close_params_json(c(URI).as_ptr(), std::ptr::null_mut()) },
            KestrelStatus::InvalidArgument
        );
    }

    fn workspace_edit(text: &str) -> (KestrelStatus, String) {
        let mut out = KestrelString::EMPTY;
        let status =
            unsafe { kestrel_lsp_normalize_workspace_edit_json(c(text).as_ptr(), &mut out) };
        let body = if out.ptr.is_null() {
            String::new()
        } else {
            unsafe { read_out(&out) }
        };
        (status, body)
    }

    #[test]
    fn workspace_edit_normalizer_shapes() {
        // Plain changes map (what jdtls rename returns): edits come
        // back in descending range order (plan order = apply order).
        let edit = format!(
            r#"{{"changes":{{"file:///ws/A.java":[{{"range":{RANGE},"newText":"solve2"}},{{"range":{{"start":{{"line":3,"character":0}},"end":{{"line":3,"character":5}}}},"newText":"solve2"}}]}}}}"#
        );
        let (status, text) = workspace_edit(&edit);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc.as_array().unwrap().len(), 1);
        assert_eq!(doc[0]["kind"], "text_edits");
        assert_eq!(doc[0]["uri"], "file:///ws/A.java");
        assert!(doc[0]["expected_version"].is_null());
        let edits = doc[0]["edits"].as_array().unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0]["range"]["start"]["line"], 3);
        assert_eq!(edits[0]["new_text"], "solve2");
        assert!(edits[0]["annotation_id"].is_null());

        // documentChanges with a text edit (versioned) + file ops.
        let edit = format!(
            r#"{{"documentChanges":[{{"textDocument":{{"uri":"file:///ws/B.java","version":7}},"edits":[{{"range":{RANGE},"newText":"x"}}]}},{{"kind":"create","uri":"file:///ws/C.java"}}]}}"#
        );
        let (status, text) = workspace_edit(&edit);
        assert_eq!(status, KestrelStatus::Ok);
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc[0]["kind"], "text_edits");
        assert_eq!(doc[0]["expected_version"], 7);
        assert_eq!(doc[1]["kind"], "create_file");
        assert_eq!(doc[1]["uri"], "file:///ws/C.java");
        assert_eq!(doc[1]["overwrite"], false);

        // Null result -> "[]".
        let (status, text) = workspace_edit("null");
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(text, "[]");

        // Overlapping edits fail plan validation -> InvalidArgument.
        let edit = format!(
            r#"{{"changes":{{"file:///ws/A.java":[{{"range":{RANGE},"newText":"a"}},{{"range":{RANGE},"newText":"b"}}]}}}}"#
        );
        assert_eq!(workspace_edit(&edit).0, KestrelStatus::InvalidArgument);

        for bad in ["not json", "[]", r#"{"changes":3}"#] {
            assert_eq!(
                workspace_edit(bad).0,
                KestrelStatus::InvalidArgument,
                "{bad}"
            );
        }
    }
}
