//! Remote workspace C ABI for the Swift shell (issue #202).
//!
//! A frame-bridge over `kestrel-remote-proto` for everything the
//! shell does against a remote workspace over one framed connection:
//! the `Hello` handshake, `FsRead`/`FsWrite`/`FsList`/`FsStat`,
//! the protocol-v2 filesystem mutations `FsCopy`/`FsRename`/
//! `FsCreateDir`/`FsRemove` (issue #515; gated on the negotiated
//! protocol being ≥ 2 with the `fs_mutate` capability — see the
//! builders), `FsWatch` subscriptions, host-side `Search`, `Cancel`,
//! and the language-server pipe primitives (`LspSpawn`/`LspData`/
//! `LspClose`). Like [`crate::tasks`], the engine performs no I/O:
//! builders allocate a request id and return the encoded frame to
//! send; [`kestrel_remote_feed_frame`] routes each incoming frame by
//! id, drops stale/foreign frames, and queues typed events. Paths
//! are daemon-side strings, exactly as the protocol carries them.
//!
//! All exports follow the crate contract in [`crate`]: panic-guarded,
//! [`KestrelStatus`] errors, core-owned [`KestrelString`] bytes out
//! freed with [`kestrel_string_free`](crate::kestrel_string_free),
//! outs zeroed on error. Handles are not thread-safe; drive one
//! workspace from the shell's connection thread.
//!
//! # Ids and pending requests
//!
//! Ids are allocated from 1 upward and never reused while pending
//! (the counter wraps past `u64::MAX` skipping 0). A frame whose id
//! is not pending — stale after completion, a foreign session's —
//! is `ignored`: no events, no state change. Unary requests
//! (`FsRead`, …) leave the pending set on their terminal reply;
//! watches, searches, and LSP sessions stay pending until their
//! `Exit`/`Error`. [`kestrel_remote_status`] lists what is pending.
//! [`kestrel_remote_cancel`] takes any target id; cancelling an
//! unknown id is not an error (the daemon ignores it too). The
//! pending set is capped at 1024 entries: past the cap builders
//! fail with `InvalidArgument` (except `Cancel`, so the table can
//! always be drained) instead of growing without bound behind a
//! daemon that never replies; reporting a lost connection clears
//! the set wholesale.
//! When the connection itself dies (the shell owns the socket, so
//! only the shell sees the drop — iPad sleep, Wi-Fi loss, daemon
//! exit), call [`kestrel_remote_connection_lost`]: it terminates
//! every pending id with one synthesized terminal `error` event
//! and clears the pending set, so nothing waits forever for frames
//! from a dead session and a reconnected shell starts clean.
//!
//! # Events
//!
//! JSON objects, delivered like the task surface: poll with
//! [`kestrel_remote_next_event`] (`NoEvent` = drained, 1024-event cap
//! dropping oldest) and/or register the synchronous
//! [`kestrel_remote_set_event_callback`] (invoked on the feeding
//! thread during `feed_frame`; must not re-enter the same handle).
//! Kinds:
//!
//! - `{"kind":"pong","id":…,"protocol":…,"version":…,"capabilities":{…}}`
//! - `{"kind":"ack","id":…}` (also answers `Cancel`)
//! - `{"kind":"fs_read","id":…,"path":…,"data":…,"eof":bool}`
//! - `{"kind":"fs_list","id":…,"path":…,"entries":[{name,path,kind,size,modified_unix_secs}]}`
//! - `{"kind":"fs_stat","id":…,"stat":{path,kind,size,modified_unix_secs,readonly}}`
//! - `{"kind":"fs_watch","id":…,"event":{"type":"created"|"modified"|"removed","path":…}|{"type":"renamed","from":…,"to":…}}`
//! - `{"kind":"search_hit","id":…,"hit":{path,line,column,text}}`
//! - `{"kind":"lsp_spawned","id":…}` / `{"kind":"lsp_data","id":…,"data":…}`
//! - `{"kind":"exit","id":…,"code":…}` /
//!   `{"kind":"error","id":…,"code":"not_found"|…,"message":…}`
//! - `{"kind":"output",…}` / `{"kind":"pty_opened",…}` /
//!   `{"kind":"pty_output",…}` — generic pass-throughs for ids this
//!   handle happens to track (PTY/Exec are owned by other surfaces).
//!
//! `kind` on entries is `file|directory|symlink|other`;
//! `size`/`modified_unix_secs`/`column` are numbers or null.
//!
//! # LSP launch plans
//!
//! [`kestrel_lsp_launch_plan`] is the pure half of remote LSP: given
//! a daemon-side file path it returns the builtin registry's launch
//! plan (server, command, args, root, `initializationOptions`,
//! `workspace/configuration` document, language ids) as JSON, or
//! JSON null for unknown extensions. Pass the workspace `root`
//! explicitly to override root detection; with a null root and an
//! absolute `path`, the launch-plan helpers probe the local
//! filesystem from the file's directory (strong markers such as
//! Gradle's `settings.gradle` first — issue #361), falling back to
//! the file's parent directory when no marker is found, which is
//! also what daemon-side paths (absent locally) always get.
//! [`kestrel_lsp_launch_plan_with_settings`] is the settings-aware
//! sibling: it additionally honors `languages.<language>.lsp`
//! (enabled flag, configured command/args) from a settings document.
//! Before spawning, the shell probes the daemon host for the
//! server executable (issue #300): [`kestrel_lsp_probe_request`]
//! returns the candidates and the probe invocation to run over
//! the capability-gated `Exec` channel, and
//! [`kestrel_lsp_launch_plan_with_probe`] turns the collected
//! probe stdout into a launch plan — JSON `null` when the probe
//! confirmed no candidate (the server is not installed on the
//! host), instead of blindly spawning the registry default and
//! failing opaquely.
//! Hosting an
//! `LspClient` over the pipe (tokio) is deliberately not done here:
//! the shell feeds `lsp_data` event bytes to its client of choice
//! and sends client output back via [`kestrel_remote_lsp_data`].
//!
//! # Example
//!
//! ```
//! use kestrel_capi::remote::*;
//! use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
//! use kestrel_remote_proto::{decode, encode, Request, Response};
//!
//! unsafe {
//!     let ws = kestrel_remote_workspace_new();
//!     assert!(!ws.is_null());
//!     let mut frame = KestrelString::EMPTY;
//!     let mut id = 0u64;
//!     assert_eq!(
//!         kestrel_remote_fs_read(ws, c"/work/app/main.rs".as_ptr(), -1, -1, &mut frame, &mut id),
//!         KestrelStatus::Ok
//!     );
//!     let bytes = std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len);
//!     let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
//!     assert_eq!(req.id(), id);
//!     assert_eq!(kestrel_string_free(&frame), KestrelStatus::Ok);
//!
//!     let reply = encode(&Response::FsReadResult {
//!         id,
//!         path: "/work/app/main.rs".into(),
//!         data: "fn main() {}\n".into(),
//!         eof: true,
//!     });
//!     let mut effects = KestrelString::EMPTY;
//!     assert_eq!(
//!         kestrel_remote_feed_frame(ws, reply.as_ptr(), reply.len(), &mut effects),
//!         KestrelStatus::Ok
//!     );
//!     assert_eq!(kestrel_string_free(&effects), KestrelStatus::Ok);
//!     let mut event = KestrelString::EMPTY;
//!     assert_eq!(kestrel_remote_next_event(ws, &mut event), KestrelStatus::Ok);
//!     let event_text = std::str::from_utf8(std::slice::from_raw_parts(event.ptr.cast::<u8>(), event.len)).unwrap();
//!     assert!(event_text.contains("\"fs_read\""), "{event_text}");
//!     assert_eq!(kestrel_string_free(&event), KestrelStatus::Ok);
//!     assert_eq!(kestrel_remote_workspace_close(ws), KestrelStatus::Ok);
//! }
//! ```

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void};
use std::path::Path;

use kestrel_lsp::registry::{LaunchPlan, ServerRegistry};
use kestrel_remote_proto::{
    Capabilities, EnvEntry, ErrorCode, FsEntry, FsKind, FsStat, Request, Response, SearchHit,
    WatchEvent, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::{
    guard, guard_status, json_out, optional_string, required_string, string_out, KestrelStatus,
    KestrelString,
};

/// What sort of request an allocated id is waiting on. Only used
/// for routing/cleanup and the `lsp_data`/`lsp_close` session check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Unary,
    Watch,
    Search,
    Lsp,
}

/// Opaque remote-workspace handle. Created by
/// [`kestrel_remote_workspace_new`], released by
/// [`kestrel_remote_workspace_close`]; never construct or inspect one
/// directly.
pub struct KestrelRemoteWorkspace {
    next_id: u64,
    pending: HashMap<u64, PendingKind>,
    last_error: String,
    events: VecDeque<Value>,
    event_callback: KestrelRemoteEventCallback,
    event_user_data: *mut c_void,
    /// Protocol major negotiated by the session's `Pong`, once one has
    /// been fed; `None` before (builders then stay permissive, like
    /// every other builder here — the daemon enforces its own gate).
    negotiated_protocol: Option<u32>,
    /// Whether the negotiated set carried `fs_mutate` (protocol v2).
    negotiated_fs_mutate: bool,
}

/// Receives one queued event's JSON bytes synchronously on the
/// thread calling [`kestrel_remote_feed_frame`], before that call
/// writes its effects JSON. Bytes are valid only for the call
/// duration. Must not call back into the same workspace handle.
/// Polling [`kestrel_remote_next_event`] sees the same events.
pub type KestrelRemoteEventCallback = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>;

/// Cap on queued (unpolled) events; oldest are dropped beyond it,
/// mirroring the editor/task queues.
const MAX_QUEUED_EVENTS: usize = 1024;

/// Cap on pending (unanswered) requests. A builder normally runs
/// only after the previous terminal frame was fed back, so this is
/// far above legitimate use; it exists so a wedged daemon that
/// never replies cannot grow the pending map without bound while
/// the shell retries. New builders fail with `InvalidArgument`
/// (outs zeroed) at the cap — except `Cancel`, which stays
/// available so a full table can always be drained. Reporting a
/// lost connection clears the whole set (see
/// [`kestrel_remote_connection_lost`]).
const MAX_PENDING_REQUESTS: usize = 1024;

// ---------------------------------------------------------------------------
// Inner helpers.
// ---------------------------------------------------------------------------

unsafe fn state_mut<'a>(
    ws: *mut KestrelRemoteWorkspace,
) -> Result<&'a mut KestrelRemoteWorkspace, KestrelStatus> {
    if ws.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &mut *ws })
}

unsafe fn state_ref<'a>(
    ws: *const KestrelRemoteWorkspace,
) -> Result<&'a KestrelRemoteWorkspace, KestrelStatus> {
    if ws.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &*ws })
}

/// Zeroes a string out-parameter.
///
/// # Safety
/// `out` must be writable for one `KestrelString` (checked by caller).
unsafe fn zero_out(out: *mut KestrelString) {
    unsafe { *out = KestrelString::EMPTY };
}

/// Records `message` as the handle's sticky error and returns
/// `status`.
fn fail(
    state: &mut KestrelRemoteWorkspace,
    status: KestrelStatus,
    message: impl Into<String>,
) -> KestrelStatus {
    state.last_error = message.into();
    status
}

/// Maps a 0/1 i32 argument to a bool; anything else is `None`
/// (callers report `InvalidArgument`).
fn bool_arg(value: i32) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Writes a builder's frame (and id) out, recording the request as
/// pending on success. `kind` is the pending classification.
/// At [`MAX_PENDING_REQUESTS`] the builder fails first (outs stay
/// zeroed by the caller's prologue); `allow_when_full` exempts
/// `Cancel` so a full table can always be drained.
fn build_frame(
    state: &mut KestrelRemoteWorkspace,
    request: Request,
    kind: PendingKind,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    build_frame_capped(state, request, kind, frame_out, id_out, false)
}

fn build_frame_capped(
    state: &mut KestrelRemoteWorkspace,
    request: Request,
    kind: PendingKind,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
    allow_when_full: bool,
) -> KestrelStatus {
    if !allow_when_full && state.pending.len() >= MAX_PENDING_REQUESTS {
        return fail(
            state,
            KestrelStatus::InvalidArgument,
            format!(
                "too many pending remote requests ({MAX_PENDING_REQUESTS}); \
                 feed terminal frames or cancel outstanding requests first"
            ),
        );
    }
    match kestrel_remote_proto::try_encode(&request) {
        Ok(frame) => {
            let id = request.id();
            state.pending.insert(id, kind);
            if !id_out.is_null() {
                // SAFETY: `id_out` writable per the export contract.
                unsafe { *id_out = id };
            }
            state.last_error.clear();
            // SAFETY: `frame_out` checked non-null by callers.
            unsafe { string_out(frame_out, &frame) }
        }
        Err(e) => fail(state, KestrelStatus::InvalidArgument, e.to_string()),
    }
}

fn alloc_id(state: &mut KestrelRemoteWorkspace) -> u64 {
    let id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1);
    if state.next_id == 0 {
        state.next_id = 1;
    }
    id
}

/// Queues `event` for polling and invokes the synchronous callback,
/// if any, with its serialized JSON bytes.
fn push_event(state: &mut KestrelRemoteWorkspace, event: Value) {
    if state.events.len() >= MAX_QUEUED_EVENTS {
        state.events.pop_front();
    }
    state.events.push_back(event.clone());
    if let Some(callback) = state.event_callback {
        if let Ok(text) = serde_json::to_string(&event) {
            // SAFETY: callback contract — `text` outlives the call,
            // `event_user_data` is caller-owned per the setter docs.
            unsafe { callback(state.event_user_data, text.as_ptr(), text.len()) };
        }
    }
}

fn fs_kind_name(kind: FsKind) -> &'static str {
    match kind {
        FsKind::File => "file",
        FsKind::Directory => "directory",
        FsKind::Symlink => "symlink",
        FsKind::Other => "other",
    }
}

fn fs_entry_value(entry: &FsEntry) -> Value {
    json!({
        "name": entry.name,
        "path": entry.path,
        "kind": fs_kind_name(entry.kind),
        "size": entry.size,
        "modified_unix_secs": entry.modified_unix_secs,
    })
}

fn fs_stat_value(stat: &FsStat) -> Value {
    json!({
        "path": stat.path,
        "kind": fs_kind_name(stat.kind),
        "size": stat.size,
        "modified_unix_secs": stat.modified_unix_secs,
        "readonly": stat.readonly,
    })
}

fn search_hit_value(hit: &SearchHit) -> Value {
    json!({
        "path": hit.path,
        "line": hit.line,
        "column": hit.column,
        "text": hit.text,
    })
}

fn watch_event_value(event: &WatchEvent) -> Value {
    match event {
        WatchEvent::Created { path } => json!({"type": "created", "path": path}),
        WatchEvent::Modified { path } => json!({"type": "modified", "path": path}),
        WatchEvent::Removed { path } => json!({"type": "removed", "path": path}),
        WatchEvent::Renamed { from, to } => json!({"type": "renamed", "from": from, "to": to}),
    }
}

fn capabilities_value(caps: &Capabilities) -> Value {
    json!({
        "exec": caps.exec,
        "pty": caps.pty,
        "lsp": caps.lsp,
        "fs_read": caps.fs_read,
        "fs_write": caps.fs_write,
        "fs_watch": caps.fs_watch,
        "search": caps.search,
        "fs_mutate": caps.fs_mutate,
    })
}

/// Leniently reads a capabilities JSON object: missing or non-bool
/// fields are false. A non-object is an error.
fn parse_capabilities(text: &str) -> Result<Capabilities, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid capabilities json: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("capabilities must be a JSON object".to_string());
    };
    let flag = |key: &str| obj.get(key).and_then(Value::as_bool).unwrap_or(false);
    Ok(Capabilities {
        exec: flag("exec"),
        pty: flag("pty"),
        lsp: flag("lsp"),
        fs_read: flag("fs_read"),
        fs_write: flag("fs_write"),
        fs_watch: flag("fs_watch"),
        search: flag("search"),
        fs_mutate: flag("fs_mutate"),
    })
}

/// Parses a JSON array of strings (LSP spawn args).
fn parse_string_array(text: &str) -> Result<Vec<String>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid json array: {e}"))?;
    let Some(items) = value.as_array() else {
        return Err("expected a JSON array of strings".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(s) => out.push(s.to_string()),
            None => return Err("expected a JSON array of strings".to_string()),
        }
    }
    Ok(out)
}

/// Parses a JSON object of string→string (LSP spawn env) into wire
/// entries sorted by key.
fn parse_env_object(text: &str) -> Result<Vec<EnvEntry>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid json object: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("expected a JSON object of strings".to_string());
    };
    let mut entries = Vec::with_capacity(obj.len());
    for (key, val) in obj {
        match val.as_str() {
            Some(s) => entries.push(EnvEntry {
                key: key.clone(),
                value: s.to_string(),
            }),
            None => return Err("expected a JSON object of strings".to_string()),
        }
    }
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries)
}

/// Common builder prologue: validates `frame_out`, zeroes it and
/// `id_out` (when given), and resolves the handle. On
/// `Err(status)` the caller returns it directly (with `state` when
/// the handle was live, so the sticky error can be set by the
/// caller).
enum Prologue<'a> {
    Ready(&'a mut KestrelRemoteWorkspace),
    /// No live handle; status already final (outs zeroed).
    Done(KestrelStatus),
}

/// # Safety
/// `frame_out` writable or null (reported); `id_out` writable or
/// null (zeroed when given, before any validation that can fail,
/// mirroring the task runner's rerun/cancel exports); `ws` a live
/// handle or null (reported).
unsafe fn builder_prologue<'a>(
    ws: *mut KestrelRemoteWorkspace,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> Prologue<'a> {
    if frame_out.is_null() {
        return Prologue::Done(KestrelStatus::InvalidArgument);
    }
    // SAFETY: caller guarantees `frame_out` writable.
    unsafe { zero_out(frame_out) };
    if !id_out.is_null() {
        // SAFETY: caller guarantees `id_out` writable when non-null.
        unsafe { *id_out = 0 };
    }
    match unsafe { state_mut(ws) } {
        Ok(state) => Prologue::Ready(state),
        Err(status) => Prologue::Done(status),
    }
}

// ---------------------------------------------------------------------------
// Lifecycle.
// ---------------------------------------------------------------------------

/// Creates a remote-workspace handle (no requests pending).
///
/// # Safety
/// No pointer arguments; the returned handle must be released with
/// [`kestrel_remote_workspace_close`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_workspace_new() -> *mut KestrelRemoteWorkspace {
    guard(|| {
        Box::into_raw(Box::new(KestrelRemoteWorkspace {
            next_id: 1,
            pending: HashMap::new(),
            last_error: String::new(),
            events: VecDeque::new(),
            event_callback: None,
            event_user_data: std::ptr::null_mut(),
            negotiated_protocol: None,
            negotiated_fs_mutate: false,
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a remote-workspace handle, dropping pending state and
/// queued events. Null is a no-op returning `Ok`. (Pending daemon
/// operations are abandoned; the connection close ends them.)
///
/// # Safety
/// `ws` must come from [`kestrel_remote_workspace_new`] and must not
/// be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_workspace_close(
    ws: *mut KestrelRemoteWorkspace,
) -> KestrelStatus {
    guard_status(|| {
        if ws.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live handle, unused afterwards.
        drop(unsafe { Box::from_raw(ws) });
        KestrelStatus::Ok
    })
}

/// Writes the handle's last error message (empty after success) to
/// `out`.
///
/// # Safety
/// `ws` must be a live handle (or null, reported), and `out`
/// writable for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_workspace_last_error(
    ws: *const KestrelRemoteWorkspace,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, state.last_error.as_bytes()) }
    })
}

/// Registers (or, with a null callback, clears) the synchronous
/// event callback. `user_data` is caller-owned and must stay valid
/// while the callback is registered.
///
/// # Safety
/// `ws` must be a live handle (or null, reported). `user_data` must
/// be valid for the callback's duration of use (the core never
/// dereferences it).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_set_event_callback(
    ws: *mut KestrelRemoteWorkspace,
    callback: KestrelRemoteEventCallback,
    user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        state.event_callback = callback;
        state.event_user_data = user_data;
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

// ---------------------------------------------------------------------------
// Frame builders.
// ---------------------------------------------------------------------------

/// Builds the session-opening `Hello` frame. `version` is the
/// client implementation string (for daemon logs). `capabilities`
/// is a JSON object (`exec`, `pty`, `lsp`, `fs_read`, `fs_write`,
/// `fs_watch`, `search`, `fs_mutate`; missing/non-bool fields are
/// false) or null for this surface's set: exec, lsp, fs_read,
/// fs_write, fs_watch, search, fs_mutate (pty is owned by the
/// terminal surface, not advertised). The frame asks for protocol
/// 2 (`PROTOCOL_VERSION`); a v1 daemon refuses that loudly, and a
/// v2 daemon answers a v1 client's Hello at protocol 1 — either way
/// the negotiated major/capabilities arrive back in the `pong`
/// event and gate the v2 filesystem builders below.
///
/// # Safety
/// `ws` must be a live handle (or null, reported); string arguments
/// must be valid NUL-terminated UTF-8 or null (`capabilities`
/// only); `frame_out` must be writable (or null, reported);
/// `id_out` must be writable or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_hello(
    ws: *mut KestrelRemoteWorkspace,
    version: *const c_char,
    capabilities: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    // SAFETY: caller guarantees the string/out contract per the docs.
    unsafe {
        build_hello(
            ws,
            version,
            capabilities,
            std::ptr::null(),
            frame_out,
            id_out,
        )
    }
}

/// Builds the session-opening `Hello` frame with options: same
/// contract and frame as [`kestrel_remote_hello`], plus an optional
/// shared-secret `auth_token` carried in the handshake's additive
/// `auth_token` field. Null sends no token (the frame is identical
/// to `kestrel_remote_hello`'s); a daemon started with
/// `--require-token` refuses a missing or wrong token with
/// `Forbidden` before granting any capability. The token is a
/// bearer secret, not encryption — never log it.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`]; `auth_token` must be
/// a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_hello_with_options(
    ws: *mut KestrelRemoteWorkspace,
    version: *const c_char,
    capabilities: *const c_char,
    auth_token: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    // SAFETY: caller guarantees the string/out contract.
    unsafe { build_hello(ws, version, capabilities, auth_token, frame_out, id_out) }
}

/// Shared body of [`kestrel_remote_hello`] and
/// [`kestrel_remote_hello_with_options`].
///
/// # Safety
/// `ws` must be a live handle (or null, reported); string arguments
/// must be valid NUL-terminated UTF-8 or null (`capabilities`
/// only); `frame_out` must be writable (or null, reported);
/// `id_out` must be writable or null.
unsafe fn build_hello(
    ws: *mut KestrelRemoteWorkspace,
    version: *const c_char,
    capabilities: *const c_char,
    auth_token: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(version) = (unsafe { required_string(version) }) else {
            state.last_error = "version is null or not UTF-8".to_string();
            return if version.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let auth_token = match unsafe { optional_string(auth_token) } {
            Ok(token) => token,
            Err(_) => {
                state.last_error = "auth_token is not UTF-8".to_string();
                return KestrelStatus::InvalidUtf8;
            }
        };
        // SAFETY: caller guarantees the string contract.
        let capabilities_text = match unsafe { optional_string(capabilities) } {
            Ok(text) => text,
            Err(_) => {
                state.last_error = "capabilities is not UTF-8".to_string();
                return KestrelStatus::InvalidUtf8;
            }
        };
        let caps = match capabilities_text {
            Some(text) => match parse_capabilities(&text) {
                Ok(caps) => caps,
                Err(message) => return fail(state, KestrelStatus::InvalidArgument, message),
            },
            None => Capabilities {
                exec: true,
                pty: false,
                lsp: true,
                fs_read: true,
                fs_write: true,
                fs_watch: true,
                search: true,
                fs_mutate: true,
            },
        };
        let id = alloc_id(state);
        let request = Request::Hello {
            id,
            protocol: PROTOCOL_VERSION,
            version,
            capabilities: caps,
            auth_token,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsRead` frame for `path` (daemon-side). `offset` and
/// `max_bytes` are `-1` for "from start" / "to end", otherwise ≥ 0.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_read(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    offset: i64,
    max_bytes: i64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if offset < -1 || max_bytes < -1 {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "offset/max_bytes must be -1 (none) or >= 0",
            );
        }
        let id = alloc_id(state);
        let request = Request::FsRead {
            id,
            path,
            offset: (offset >= 0).then_some(offset as u64),
            max_bytes: (max_bytes >= 0).then_some(max_bytes as usize),
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsWrite` frame replacing `path` with `data` (text;
/// the protocol carries strings). `atomic` (0/1) asks the daemon
/// for temp-file+rename.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_write(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    data: *const c_char,
    atomic: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(data) = (unsafe { required_string(data) }) else {
            state.last_error = "data is null or not UTF-8".to_string();
            return if data.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let Some(atomic) = bool_arg(atomic) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "atomic must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsWrite {
            id,
            path,
            data,
            atomic,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsWrite` frame from length-prefixed `data` bytes:
/// the byte-exact sibling of [`kestrel_remote_fs_write`] for
/// payloads a C string cannot carry — interior NULs survive
/// (the wire and the daemon already preserve them; only the
/// NUL-terminated builder truncated, silently, at the first
/// `\0`). `data` must be valid UTF-8 (the protocol carries
/// strings; the daemon writes the string's bytes verbatim),
/// reported as `InvalidUtf8` otherwise with `frame_out` zeroed
/// and nothing queued. A null `data` with `data_len == 0` writes
/// an empty file; null with `data_len > 0` is `NullString`.
/// `atomic` (0/1) asks the daemon for temp-file+rename.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`] for `ws`/`path`/
/// `frame_out`/`id_out`; `data` must point to `data_len` readable
/// bytes (or be null with `data_len == 0`).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_write_bytes(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    data: *const u8,
    data_len: usize,
    atomic: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if data.is_null() && data_len > 0 {
            state.last_error = "data is null but data_len > 0".to_string();
            return KestrelStatus::NullString;
        }
        // SAFETY: caller guarantees `data_len` readable bytes.
        let bytes: &[u8] = if data_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data, data_len) }
        };
        let Ok(data) = std::str::from_utf8(bytes) else {
            state.last_error = "data is not valid UTF-8".to_string();
            return KestrelStatus::InvalidUtf8;
        };
        let Some(atomic) = bool_arg(atomic) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "atomic must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsWrite {
            id,
            path,
            data: data.to_string(),
            atomic,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsList` frame for directory `path`. `include_hidden`
/// is 0/1.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_list(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    include_hidden: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let Some(include_hidden) = bool_arg(include_hidden) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "include_hidden must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsList {
            id,
            path,
            include_hidden,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsStat` frame for `path` (symlinks not followed).
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_stat(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let id = alloc_id(state);
        let request = Request::FsStat { id, path };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Reads one required C string argument for a builder, recording the
/// sticky error the way the pattern-built exports do.
///
/// # Safety
/// Same string contract as [`kestrel_remote_hello`].
unsafe fn builder_string(
    state: &mut KestrelRemoteWorkspace,
    ptr: *const c_char,
    label: &str,
) -> Result<String, KestrelStatus> {
    // SAFETY: caller guarantees the string contract.
    match unsafe { required_string(ptr) } {
        Ok(text) => Ok(text),
        // `required_string` already distinguishes NullString (null
        // pointer) from InvalidUtf8; keep that status, add context.
        Err(status) => {
            state.last_error = format!("{label} is null or not UTF-8");
            Err(status)
        }
    }
}

/// The protocol-v2 gate for the filesystem-mutation builders
/// (issue #515): once a `Pong` has been fed, the session's negotiated
/// major/capabilities are known, and a session negotiated below
/// protocol 2 (or without `fs_mutate`) must not emit v2-only frames —
/// the daemon (correctly) refuses them, and a v1 peer could not
/// decode them at all. Before any `Pong` the gate stays permissive,
/// exactly like the other builders here (the daemon enforces its own
/// gate regardless), so building frames ahead of the handshake reply
/// keeps working.
///
/// Returns the failure status (sticky error recorded) to return, or
/// `None` when the build may proceed.
fn fs_mutate_gate(state: &mut KestrelRemoteWorkspace) -> Option<KestrelStatus> {
    let protocol = state.negotiated_protocol?;
    if protocol >= 2 && state.negotiated_fs_mutate {
        return None;
    }
    Some(fail(
        state,
        KestrelStatus::InvalidArgument,
        format!(
            "filesystem mutations require protocol v2 with the fs_mutate capability; \
             this session negotiated protocol {protocol} (fs_mutate: {})",
            state.negotiated_fs_mutate
        ),
    ))
}

/// Builds a protocol-v2 `FsCopy` frame duplicating the regular file
/// at `from` to `to` on the host (server-side, byte-exact; the AoC
/// "new day" template gesture). `overwrite` (0/1) allows replacing an
/// existing destination file; without it an existing destination is
/// refused (`already_exists` error event). Answered by an `ack`
/// event. Requires a session negotiated at protocol ≥ 2 with
/// `fs_mutate` (see [`fs_mutate_gate`]); the daemon enforces the same
/// gate on the wire.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_copy(
    ws: *mut KestrelRemoteWorkspace,
    from: *const c_char,
    to: *const c_char,
    overwrite: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        if let Some(status) = fs_mutate_gate(state) {
            return status;
        }
        // SAFETY: caller guarantees the string contract.
        let from = match unsafe { builder_string(state, from, "from") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let to = match unsafe { builder_string(state, to, "to") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let Some(overwrite) = bool_arg(overwrite) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "overwrite must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsCopy {
            id,
            path: from,
            to,
            overwrite,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds a protocol-v2 `FsRename` frame moving `from` to `to` on the
/// host (file or directory). `overwrite` (0/1) allows replacing an
/// existing destination subject to the daemon's kind rules (file over
/// file, directory over an empty directory); without it an existing
/// destination is refused (`already_exists`). Answered by an `ack`
/// event. Same v2 gate as [`kestrel_remote_fs_copy`].
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_rename(
    ws: *mut KestrelRemoteWorkspace,
    from: *const c_char,
    to: *const c_char,
    overwrite: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        if let Some(status) = fs_mutate_gate(state) {
            return status;
        }
        // SAFETY: caller guarantees the string contract.
        let from = match unsafe { builder_string(state, from, "from") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let to = match unsafe { builder_string(state, to, "to") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let Some(overwrite) = bool_arg(overwrite) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "overwrite must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsRename {
            id,
            path: from,
            to,
            overwrite,
        };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds a protocol-v2 `FsCreateDir` frame creating directory `path`
/// on the host. `all` (0/1) selects `mkdir -p` semantics (create
/// missing parents, existing directory is success) over a single
/// `mkdir` (parent must exist, existing path refused with
/// `already_exists`). Answered by an `ack` event. Same v2 gate as
/// [`kestrel_remote_fs_copy`].
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_create_dir(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    all: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        if let Some(status) = fs_mutate_gate(state) {
            return status;
        }
        // SAFETY: caller guarantees the string contract.
        let path = match unsafe { builder_string(state, path, "path") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let Some(all) = bool_arg(all) else {
            return fail(state, KestrelStatus::InvalidArgument, "all must be 0 or 1");
        };
        let id = alloc_id(state);
        let request = Request::FsCreateDir { id, path, all };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds a protocol-v2 `FsRemove` frame removing the file, symlink
/// or empty directory at `path` on the host. Answered by an `ack`
/// event. Same v2 gate as [`kestrel_remote_fs_copy`].
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_remove(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        if let Some(status) = fs_mutate_gate(state) {
            return status;
        }
        // SAFETY: caller guarantees the string contract.
        let path = match unsafe { builder_string(state, path, "path") } {
            Ok(text) => text,
            Err(status) => return status,
        };
        let id = alloc_id(state);
        let request = Request::FsRemove { id, path };
        build_frame(state, request, PendingKind::Unary, frame_out, id_out)
    })
}

/// Builds an `FsWatch` subscription frame for `path`; its id is the
/// subscription id echoed by every `fs_watch` event until cancelled
/// or the daemon ends it with `exit`/`error`. `recursive` is 0/1.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_fs_watch(
    ws: *mut KestrelRemoteWorkspace,
    path: *const c_char,
    recursive: i32,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(path) = (unsafe { required_string(path) }) else {
            state.last_error = "path is null or not UTF-8".to_string();
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let Some(recursive) = bool_arg(recursive) else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "recursive must be 0 or 1",
            );
        };
        let id = alloc_id(state);
        let request = Request::FsWatch {
            id,
            path,
            recursive,
        };
        build_frame(state, request, PendingKind::Watch, frame_out, id_out)
    })
}

/// Builds a host-side `Search` frame under `root` for `pattern`.
/// `regex`/`case_sensitive` are 0/1; `glob` is nullable;
/// `max_results` is `-1` for unbounded, otherwise ≥ 0. Hits stream
/// as `search_hit` events until `exit`/`error`.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn kestrel_remote_search(
    ws: *mut KestrelRemoteWorkspace,
    root: *const c_char,
    pattern: *const c_char,
    regex: i32,
    case_sensitive: i32,
    glob: *const c_char,
    max_results: i64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(root) = (unsafe { required_string(root) }) else {
            state.last_error = "root is null or not UTF-8".to_string();
            return if root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(pattern) = (unsafe { required_string(pattern) }) else {
            state.last_error = "pattern is null or not UTF-8".to_string();
            return if pattern.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let glob = match unsafe { optional_string(glob) } {
            Ok(glob) => glob,
            Err(_) => {
                state.last_error = "glob is not UTF-8".to_string();
                return KestrelStatus::InvalidUtf8;
            }
        };
        let (Some(regex), Some(case_sensitive)) = (bool_arg(regex), bool_arg(case_sensitive))
        else {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "regex/case_sensitive must be 0 or 1",
            );
        };
        if max_results < -1 {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "max_results must be -1 (unbounded) or >= 0",
            );
        }
        let id = alloc_id(state);
        let request = Request::Search {
            id,
            root,
            pattern,
            regex,
            case_sensitive,
            glob,
            max_results: (max_results >= 0).then_some(max_results as usize),
        };
        build_frame(state, request, PendingKind::Search, frame_out, id_out)
    })
}

/// Builds a `Cancel` frame targeting `target_id` (a watch, search,
/// LSP session, or any in-flight op). The cancel carries its own
/// fresh id (written to `id_out`, answered by an `ack` event); the
/// target's stream ends with `error` code `cancelled` unless it
/// already finished.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_cancel(
    ws: *mut KestrelRemoteWorkspace,
    target_id: u64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        let id = alloc_id(state);
        let request = Request::Cancel {
            id,
            target: target_id,
        };
        // Exempt from the pending cap: cancelling is how a full
        // pending table gets drained.
        build_frame_capped(state, request, PendingKind::Unary, frame_out, id_out, true)
    })
}

/// Builds an `LspSpawn` frame. `args_json` is a JSON array of
/// strings; `env_json` is a nullable JSON object of string→string;
/// `cwd` is nullable. The allocated id (written to `id_out`) is the
/// LSP session id for [`kestrel_remote_lsp_data`] /
/// [`kestrel_remote_lsp_close`] and the `lsp_data` events. An empty
/// (or whitespace) `program` is `InvalidArgument`.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_lsp_spawn(
    ws: *mut KestrelRemoteWorkspace,
    program: *const c_char,
    args_json: *const c_char,
    cwd: *const c_char,
    env_json: *const c_char,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, id_out) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(program) = (unsafe { required_string(program) }) else {
            state.last_error = "program is null or not UTF-8".to_string();
            return if program.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(args_text) = (unsafe { required_string(args_json) }) else {
            state.last_error = "args_json is null or not UTF-8".to_string();
            return if args_json.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let cwd = match unsafe { optional_string(cwd) } {
            Ok(cwd) => cwd,
            Err(_) => {
                state.last_error = "cwd is not UTF-8".to_string();
                return KestrelStatus::InvalidUtf8;
            }
        };
        // SAFETY: caller guarantees the string contract.
        let env_text = match unsafe { optional_string(env_json) } {
            Ok(text) => text,
            Err(_) => {
                state.last_error = "env_json is not UTF-8".to_string();
                return KestrelStatus::InvalidUtf8;
            }
        };
        if program.trim().is_empty() {
            return fail(state, KestrelStatus::InvalidArgument, "program is empty");
        }
        let args = match parse_string_array(&args_text) {
            Ok(args) => args,
            Err(message) => return fail(state, KestrelStatus::InvalidArgument, message),
        };
        let env = match env_text {
            Some(text) => match parse_env_object(&text) {
                Ok(env) => env,
                Err(message) => return fail(state, KestrelStatus::InvalidArgument, message),
            },
            None => Vec::new(),
        };
        let id = alloc_id(state);
        let request = Request::LspSpawn {
            id,
            program,
            args,
            cwd,
            env,
        };
        build_frame(state, request, PendingKind::Lsp, frame_out, id_out)
    })
}

/// Builds an `LspData` frame writing `data` to the server session's
/// stdin. `session_id` must be a pending LSP session (from
/// [`kestrel_remote_lsp_spawn`]); unknown ids are `InvalidArgument`.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_lsp_data(
    ws: *mut KestrelRemoteWorkspace,
    session_id: u64,
    data: *const c_char,
    frame_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, std::ptr::null_mut()) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(data) = (unsafe { required_string(data) }) else {
            state.last_error = "data is null or not UTF-8".to_string();
            return if data.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if state.pending.get(&session_id) != Some(&PendingKind::Lsp) {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                format!("no pending LSP session {session_id}"),
            );
        }
        let request = Request::LspData {
            id: session_id,
            data,
        };
        // Not pending-tracked: the session id is already pending.
        match kestrel_remote_proto::try_encode(&request) {
            Ok(frame) => {
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                unsafe { string_out(frame_out, &frame) }
            }
            Err(e) => fail(state, KestrelStatus::InvalidArgument, e.to_string()),
        }
    })
}

/// Builds an `LspClose` frame ending the session. The session
/// leaves the pending set when its terminal `exit`/`error` frame is
/// fed back.
///
/// # Safety
/// Same contract as [`kestrel_remote_hello`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_lsp_close(
    ws: *mut KestrelRemoteWorkspace,
    session_id: u64,
    frame_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: string/out contract per the export docs.
        let state = match unsafe { builder_prologue(ws, frame_out, std::ptr::null_mut()) } {
            Prologue::Ready(state) => state,
            Prologue::Done(status) => return status,
        };
        if state.pending.get(&session_id) != Some(&PendingKind::Lsp) {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                format!("no pending LSP session {session_id}"),
            );
        }
        let request = Request::LspClose { id: session_id };
        match kestrel_remote_proto::try_encode(&request) {
            Ok(frame) => {
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                unsafe { string_out(frame_out, &frame) }
            }
            Err(e) => fail(state, KestrelStatus::InvalidArgument, e.to_string()),
        }
    })
}

// ---------------------------------------------------------------------------
// Feeding daemon frames.
// ---------------------------------------------------------------------------

/// Feeds exactly one daemon frame (`bytes`/`len` = one
/// `kestrel-remote-proto` frame, prefix included) and writes the
/// effects JSON `{"outcome":"consumed"|"ignored","id":…}` to
/// `effects_out`. Consumed frames queue their typed event (see the
/// module docs) and update pending state; frames for unknown ids
/// are `ignored`. Malformed input is `InvalidArgument` with the
/// handle untouched.
///
/// # Safety
/// `ws` must be a live handle (or null, reported); `bytes` must
/// point to `len` readable bytes; `effects_out` must be writable
/// (or null, reported — validated before the frame is consumed).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_feed_frame(
    ws: *mut KestrelRemoteWorkspace,
    bytes: *const u8,
    len: usize,
    effects_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if effects_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `effects_out` writable.
        unsafe { zero_out(effects_out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        if len == 0 || bytes.is_null() {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "frame bytes are empty",
            );
        }
        // SAFETY: caller guarantees `len` readable bytes at `bytes`.
        let slice = unsafe { std::slice::from_raw_parts(bytes, len) };
        let response: Response = match kestrel_remote_proto::decode(slice) {
            Ok(Some((response, used))) if used == len => response,
            Ok(Some((_, used))) => {
                return fail(
                    state,
                    KestrelStatus::InvalidArgument,
                    format!("frame has {used} of {len} bytes consumed; pass exactly one frame"),
                )
            }
            Ok(None) => return fail(state, KestrelStatus::InvalidArgument, "incomplete frame"),
            Err(e) => return fail(state, KestrelStatus::InvalidArgument, e.to_string()),
        };

        let id = response.id();
        if !state.pending.contains_key(&id) {
            let effects = json!({"outcome": "ignored", "id": id});
            state.last_error.clear();
            // SAFETY: `effects_out` checked non-null above.
            return unsafe { json_out(effects_out, &effects) };
        }

        state.last_error.clear();
        let terminal = response.is_terminal();
        let event = match &response {
            Response::Pong {
                protocol,
                version,
                capabilities,
                ..
            } => {
                // Remember what this session negotiated: the v2
                // filesystem builders gate on it (a v1-negotiated
                // session must never emit a v2-only frame).
                state.negotiated_protocol = Some(*protocol);
                state.negotiated_fs_mutate = capabilities.fs_mutate;
                json!({
                    "kind": "pong", "id": id,
                    "protocol": protocol, "version": version,
                    "capabilities": capabilities_value(capabilities),
                })
            }
            Response::Ack { .. } => json!({"kind": "ack", "id": id}),
            Response::Output { stream, data, .. } => json!({
                "kind": "output", "id": id,
                "stream": match stream {
                    kestrel_remote_proto::Stream::Stdout => "stdout",
                    kestrel_remote_proto::Stream::Stderr => "stderr",
                },
                "data": data,
            }),
            Response::Exit { code, .. } => json!({"kind": "exit", "id": id, "code": code}),
            Response::Error { code, message, .. } => json!({
                "kind": "error", "id": id, "code": code.as_str(), "message": message,
            }),
            Response::PtyOpened { .. } => json!({"kind": "pty_opened", "id": id}),
            Response::PtyOutput { data, .. } => {
                json!({"kind": "pty_output", "id": id, "data": data})
            }
            Response::LspSpawned { .. } => json!({"kind": "lsp_spawned", "id": id}),
            Response::LspData { data, .. } => {
                json!({"kind": "lsp_data", "id": id, "data": data})
            }
            Response::FsReadResult {
                path, data, eof, ..
            } => json!({
                "kind": "fs_read", "id": id, "path": path, "data": data, "eof": eof,
            }),
            Response::FsListResult { path, entries, .. } => json!({
                "kind": "fs_list", "id": id, "path": path,
                "entries": entries.iter().map(fs_entry_value).collect::<Vec<_>>(),
            }),
            Response::FsStatResult { stat, .. } => {
                json!({"kind": "fs_stat", "id": id, "stat": fs_stat_value(stat)})
            }
            Response::FsWatchEvent { event, .. } => json!({
                "kind": "fs_watch", "id": id, "event": watch_event_value(event),
            }),
            Response::SearchResult { hit, .. } => json!({
                "kind": "search_hit", "id": id, "hit": search_hit_value(hit),
            }),
        };
        push_event(state, event);
        if terminal {
            state.pending.remove(&id);
        }
        let effects = json!({"outcome": "consumed", "id": id});
        // SAFETY: `effects_out` checked non-null above.
        unsafe { json_out(effects_out, &effects) }
    })
}

/// Pops the oldest queued event as JSON to `out`. Returns `NoEvent`
/// (with `out` zeroed) when the queue is drained.
///
/// # Safety
/// Same out contract as [`kestrel_remote_workspace_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_next_event(
    ws: *mut KestrelRemoteWorkspace,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        match state.events.pop_front() {
            Some(event) => {
                state.last_error.clear();
                // SAFETY: `out` checked non-null above.
                unsafe { json_out(out, &event) }
            }
            None => KestrelStatus::NoEvent,
        }
    })
}

/// Writes pending-request status JSON to `out`:
/// `{"pending_count":…,"next_id":…,"watch_ids":[…],
/// "search_ids":[…],"lsp_ids":[…],"queued_events":…}`
/// (id arrays sorted ascending).
///
/// # Safety
/// Same out contract as [`kestrel_remote_workspace_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_status(
    ws: *const KestrelRemoteWorkspace,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        let ids_of = |kind: PendingKind| {
            let mut ids: Vec<u64> = state
                .pending
                .iter()
                .filter(|(_, k)| **k == kind)
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            ids
        };
        let value = json!({
            "pending_count": state.pending.len(),
            "next_id": state.next_id,
            "watch_ids": ids_of(PendingKind::Watch),
            "search_ids": ids_of(PendingKind::Search),
            "lsp_ids": ids_of(PendingKind::Lsp),
            "queued_events": state.events.len(),
        });
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Reports that the connection to the daemon is gone (socket drop,
/// iPad sleep, daemon death; issue #402) and terminates every
/// pending request locally: each pending id gets exactly one queued
/// terminal `{"kind":"error","id":…,"code":"io","message":…}`
/// event (ascending id order; the synchronous event callback sees
/// them too), the pending set is cleared, and the effects JSON
/// `{"outcome":"connection_lost","terminated":N}` is written to
/// `effects_out`. `message` (nullable) becomes the error detail;
/// null/empty uses a built-in message naming the drop. On an idle
/// handle this is `Ok` with `terminated` 0 and no events.
///
/// The shell owns the socket and calls this when it closes or on
/// wake-from-sleep before reconnecting; frames fed afterwards for
/// the old ids are `ignored` (see [`kestrel_remote_feed_frame`]),
/// and new requests on the reconnected session allocate fresh ids.
///
/// # Safety
/// `ws` must be a live handle (or null, reported); `message` must
/// be valid NUL-terminated UTF-8 or null; `effects_out` must be
/// writable (or null, reported — validated before any state is
/// touched, so a null out never eats the termination).
#[no_mangle]
pub unsafe extern "C" fn kestrel_remote_connection_lost(
    ws: *mut KestrelRemoteWorkspace,
    message: *const c_char,
    effects_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if effects_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `effects_out` writable.
        unsafe { zero_out(effects_out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(ws) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `message` is a valid string or null.
        let message = match unsafe { optional_string(message) } {
            Ok(Some(text)) if !text.trim().is_empty() => text,
            Ok(_) => "connection to the remote daemon was lost".to_string(),
            Err(status) => return fail(state, status, "message is not UTF-8"),
        };
        let mut ids: Vec<u64> = state.pending.keys().copied().collect();
        ids.sort_unstable();
        let terminated = ids.len();
        for id in &ids {
            push_event(
                state,
                json!({
                    "kind": "error", "id": id,
                    "code": ErrorCode::Io.as_str(), "message": message,
                }),
            );
        }
        state.pending.clear();
        state.last_error.clear();
        // The negotiated major/capabilities belonged to the dead
        // session; a reconnect renegotiates via its own Hello/Pong.
        state.negotiated_protocol = None;
        state.negotiated_fs_mutate = false;
        let effects = json!({"outcome": "connection_lost", "terminated": terminated});
        // SAFETY: `effects_out` checked non-null above.
        unsafe { json_out(effects_out, &effects) }
    })
}

// ---------------------------------------------------------------------------
// LSP launch plan (pure helper, no handle).
// ---------------------------------------------------------------------------

fn launch_plan_value(plan: &LaunchPlan) -> Value {
    json!({
        "server_id": plan.server_id,
        "language": plan.language.name(),
        "command": plan.command,
        "args": plan.args,
        "root_path": plan.root_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "initialization_options": plan.initialization_options,
        "configuration": plan.configuration,
        "language_ids": plan.language_ids,
    })
}

/// Shared launch-plan computation behind [`kestrel_lsp_launch_plan`],
/// [`kestrel_lsp_launch_plan_with_settings`] and
/// [`kestrel_lsp_launch_plan_with_probe`]: registry lookup by
/// path, `root` override or a null-root probe (local filesystem
/// for absolute paths, parent directory otherwise — issue #361), the
/// per-language effective settings when `settings` is given
/// (enabled flag, configured command/args), and — when
/// `probe_output` is given — the availability constraint parsed
/// from a host probe round-trip (issue #300). JSON `null` when no
/// server serves the path, the plan builds to nothing (disabled),
/// or a probe ran and confirmed no candidate on the host.
fn launch_plan_json_value(
    path: &str,
    root: Option<&str>,
    settings: Option<&kestrel_settings::Settings>,
    probe_output: Option<&str>,
) -> Value {
    let path_ref = Path::new(path);
    let registry = ServerRegistry::builtin();
    let Some(definition) = registry.for_path(path_ref) else {
        return Value::Null;
    };
    let root_path = match root {
        Some(root) => root.to_string(),
        // Null root (issue #361): for an absolute path, probe the
        // local filesystem with the definition's own root walk
        // (strong markers such as Gradle's `settings.gradle` first,
        // then weak markers / `.git`). When nothing is found —
        // daemon-side paths do not exist locally, so every probe
        // misses — the walk falls back to the parent directory,
        // which is exactly the previous null-root behaviour.
        // Relative paths keep the parent behaviour: their ancestor
        // chain ends at the empty path, so probing could only ever
        // manufacture a CWD-relative root.
        None => match path_ref.parent() {
            Some(parent) if path_ref.is_absolute() => definition
                .detect_root(parent, &|p: &Path| p.exists())
                .to_string_lossy()
                .into_owned(),
            Some(parent) => parent.to_string_lossy().into_owned(),
            None => String::new(),
        },
    };
    let root_ref = Path::new(&root_path);
    let effective = settings.map(|s| s.for_language(definition.language.name()));
    let plan = match probe_output {
        Some(output) => {
            let available = definition.available_from_probe_output(output);
            let available_refs: Vec<&str> = available.iter().map(String::as_str).collect();
            definition.build_launch_with_availability(
                effective.as_ref(),
                Some(root_ref),
                &available_refs,
            )
        }
        None => definition.build_launch(effective.as_ref(), Some(root_ref)),
    };
    match plan {
        Some(plan) => launch_plan_value(&plan),
        None => Value::Null,
    }
}

/// Probe-request computation behind [`kestrel_lsp_probe_request`]:
/// the registry definition for `path` (honoring per-language
/// settings when given) as `{server_id, language, candidates,
/// configured_command, probe_program, probe_args}`, or JSON
/// `null` when no launch is possible (no server for the path,
/// Blood, or settings-disabled).
fn probe_request_json_value(path: &str, settings: Option<&kestrel_settings::Settings>) -> Value {
    let registry = ServerRegistry::builtin();
    let Some(definition) = registry.for_path(Path::new(path)) else {
        return Value::Null;
    };
    let effective = settings.map(|s| s.for_language(definition.language.name()));
    match definition.probe_request(effective.as_ref()) {
        Some(request) => json!({
            "server_id": request.server_id,
            "language": request.language.name(),
            "candidates": request.candidates,
            "configured_command": request.configured_command,
            "probe_program": request.program,
            "probe_args": request.args,
        }),
        None => Value::Null,
    }
}

/// Parses the shared nullable settings-document argument: null or
/// empty/whitespace means defaults (`Ok(None)`); malformed JSON is
/// [`KestrelStatus::InvalidArgument`].
fn parse_settings_arg(
    settings_json: *const c_char,
) -> Result<Option<kestrel_settings::Settings>, KestrelStatus> {
    // SAFETY: caller guarantees `settings_json` NUL-terminated or null.
    let text = match unsafe { optional_string(settings_json) } {
        Ok(text) => text,
        Err(_) => return Err(KestrelStatus::InvalidUtf8),
    };
    match text.as_deref() {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => kestrel_settings::parse(text)
            .map(Some)
            .map_err(|_| KestrelStatus::InvalidArgument),
    }
}

/// Validates the shared `path`/`root` string arguments and writes
/// the launch-plan JSON computed by [`launch_plan_json_value`].
/// `settings` is already parsed by the caller when present.
fn write_launch_plan(
    path: *const c_char,
    root: *const c_char,
    settings: Option<&kestrel_settings::Settings>,
    probe_output: Option<&str>,
    out: *mut KestrelString,
) -> KestrelStatus {
    // SAFETY: caller guarantees `path` NUL-terminated or null.
    let Ok(path) = (unsafe { required_string(path) }) else {
        return if path.is_null() {
            KestrelStatus::NullString
        } else {
            KestrelStatus::InvalidUtf8
        };
    };
    // SAFETY: caller guarantees `root` NUL-terminated or null.
    let root_text = match unsafe { optional_string(root) } {
        Ok(root) => root,
        Err(_) => return KestrelStatus::InvalidUtf8,
    };
    let value = launch_plan_json_value(&path, root_text.as_deref(), settings, probe_output);
    // SAFETY: `out` checked non-null and zeroed by the caller.
    unsafe { json_out(out, &value) }
}

/// Writes the builtin registry's launch plan for the daemon-side
/// file at `path` as JSON to `out`: `{server_id, language, command,
/// args, root_path|null, initialization_options, configuration,
/// language_ids}`, or JSON `null` when no server serves the path's
/// extension. `root` (nullable) overrides root detection; null
/// probes the local filesystem from the file's directory when
/// `path` is absolute (strong `settings.gradle` markers first,
/// issue #361), falling back to the file's parent directory when
/// no marker is found. Pure defaults: no settings
/// layer is consulted. `language` is the engine's
/// `Language::name` spelling (e.g. `Rust`, `C++`, `Swift`).
///
/// # Safety
/// `path`/`root` must be valid NUL-terminated UTF-8 or null
/// (`root` only); `out` must be writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_launch_plan(
    path: *const c_char,
    root: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        write_launch_plan(path, root, None, None, out)
    })
}

/// Settings-aware sibling of [`kestrel_lsp_launch_plan`]: same JSON
/// shape and `null` semantics, but the per-language effective
/// settings from the `settings_json` document are honored —
/// `languages.<language>.lsp.enabled` false yields JSON `null`, and
/// a configured `command`/`args` replaces the registry defaults
/// (verbatim; no registry arg surgery). `settings_json` null or
/// empty/whitespace means defaults, identical to
/// [`kestrel_lsp_launch_plan`]. Malformed settings JSON reports
/// [`KestrelStatus::InvalidArgument`] with `out` zeroed.
///
/// # Safety
/// `path`/`root`/`settings_json` must be valid NUL-terminated UTF-8
/// or null (`root`/`settings_json` only); `out` must be writable
/// (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_launch_plan_with_settings(
    path: *const c_char,
    root: *const c_char,
    settings_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `settings_json` NUL-terminated or null.
        let settings = match parse_settings_arg(settings_json) {
            Ok(settings) => settings,
            Err(status) => return status,
        };
        write_launch_plan(path, root, settings.as_ref(), None, out)
    })
}

/// Writes what to probe on the daemon host before spawning the
/// language server for the file at `path` (issue #300): either
/// JSON `null` (no server serves the path, Blood, or settings
/// disable the language — nothing to launch) or
/// `{server_id, language, candidates, configured_command,
/// probe_program, probe_args}`. `candidates` lists the registry
/// executables in preference order. When
/// `languages.<language>.lsp.command` is configured,
/// `configured_command` carries it (trimmed) and
/// `probe_program`/`probe_args` are `null`/empty: the configured
/// command launches verbatim, so the shell skips the probe
/// round-trip. Otherwise `probe_program`/`probe_args` are the
/// invocation to run on the host (over the remote protocol's
/// capability-gated `Exec`); feed its collected stdout back as
/// `probe_output` to [`kestrel_lsp_launch_plan_with_probe`] before
/// spawning. `settings_json` follows
/// [`kestrel_lsp_launch_plan_with_settings`] (null/empty means
/// defaults; malformed reports [`KestrelStatus::InvalidArgument`]
/// with `out` zeroed).
///
/// # Safety
/// `path`/`settings_json` must be valid NUL-terminated UTF-8 or
/// null (`settings_json` only); `out` must be writable (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_probe_request(
    path: *const c_char,
    settings_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `path`/`settings_json` NUL-terminated or null.
        let settings = match parse_settings_arg(settings_json) {
            Ok(settings) => settings,
            Err(status) => return status,
        };
        let Ok(path) = (unsafe { required_string(path) }) else {
            return if path.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let value = probe_request_json_value(&path, settings.as_ref());
        // SAFETY: `out` checked non-null and zeroed above.
        unsafe { json_out(out, &value) }
    })
}

/// Probe-aware sibling of [`kestrel_lsp_launch_plan_with_settings`]:
/// same JSON shape and `null` semantics, additionally constrained
/// by `probe_output` — the stdout collected from running the
/// [`kestrel_lsp_probe_request`] probe invocation on the daemon
/// host (issue #300). `probe_output` null means no probe was
/// performed and the result is identical to
/// [`kestrel_lsp_launch_plan_with_settings`] (blind registry
/// default). A non-null `probe_output` — including the empty
/// string a probe that found nothing produces — restricts the
/// command to the candidates the probe confirmed on the host: the
/// first available candidate wins, and when none is available the
/// plan is JSON `null` (do not spawn; the shell distinguishes
/// "not installed on the host" from "no server" because
/// `kestrel_lsp_probe_request` returned non-null for the same
/// path/settings). A settings-configured command still always
/// wins over the probe. Malformed settings JSON reports
/// [`KestrelStatus::InvalidArgument`] with `out` zeroed.
///
/// # Safety
/// `path`/`root`/`settings_json`/`probe_output` must be valid
/// NUL-terminated UTF-8 or null (`root`/`settings_json`/
/// `probe_output` only); `out` must be writable (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_lsp_launch_plan_with_probe(
    path: *const c_char,
    root: *const c_char,
    settings_json: *const c_char,
    probe_output: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `settings_json`/`probe_output` NUL-terminated or null.
        let settings = match parse_settings_arg(settings_json) {
            Ok(settings) => settings,
            Err(status) => return status,
        };
        let probe_text = match unsafe { optional_string(probe_output) } {
            Ok(text) => text,
            Err(_) => return KestrelStatus::InvalidUtf8,
        };
        write_launch_plan(path, root, settings.as_ref(), probe_text.as_deref(), out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_remote_proto::{decode, encode, ErrorCode, FsKind};
    use std::ffi::CString;
    use std::sync::mpsc::{sync_channel, Receiver};
    use std::time::{Duration, Instant};

    fn read(out: &KestrelString) -> String {
        if out.len == 0 {
            return String::new();
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn read_json(out: &KestrelString) -> Value {
        serde_json::from_str(&read(out)).unwrap()
    }

    fn free(out: &KestrelString) {
        // SAFETY: `out` came from a capi export above.
        assert_eq!(
            unsafe { crate::kestrel_string_free(out) },
            KestrelStatus::Ok
        );
    }

    fn c(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    fn new_ws() -> *mut KestrelRemoteWorkspace {
        // SAFETY: no pointer arguments.
        let ws = unsafe { kestrel_remote_workspace_new() };
        assert!(!ws.is_null());
        ws
    }

    fn close_ws(ws: *mut KestrelRemoteWorkspace) {
        // SAFETY: live handle from new_ws.
        assert_eq!(
            unsafe { kestrel_remote_workspace_close(ws) },
            KestrelStatus::Ok
        );
    }

    /// Decodes a builder frame out-string into a `Request`.
    fn decode_frame(out: &KestrelString) -> Request {
        let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
        let (req, used): (Request, usize) = decode(bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        req
    }

    fn feed(ws: *mut KestrelRemoteWorkspace, resp: &Response) -> (KestrelStatus, Value) {
        let frame = encode(resp);
        let mut effects = KestrelString::EMPTY;
        let status =
            unsafe { kestrel_remote_feed_frame(ws, frame.as_ptr(), frame.len(), &mut effects) };
        let value = if effects.len == 0 {
            Value::Null
        } else {
            read_json(&effects)
        };
        free(&effects);
        (status, value)
    }

    fn drain(ws: *mut KestrelRemoteWorkspace) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let mut out = KestrelString::EMPTY;
            let status = unsafe { kestrel_remote_next_event(ws, &mut out) };
            if status == KestrelStatus::NoEvent {
                assert_eq!(out.len, 0);
                break;
            }
            assert_eq!(status, KestrelStatus::Ok);
            events.push(read_json(&out));
            free(&out);
        }
        events
    }

    fn status_json(ws: *mut KestrelRemoteWorkspace) -> Value {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_remote_status(ws, &mut out) };
        assert_eq!(status, KestrelStatus::Ok);
        let value = read_json(&out);
        free(&out);
        value
    }

    #[test]
    fn v2_fs_mutation_builders_encode_expected_requests_and_ack() {
        // Issue #515: each new builder emits its protocol-v2 frame with
        // a fresh pending id, and the daemon's Ack drains as an `ack`
        // event (the shell's completion signal). No Pong has been fed
        // yet — like every builder here, building stays permissive
        // until a negotiation says otherwise (the daemon enforces).
        let ws = new_ws();
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;

        assert_eq!(
            unsafe {
                kestrel_remote_fs_copy(
                    ws,
                    c("/w/src/Day14.java").as_ptr(),
                    c("/w/src/Day15.java").as_ptr(),
                    0,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::FsCopy {
                id: copy_id,
                path,
                to,
                overwrite,
            } => {
                assert_eq!(copy_id, id);
                assert_eq!(path, "/w/src/Day14.java");
                assert_eq!(to, "/w/src/Day15.java");
                assert!(!overwrite);
            }
            other => panic!("expected FsCopy, got {other:?}"),
        }
        free(&frame);
        let (status, effects) = feed(ws, &Response::Ack { id });
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");
        let events = drain(ws);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "ack");
        assert_eq!(events[0]["id"], id);

        assert_eq!(
            unsafe {
                kestrel_remote_fs_rename(
                    ws,
                    c("/w/src/Day15.java").as_ptr(),
                    c("/w/src/Day15b.java").as_ptr(),
                    1,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::FsRename {
                id: rename_id,
                path,
                to,
                overwrite,
            } => {
                assert_eq!(rename_id, id);
                assert_eq!(path, "/w/src/Day15.java");
                assert_eq!(to, "/w/src/Day15b.java");
                assert!(overwrite);
            }
            other => panic!("expected FsRename, got {other:?}"),
        }
        free(&frame);
        // A daemon refusal surfaces as an `error` event carrying the
        // v2-only code spelling (already_exists / permission_denied).
        let (status, _) = feed(
            ws,
            &Response::Error {
                id,
                code: ErrorCode::AlreadyExists,
                message: "destination already exists: /w/src/Day15b.java".into(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        let events = drain(ws);
        assert_eq!(events[0]["kind"], "error");
        assert_eq!(events[0]["code"], "already_exists");

        assert_eq!(
            unsafe {
                kestrel_remote_fs_create_dir(ws, c("/w/inputs").as_ptr(), 1, &mut frame, &mut id)
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::FsCreateDir {
                id: dir_id,
                path,
                all,
            } => {
                assert_eq!(dir_id, id);
                assert_eq!(path, "/w/inputs");
                assert!(all);
            }
            other => panic!("expected FsCreateDir, got {other:?}"),
        }
        free(&frame);
        let (status, _) = feed(
            ws,
            &Response::Error {
                id,
                code: ErrorCode::PermissionDenied,
                message: "permission denied".into(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        let events = drain(ws);
        assert_eq!(events[0]["code"], "permission_denied");

        assert_eq!(
            unsafe {
                kestrel_remote_fs_remove(ws, c("/w/src/Old.java").as_ptr(), &mut frame, &mut id)
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::FsRemove {
                id: remove_id,
                path,
            } => {
                assert_eq!(remove_id, id);
                assert_eq!(path, "/w/src/Old.java");
            }
            other => panic!("expected FsRemove, got {other:?}"),
        }
        free(&frame);
        let (status, _) = feed(ws, &Response::Ack { id });
        assert_eq!(status, KestrelStatus::Ok);
        let _ = drain(ws);
        // All four ids left the pending set on their terminal replies.
        let status = status_json(ws);
        assert_eq!(status["pending_count"], 0);
        close_ws(ws);
    }

    #[test]
    fn v2_fs_mutation_builders_reject_v1_negotiated_session() {
        // Version negotiation (issue #515): once a protocol-1 Pong
        // (no fs_mutate) has been fed, the v2 builders refuse with
        // InvalidArgument — outs zeroed, sticky error naming the gate —
        // so a v1-negotiated session never emits a frame its peer
        // cannot decode. A later protocol-2 Pong re-enables them.
        let ws = new_ws();
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_hello(
                    ws,
                    c("v1-shell").as_ptr(),
                    std::ptr::null(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let hello_id = id;
        let (status, _) = feed(
            ws,
            &Response::Pong {
                id: hello_id,
                protocol: 1,
                version: "0.1.0".into(),
                capabilities: Capabilities {
                    fs_read: true,
                    ..Default::default()
                },
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        let events = drain(ws);
        assert_eq!(events[0]["protocol"], 1);
        assert_eq!(events[0]["capabilities"]["fs_mutate"], false);

        for build in [0, 1, 2, 3] {
            frame = KestrelString::EMPTY;
            id = 99;
            let status = unsafe {
                match build {
                    0 => kestrel_remote_fs_copy(
                        ws,
                        c("/w/a").as_ptr(),
                        c("/w/b").as_ptr(),
                        0,
                        &mut frame,
                        &mut id,
                    ),
                    1 => kestrel_remote_fs_rename(
                        ws,
                        c("/w/a").as_ptr(),
                        c("/w/b").as_ptr(),
                        0,
                        &mut frame,
                        &mut id,
                    ),
                    2 => {
                        kestrel_remote_fs_create_dir(ws, c("/w/d").as_ptr(), 1, &mut frame, &mut id)
                    }
                    _ => kestrel_remote_fs_remove(ws, c("/w/a").as_ptr(), &mut frame, &mut id),
                }
            };
            assert_eq!(status, KestrelStatus::InvalidArgument, "builder {build}");
            assert_eq!(frame.len, 0, "builder {build} frame must stay zeroed");
            assert!(frame.ptr.is_null(), "builder {build}");
            assert_eq!(id, 0, "builder {build} id must stay zeroed");
        }
        let mut err = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_workspace_last_error(ws, &mut err) },
            KestrelStatus::Ok
        );
        let err_text = unsafe {
            std::str::from_utf8(std::slice::from_raw_parts(err.ptr.cast::<u8>(), err.len))
        }
        .unwrap()
        .to_string();
        free(&err);
        assert!(err_text.contains("fs_mutate"), "{err_text}");
        assert!(err_text.contains("protocol 1"), "{err_text}");

        // Protocol 2 with fs_mutate negotiated: builders succeed again.
        assert_eq!(
            unsafe {
                kestrel_remote_hello(
                    ws,
                    c("v2-shell").as_ptr(),
                    std::ptr::null(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _) = feed(
            ws,
            &Response::Pong {
                id,
                protocol: 2,
                version: "0.2.0".into(),
                capabilities: Capabilities::all(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        let events = drain(ws);
        assert_eq!(events[0]["capabilities"]["fs_mutate"], true);
        frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_fs_remove(ws, c("/w/a").as_ptr(), &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        free(&frame);
        close_ws(ws);
    }

    #[test]
    fn v2_fs_mutation_builder_argument_validation() {
        let ws = new_ws();
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;

        // Null paths are NullString; bad bool flags are InvalidArgument;
        // outs stay zeroed in every case.
        assert_eq!(
            unsafe {
                kestrel_remote_fs_copy(
                    ws,
                    std::ptr::null(),
                    c("/w/b").as_ptr(),
                    0,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::NullString
        );
        assert_eq!(frame.len, 0);
        assert_eq!(id, 0);
        assert_eq!(
            unsafe {
                kestrel_remote_fs_copy(
                    ws,
                    c("/w/a").as_ptr(),
                    std::ptr::null(),
                    0,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::NullString
        );
        assert_eq!(
            unsafe {
                kestrel_remote_fs_rename(
                    ws,
                    c("/w/a").as_ptr(),
                    c("/w/b").as_ptr(),
                    2,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(frame.len, 0);
        assert_eq!(
            unsafe {
                kestrel_remote_fs_create_dir(ws, c("/w/d").as_ptr(), -1, &mut frame, &mut id)
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe { kestrel_remote_fs_remove(ws, std::ptr::null(), &mut frame, &mut id) },
            KestrelStatus::NullString
        );
        // Null handle / null frame_out follow the house contract.
        assert_eq!(
            unsafe {
                kestrel_remote_fs_remove(
                    std::ptr::null_mut(),
                    c("/w/a").as_ptr(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::NullHandle
        );
        assert_eq!(
            unsafe {
                kestrel_remote_fs_copy(
                    ws,
                    c("/w/a").as_ptr(),
                    c("/w/b").as_ptr(),
                    0,
                    std::ptr::null_mut(),
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        close_ws(ws);
    }

    #[test]
    fn connection_lost_terminates_every_pending_kind_in_id_order() {
        // #402: socket drop / iPad sleep — the shell (socket owner)
        // reports the loss; every pending id gets one terminal
        // error and the pending set clears.
        let ws = new_ws();
        // One pending id of each kind: unary (FsStat), watch, search, LSP.
        let mut frame = KestrelString::EMPTY;
        let mut unary_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/a.rs").as_ptr(), &mut frame, &mut unary_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let mut watch_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_watch(ws, c("/w").as_ptr(), 1, &mut frame, &mut watch_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let mut search_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_search(
                    ws,
                    c("/w").as_ptr(),
                    c("needle").as_ptr(),
                    0,
                    0,
                    std::ptr::null(),
                    -1,
                    &mut frame,
                    &mut search_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let mut lsp_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_lsp_spawn(
                    ws,
                    c("clangd").as_ptr(),
                    c("[]").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut frame,
                    &mut lsp_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        assert_eq!(status_json(ws)["pending_count"], 4);

        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_connection_lost(
                    ws,
                    c("socket closed after iPad sleep").as_ptr(),
                    &mut effects,
                )
            },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        assert_eq!(parsed["outcome"], "connection_lost");
        assert_eq!(parsed["terminated"], 4);

        let events = drain(ws);
        assert_eq!(events.len(), 4);
        let mut seen_ids = Vec::new();
        for event in &events {
            assert_eq!(event["kind"], "error");
            assert_eq!(event["code"], "io");
            assert_eq!(event["message"], "socket closed after iPad sleep");
            seen_ids.push(event["id"].as_u64().unwrap());
        }
        assert_eq!(seen_ids, vec![unary_id, watch_id, search_id, lsp_id]);
        assert_eq!(status_json(ws)["pending_count"], 0);

        // Frames for the dead session's ids are now ignored.
        let (status, effects) = feed(
            ws,
            &Response::Exit {
                id: search_id,
                code: 0,
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");
        assert!(drain(ws).is_empty());

        // Second report on the drained handle: terminated 0, no events.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_connection_lost(ws, std::ptr::null(), &mut effects) },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        assert_eq!(parsed["terminated"], 0);
        assert!(drain(ws).is_empty());
        close_ws(ws);
    }

    #[test]
    fn connection_lost_idle_default_message_and_validation() {
        let ws = new_ws();
        // Idle + null message: Ok, terminated 0, no events.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_connection_lost(ws, std::ptr::null(), &mut effects) },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        assert_eq!(
            parsed,
            json!({"outcome": "connection_lost", "terminated": 0})
        );
        assert!(drain(ws).is_empty());

        // Null message with a pending request: built-in default names the drop.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_stat(ws, c("/w/a.rs").as_ptr(), &mut frame, std::ptr::null_mut())
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_connection_lost(ws, std::ptr::null(), &mut effects) },
            KestrelStatus::Ok
        );
        free(&effects);
        let events = drain(ws);
        assert_eq!(events.len(), 1);
        let message = events[0]["message"].as_str().unwrap();
        assert!(
            message.contains("connection") && message.contains("lost"),
            "default message names the drop: {message:?}"
        );

        // Null effects out: InvalidArgument and pending state untouched.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_stat(ws, c("/w/b.rs").as_ptr(), &mut frame, std::ptr::null_mut())
            },
            KestrelStatus::Ok
        );
        free(&frame);
        assert_eq!(
            unsafe { kestrel_remote_connection_lost(ws, std::ptr::null(), std::ptr::null_mut()) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(status_json(ws)["pending_count"], 1);

        // Null handle with a valid out: NullHandle, out zeroed.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_connection_lost(std::ptr::null_mut(), std::ptr::null(), &mut effects)
            },
            KestrelStatus::NullHandle
        );
        assert_eq!(effects.len, 0);
        close_ws(ws);
    }

    #[test]
    fn hello_with_options_sends_auth_token_and_null_omits_it() {
        let ws = new_ws();
        // A token rides in the additive Hello field.
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_hello_with_options(
                    ws,
                    c("kestrel-ios/1.0").as_ptr(),
                    std::ptr::null(),
                    c("test-token-0123456789").as_ptr(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::Hello {
                id: hello_id,
                auth_token,
                ..
            } => {
                assert_eq!(hello_id, id);
                assert_eq!(auth_token.as_deref(), Some("test-token-0123456789"));
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        free(&frame);

        // Null token = the plain hello frame (no field on the wire).
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_hello_with_options(
                    ws,
                    c("v").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::Hello { auth_token, .. } => assert_eq!(auth_token, None),
            other => panic!("expected Hello, got {other:?}"),
        }
        free(&frame);
        close_ws(ws);
    }

    #[test]
    fn builders_encode_expected_requests_with_fresh_ids() {
        let ws = new_ws();
        let mut last_id = 0u64;
        let mut check_id = |id: u64| {
            assert!(
                id > last_id,
                "ids must increase, never reuse: {id} <= {last_id}"
            );
            last_id = id;
        };

        // Hello with explicit (partial) capabilities — lenient parse.
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_hello(
                    ws,
                    c("kestrel-ios/1.0").as_ptr(),
                    c(r#"{"fs_read":true,"search":true}"#).as_ptr(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::Hello {
                id: hello_id,
                protocol,
                version,
                capabilities,
                auth_token,
            } => {
                assert_eq!(hello_id, id);
                assert_eq!(protocol, PROTOCOL_VERSION);
                assert_eq!(version, "kestrel-ios/1.0");
                assert!(capabilities.fs_read && capabilities.search);
                assert!(!capabilities.fs_write && !capabilities.exec);
                assert_eq!(auth_token, None, "plain hello sends no token");
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        free(&frame);

        // Hello with null capabilities → this surface's default set.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_hello(ws, c("v").as_ptr(), std::ptr::null(), &mut frame, &mut id)
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::Hello { capabilities, .. } => {
                assert!(capabilities.fs_read && capabilities.fs_write && capabilities.fs_watch);
                assert!(capabilities.search && capabilities.lsp && capabilities.exec);
                assert!(capabilities.fs_mutate);
                assert!(!capabilities.pty);
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        free(&frame);

        // FsRead with offset/max.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_read(ws, c("/w/main.rs").as_ptr(), 100, 512, &mut frame, &mut id)
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::FsRead {
                path,
                offset,
                max_bytes,
                ..
            } => {
                assert_eq!(path, "/w/main.rs");
                assert_eq!(offset, Some(100));
                assert_eq!(max_bytes, Some(512));
            }
            other => panic!("expected FsRead, got {other:?}"),
        }
        free(&frame);

        // FsWrite atomic.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_write(
                    ws,
                    c("/w/main.rs").as_ptr(),
                    c("fn main() {}\n").as_ptr(),
                    1,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::FsWrite { data, atomic, .. } => {
                assert_eq!(data, "fn main() {}\n");
                assert!(atomic);
            }
            other => panic!("expected FsWrite, got {other:?}"),
        }
        free(&frame);

        // FsWriteBytes: interior NULs survive (the C-string builder
        // above truncates at the first NUL); invalid UTF-8 and a
        // null buffer with nonzero length refuse with outs zeroed;
        // null + 0 writes an empty file.
        let payload: &[u8] = b"a\0b\n";
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_write_bytes(
                    ws,
                    c("/w/main.rs").as_ptr(),
                    payload.as_ptr(),
                    payload.len(),
                    1,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::FsWrite { data, atomic, .. } => {
                assert_eq!(data, "a\0b\n");
                assert!(atomic);
            }
            other => panic!("expected FsWrite, got {other:?}"),
        }
        free(&frame);

        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_write_bytes(
                    ws,
                    c("/w/main.rs").as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::FsWrite { data, .. } => assert_eq!(data, ""),
            other => panic!("expected FsWrite, got {other:?}"),
        }
        free(&frame);

        let invalid_utf8: &[u8] = &[0xFF];
        for (data, len, want) in [
            (invalid_utf8.as_ptr(), 1usize, KestrelStatus::InvalidUtf8),
            (std::ptr::null(), 3usize, KestrelStatus::NullString),
        ] {
            let mut frame = KestrelString::EMPTY;
            let mut bad_id = 9u64;
            assert_eq!(
                unsafe {
                    kestrel_remote_fs_write_bytes(
                        ws,
                        c("/w/main.rs").as_ptr(),
                        data,
                        len,
                        1,
                        &mut frame,
                        &mut bad_id,
                    )
                },
                want
            );
            assert_eq!(frame.len, 0, "frame_out zeroed on error");
            assert_eq!(bad_id, 0, "id_out zeroed on error");
            free(&frame);
        }

        // FsList / FsStat / FsWatch.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_fs_list(ws, c("/w").as_ptr(), 0, &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        check_id(id);
        assert!(matches!(decode_frame(&frame), Request::FsList { .. }));
        free(&frame);

        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/main.rs").as_ptr(), &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        check_id(id);
        assert!(matches!(decode_frame(&frame), Request::FsStat { .. }));
        free(&frame);

        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_fs_watch(ws, c("/w").as_ptr(), 1, &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::FsWatch { recursive, .. } => assert!(recursive),
            other => panic!("expected FsWatch, got {other:?}"),
        }
        free(&frame);
        let watch_id = id;

        // Search with all knobs.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_search(
                    ws,
                    c("/w").as_ptr(),
                    c("needle\\d+").as_ptr(),
                    1,
                    1,
                    c("*.rs").as_ptr(),
                    25,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::Search {
                regex,
                case_sensitive,
                glob,
                max_results,
                ..
            } => {
                assert!(regex && case_sensitive);
                assert_eq!(glob.as_deref(), Some("*.rs"));
                assert_eq!(max_results, Some(25));
            }
            other => panic!("expected Search, got {other:?}"),
        }
        free(&frame);

        // Cancel targets the watch under its own fresh id.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_cancel(ws, watch_id, &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        check_id(id);
        match decode_frame(&frame) {
            Request::Cancel {
                id: cancel_id,
                target,
            } => {
                assert_eq!(cancel_id, id);
                assert_eq!(target, watch_id);
            }
            other => panic!("expected Cancel, got {other:?}"),
        }
        free(&frame);

        // LSP spawn with args/env JSON.
        let mut frame = KestrelString::EMPTY;
        let mut session_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_lsp_spawn(
                    ws,
                    c("rust-analyzer").as_ptr(),
                    c(r#"["--stdio"]"#).as_ptr(),
                    c("/w").as_ptr(),
                    c(r#"{"ZED":"last","ALPHA":"first"}"#).as_ptr(),
                    &mut frame,
                    &mut session_id,
                )
            },
            KestrelStatus::Ok
        );
        check_id(session_id);
        match decode_frame(&frame) {
            Request::LspSpawn {
                program,
                args,
                cwd,
                env,
                ..
            } => {
                assert_eq!(program, "rust-analyzer");
                assert_eq!(args, ["--stdio"]);
                assert_eq!(cwd.as_deref(), Some("/w"));
                assert_eq!(env[0].key, "ALPHA");
                assert_eq!(env[1].key, "ZED");
            }
            other => panic!("expected LspSpawn, got {other:?}"),
        }
        free(&frame);

        // Status reflects the pending mix.
        let status = status_json(ws);
        assert_eq!(status["watch_ids"], json!([watch_id]));
        assert_eq!(status["lsp_ids"], json!([session_id]));
        assert_eq!(status["search_ids"].as_array().unwrap().len(), 1);
        close_ws(ws);
    }

    #[test]
    fn builder_validation_errors_leave_no_pending() {
        let ws = new_ws();
        let pending_before = status_json(ws)["pending_count"].clone();

        // Bad bool args.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_list(ws, c("/w").as_ptr(), 2, &mut frame, std::ptr::null_mut())
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(frame.len, 0);
        free(&frame);

        // Negative offset beyond -1.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_read(
                    ws,
                    c("/w/a").as_ptr(),
                    -2,
                    -1,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidArgument
        );
        free(&frame);

        // Null path.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_stat(ws, std::ptr::null(), &mut frame, std::ptr::null_mut())
            },
            KestrelStatus::NullString
        );
        free(&frame);

        // Malformed capabilities JSON (non-object).
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_hello(
                    ws,
                    c("v").as_ptr(),
                    c("[1,2]").as_ptr(),
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidArgument
        );
        free(&frame);

        // LSP spawn: empty program, non-array args, non-string env values.
        for (program, args, env) in [
            ("", "[]", "{}"),
            ("rust-analyzer", "{}", "{}"),
            ("rust-analyzer", "[]", r#"{"A":1}"#),
        ] {
            let mut frame = KestrelString::EMPTY;
            assert_eq!(
                unsafe {
                    kestrel_remote_lsp_spawn(
                        ws,
                        c(program).as_ptr(),
                        c(args).as_ptr(),
                        std::ptr::null(),
                        c(env).as_ptr(),
                        &mut frame,
                        std::ptr::null_mut(),
                    )
                },
                KestrelStatus::InvalidArgument,
                "program={program} args={args} env={env}"
            );
            assert_eq!(frame.len, 0);
            free(&frame);
        }

        // LSP data/close for unknown sessions.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_lsp_data(ws, 999, c("{}").as_ptr(), &mut frame) },
            KestrelStatus::InvalidArgument
        );
        free(&frame);
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_lsp_close(ws, 999, &mut frame) },
            KestrelStatus::InvalidArgument
        );
        free(&frame);

        assert_eq!(status_json(ws)["pending_count"], pending_before);
        close_ws(ws);
        assert_eq!(
            unsafe { kestrel_remote_workspace_close(std::ptr::null_mut()) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn builder_errors_zero_id_out() {
        // Regression (#267): id_out must be zeroed on every error
        // path, not left holding a stale (sentinel) request id.
        let ws = new_ws();
        let mut frame = KestrelString::EMPTY;
        let mut id = 4242u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_read(ws, c("/w/a").as_ptr(), -2, -1, &mut frame, &mut id) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(id, 0);
        assert_eq!(frame.len, 0);
        free(&frame);

        id = 4242;
        assert_eq!(
            unsafe {
                kestrel_remote_lsp_spawn(
                    ws,
                    c("").as_ptr(),
                    c("[]").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(id, 0);
        free(&frame);

        id = 4242;
        assert_eq!(
            unsafe {
                kestrel_remote_search(
                    ws,
                    c("/w").as_ptr(),
                    c("x").as_ptr(),
                    2,
                    1,
                    std::ptr::null(),
                    -1,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(id, 0);
        free(&frame);

        // Null handle: id_out still zeroed.
        id = 4242;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_stat(std::ptr::null_mut(), c("/w").as_ptr(), &mut frame, &mut id)
            },
            KestrelStatus::NullHandle
        );
        assert_eq!(id, 0);
        free(&frame);
        close_ws(ws);
    }

    #[test]
    fn pending_cap_rejects_builders_until_terminal_frame_frees_slot() {
        // Issue #442: pending entries are only removed by a
        // terminal daemon frame, so a daemon that never replies
        // must not let the map grow without bound while the shell
        // retries. Past the cap builders fail cleanly (outs
        // zeroed) — except Cancel, and a fed terminal frame frees
        // a slot again.
        let ws = new_ws();
        let mut first_id = 0u64;
        for i in 0..MAX_PENDING_REQUESTS {
            let mut frame = KestrelString::EMPTY;
            let mut id = 0u64;
            assert_eq!(
                unsafe {
                    kestrel_remote_fs_stat(ws, c("/w/main.rs").as_ptr(), &mut frame, &mut id)
                },
                KestrelStatus::Ok,
                "builder {i} should succeed below the cap"
            );
            if i == 0 {
                first_id = id;
            }
            free(&frame);
        }

        // At the cap the next builder is refused with outs zeroed
        // and a clear sticky error.
        let mut frame = KestrelString::EMPTY;
        let mut id = 4242u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/main.rs").as_ptr(), &mut frame, &mut id) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(id, 0);
        assert_eq!(frame.len, 0);
        free(&frame);
        let mut err = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_workspace_last_error(ws, &mut err) },
            KestrelStatus::Ok
        );
        assert!(read(&err).contains("too many pending"), "{}", read(&err));
        free(&err);

        // Cancel stays available at the cap so the table can drain.
        let mut frame = KestrelString::EMPTY;
        let mut cancel_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_cancel(ws, first_id, &mut frame, &mut cancel_id) },
            KestrelStatus::Ok
        );
        assert_ne!(cancel_id, 0);
        free(&frame);

        // A terminal frame for a pending id frees a slot and
        // builders succeed again.
        let (status, effects) = feed(
            ws,
            &Response::Error {
                id: first_id,
                code: ErrorCode::Io,
                message: "gone".into(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");
        // The exempt Cancel took a slot of its own; its Ack frees
        // it, leaving the table below the cap again.
        let (status, effects) = feed(ws, &Response::Ack { id: cancel_id });
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/main.rs").as_ptr(), &mut frame, &mut id) },
            KestrelStatus::Ok
        );
        free(&frame);
        close_ws(ws);
    }

    #[test]
    fn feed_routes_events_and_clears_pending() {
        let ws = new_ws();

        // Hello → Pong.
        let mut frame = KestrelString::EMPTY;
        let mut hello_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_hello(
                    ws,
                    c("v").as_ptr(),
                    std::ptr::null(),
                    &mut frame,
                    &mut hello_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, effects) = feed(
            ws,
            &Response::Pong {
                id: hello_id,
                protocol: 1,
                version: "kestrel-remote/1.0".into(),
                capabilities: Capabilities::all(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");

        // FsRead result.
        let mut frame = KestrelString::EMPTY;
        let mut read_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_read(ws, c("/w/a.rs").as_ptr(), -1, -1, &mut frame, &mut read_id)
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _) = feed(
            ws,
            &Response::FsReadResult {
                id: read_id,
                path: "/w/a.rs".into(),
                data: "fn main() {}\n".into(),
                eof: true,
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        // Terminal reply cleared it: a replay is stale → ignored.
        let (status, effects) = feed(
            ws,
            &Response::FsReadResult {
                id: read_id,
                path: "/w/a.rs".into(),
                data: "again".into(),
                eof: true,
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");

        // Foreign id ignored.
        let (status, effects) = feed(ws, &Response::Ack { id: 424242 });
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");
        assert_eq!(effects["id"], 424242);

        // Error clears a unary request and carries the wire code.
        let mut frame = KestrelString::EMPTY;
        let mut stat_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/nope").as_ptr(), &mut frame, &mut stat_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _) = feed(
            ws,
            &Response::Error {
                id: stat_id,
                code: ErrorCode::NotFound,
                message: "no such file".into(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);

        let events = drain(ws);
        let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["pong", "fs_read", "error"]);
        assert_eq!(events[0]["capabilities"]["search"], true);
        assert_eq!(events[1]["data"], "fn main() {}\n");
        assert_eq!(events[1]["eof"], true);
        assert_eq!(events[2]["code"], "not_found");
        assert_eq!(status_json(ws)["pending_count"], 0);
        close_ws(ws);
    }

    #[test]
    fn watch_search_and_lsp_stream_until_terminal() {
        let ws = new_ws();

        // Watch: two events, then daemon ends it with Exit.
        let mut frame = KestrelString::EMPTY;
        let mut watch_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_watch(ws, c("/w").as_ptr(), 1, &mut frame, &mut watch_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        for resp in [
            Response::FsWatchEvent {
                id: watch_id,
                event: WatchEvent::Created {
                    path: "/w/new.rs".into(),
                },
            },
            Response::FsWatchEvent {
                id: watch_id,
                event: WatchEvent::Renamed {
                    from: "/w/new.rs".into(),
                    to: "/w/renamed.rs".into(),
                },
            },
            Response::Exit {
                id: watch_id,
                code: 0,
            },
        ] {
            let (status, effects) = feed(ws, &resp);
            assert_eq!(status, KestrelStatus::Ok);
            assert_eq!(effects["outcome"], "consumed");
        }
        let events = drain(ws);
        assert_eq!(
            events[0]["event"],
            json!({"type": "created", "path": "/w/new.rs"})
        );
        assert_eq!(
            events[1]["event"],
            json!({"type": "renamed", "from": "/w/new.rs", "to": "/w/renamed.rs"})
        );
        assert_eq!(events[2]["kind"], "exit");
        assert!(status_json(ws)["watch_ids"].as_array().unwrap().is_empty());

        // Search: hits stream, Exit terminates.
        let mut frame = KestrelString::EMPTY;
        let mut search_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_search(
                    ws,
                    c("/w").as_ptr(),
                    c("needle").as_ptr(),
                    0,
                    0,
                    std::ptr::null(),
                    -1,
                    &mut frame,
                    &mut search_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let hit = SearchHit {
            path: "/w/a.rs".into(),
            line: 12,
            column: Some(5),
            text: "let needle = 1;".into(),
        };
        for resp in [
            Response::SearchResult { id: search_id, hit },
            Response::Exit {
                id: search_id,
                code: 0,
            },
        ] {
            let (status, _) = feed(ws, &resp);
            assert_eq!(status, KestrelStatus::Ok);
        }
        let events = drain(ws);
        assert_eq!(events[0]["kind"], "search_hit");
        assert_eq!(events[0]["hit"]["line"], 12);
        assert_eq!(events[0]["hit"]["column"], 5);
        assert_eq!(events[0]["hit"]["text"], "let needle = 1;");
        assert_eq!(events[1]["kind"], "exit");

        // LSP session lifecycle.
        let mut frame = KestrelString::EMPTY;
        let mut session_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_lsp_spawn(
                    ws,
                    c("rust-analyzer").as_ptr(),
                    c("[]").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut frame,
                    &mut session_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _) = feed(ws, &Response::LspSpawned { id: session_id });
        assert_eq!(status, KestrelStatus::Ok);

        // Data frames carry the session id and are not re-tracked.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_lsp_data(
                    ws,
                    session_id,
                    c(r#"{"jsonrpc":"2.0"}"#).as_ptr(),
                    &mut frame,
                )
            },
            KestrelStatus::Ok
        );
        match decode_frame(&frame) {
            Request::LspData { id, data } => {
                assert_eq!(id, session_id);
                assert_eq!(data, r#"{"jsonrpc":"2.0"}"#);
            }
            other => panic!("expected LspData, got {other:?}"),
        }
        free(&frame);

        let (status, _) = feed(
            ws,
            &Response::LspData {
                id: session_id,
                data: "Content-Length: 2\r\n\r\n{}".into(),
            },
        );
        assert_eq!(status, KestrelStatus::Ok);

        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_lsp_close(ws, session_id, &mut frame) },
            KestrelStatus::Ok
        );
        assert!(matches!(decode_frame(&frame), Request::LspClose { id } if id == session_id));
        free(&frame);

        let (status, _) = feed(
            ws,
            &Response::Exit {
                id: session_id,
                code: 0,
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        // Session ended: further data frames are refused.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_lsp_data(ws, session_id, c("x").as_ptr(), &mut frame) },
            KestrelStatus::InvalidArgument
        );
        free(&frame);

        let events = drain(ws);
        let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["lsp_spawned", "lsp_data", "exit"]);
        assert!(events[1]["data"]
            .as_str()
            .unwrap()
            .contains("Content-Length"));
        close_ws(ws);
    }

    unsafe extern "C" fn record_event(user_data: *mut c_void, ptr: *const u8, len: usize) {
        let recorded = unsafe { &mut *(user_data.cast::<Vec<String>>()) };
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        recorded.push(String::from_utf8_lossy(bytes).into_owned());
    }

    #[test]
    fn callback_receives_same_events_as_queue() {
        let ws = new_ws();
        let mut recorded: Vec<String> = Vec::new();
        assert_eq!(
            unsafe {
                kestrel_remote_set_event_callback(
                    ws,
                    Some(record_event),
                    (&mut recorded as *mut Vec<String>).cast(),
                )
            },
            KestrelStatus::Ok
        );
        let mut frame = KestrelString::EMPTY;
        let mut stat_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/a.rs").as_ptr(), &mut frame, &mut stat_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _) = feed(
            ws,
            &Response::FsStatResult {
                id: stat_id,
                stat: FsStat {
                    path: "/w/a.rs".into(),
                    kind: FsKind::File,
                    size: Some(42),
                    modified_unix_secs: Some(1_700_000_000),
                    readonly: false,
                },
            },
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(recorded.len(), 1);
        let events = drain(ws);
        assert_eq!(serde_json::to_string(&events[0]).unwrap(), recorded[0]);
        assert_eq!(events[0]["stat"]["kind"], "file");
        assert_eq!(events[0]["stat"]["size"], 42);
        close_ws(ws);
    }

    #[test]
    fn feed_frame_validation_errors_zero_outs() {
        let ws = new_ws();
        let mut frame = KestrelString::EMPTY;
        let mut stat_id = 0u64;
        assert_eq!(
            unsafe { kestrel_remote_fs_stat(ws, c("/w/a.rs").as_ptr(), &mut frame, &mut stat_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let good = encode(&Response::Ack { id: stat_id });

        // Null effects_out: refused before consuming.
        assert_eq!(
            unsafe {
                kestrel_remote_feed_frame(ws, good.as_ptr(), good.len(), std::ptr::null_mut())
            },
            KestrelStatus::InvalidArgument
        );
        // Empty bytes.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_remote_feed_frame(ws, good.as_ptr(), 0, &mut effects) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(effects.len, 0);
        free(&effects);
        // Garbage + trailing bytes.
        for bad in [b"junk".to_vec(), {
            let mut v = good.clone();
            v.push(b'x');
            v
        }] {
            let mut effects = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_remote_feed_frame(ws, bad.as_ptr(), bad.len(), &mut effects) },
                KestrelStatus::InvalidArgument
            );
            assert_eq!(effects.len, 0);
            free(&effects);
        }
        // Still pending after every rejection; the good frame lands.
        assert_eq!(status_json(ws)["pending_count"], 1);
        let (status, effects) = feed(ws, &Response::Ack { id: stat_id });
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");
        assert_eq!(status_json(ws)["pending_count"], 0);

        // Null handle.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_feed_frame(
                    std::ptr::null_mut(),
                    good.as_ptr(),
                    good.len(),
                    &mut effects,
                )
            },
            KestrelStatus::NullHandle
        );
        free(&effects);
        close_ws(ws);
    }

    #[test]
    fn lsp_launch_plan_helper() {
        // Rust file with explicit root.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan(
                    c("/work/app/src/main.rs").as_ptr(),
                    c("/work/app").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["server_id"], "rust-analyzer");
        // Language::name() spellings (display names), engine-canonical.
        assert_eq!(plan["language"], "Rust");
        assert_eq!(plan["command"], "rust-analyzer");
        assert_eq!(plan["root_path"], "/work/app");
        assert!(plan["language_ids"]
            .as_array()
            .unwrap()
            .contains(&json!("rust")));

        // Null root → parent directory.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan(
                    c("/work/app/src/main.swift").as_ptr(),
                    std::ptr::null(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["server_id"], "sourcekit-lsp");
        assert_eq!(plan["root_path"], "/work/app/src");

        // Unknown extension → JSON null, still Ok.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan(c("/w/data.zzz").as_ptr(), std::ptr::null(), &mut out)
            },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out), Value::Null);
        free(&out);

        // Null path reported, out zeroed.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_launch_plan(std::ptr::null(), std::ptr::null(), &mut out) },
            KestrelStatus::NullString
        );
        assert_eq!(out.len, 0);
        free(&out);
    }

    #[test]
    fn lsp_launch_plan_null_root_probes_local_strong_root() {
        // Issue #361: a local Gradle layout — `settings.gradle` at
        // the project root, the file buried under `src/main/java`,
        // a nearer subproject `build.gradle.kts` — must resolve to
        // the strong-marker root (with jdtls `-data` storage under
        // it), not the file's parent directory.
        let root = temp_root("lsp-null-root-java");
        let root_str = root.to_string_lossy().into_owned();
        std::fs::write(root.join("settings.gradle"), "").unwrap();
        let sub = root.join("sub");
        let java_dir = sub.join("src/main/java/aoc/day01");
        std::fs::create_dir_all(&java_dir).unwrap();
        std::fs::write(sub.join("build.gradle.kts"), "").unwrap();
        let java_file = java_dir.join("Day01.java");
        std::fs::write(&java_file, "").unwrap();
        let java_str = java_file.to_string_lossy().into_owned();

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_launch_plan(c(&java_str).as_ptr(), std::ptr::null(), &mut out) },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["server_id"], "jdtls");
        assert_eq!(plan["root_path"], root_str);
        let args = plan["args"].as_array().unwrap();
        assert!(
            args.iter()
                .any(|a| a == &json!(format!("{root_str}/.gradle/jdtls-workspace"))),
            "expected jdtls -data under the settings root, got {args:?}"
        );
        let _ = std::fs::remove_dir_all(&root);

        // Weak markers resolve through the same probe (a Rust
        // `Cargo.toml` ancestor).
        let rust_root = temp_root("lsp-null-root-rust");
        let rust_root_str = rust_root.to_string_lossy().into_owned();
        std::fs::write(rust_root.join("Cargo.toml"), "").unwrap();
        let src = rust_root.join("crates/app/src");
        std::fs::create_dir_all(&src).unwrap();
        let main_rs = src.join("main.rs");
        std::fs::write(&main_rs, "").unwrap();
        let main_str = main_rs.to_string_lossy().into_owned();

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_launch_plan(c(&main_str).as_ptr(), std::ptr::null(), &mut out) },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["server_id"], "rust-analyzer");
        assert_eq!(plan["root_path"], rust_root_str);
        let _ = std::fs::remove_dir_all(&rust_root);
    }

    #[test]
    fn lsp_launch_plan_null_root_missing_local_path_keeps_parent() {
        // Issue #361 fallback: a path that does not exist locally
        // (the daemon-side case) finds no marker, so the root stays
        // the file's parent directory — the previous behaviour.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan(
                    c("/definitely/no/kestrel-361/src/main/java/Day01.java").as_ptr(),
                    std::ptr::null(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["server_id"], "jdtls");
        assert_eq!(
            plan["root_path"],
            "/definitely/no/kestrel-361/src/main/java"
        );
    }

    #[test]
    fn lsp_launch_plan_with_settings_honors_language_settings() {
        let java = "/ws/sub/src/main/java/aoc/day01/Day01.java";

        // Null settings == the settings-free export, byte for byte.
        let mut plain = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_launch_plan(c(java).as_ptr(), c("/ws").as_ptr(), &mut plain) },
            KestrelStatus::Ok
        );
        let plain_text = read(&plain);
        free(&plain);
        let mut styled = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    std::ptr::null(),
                    &mut styled,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read(&styled), plain_text);
        free(&styled);
        let plan: Value = serde_json::from_str(&plain_text).unwrap();
        assert_eq!(plan["server_id"], "jdtls");
        assert_eq!(plan["language"], "Java");
        assert_eq!(plan["root_path"], "/ws");

        // Whitespace-only settings also mean defaults.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    c("  \n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out), plan);
        free(&out);

        // LSP disabled for Java → well-defined null plan.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    c(r#"{"lsp":{"enabled":false}}"#).as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out), Value::Null);
        free(&out);

        // Configured command/args replace the registry defaults.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    c(r#"{"languages":{"java":{"lsp":{"command":"/opt/jdtls/bin/jdtls","args":["-data","/tmp/jdt-data"]}}}}"#)
                        .as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let custom = read_json(&out);
        free(&out);
        assert_eq!(custom["command"], "/opt/jdtls/bin/jdtls");
        assert_eq!(custom["args"], json!(["-data", "/tmp/jdt-data"]));
        assert_eq!(custom["server_id"], "jdtls");

        // Malformed settings JSON → InvalidArgument, out zeroed.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    std::ptr::null(),
                    c("{oops").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null() && out.len == 0);
    }

    #[test]
    fn lsp_probe_request_reports_candidates_and_probe_invocation() {
        let java = "/ws/src/main/java/aoc/day01/Day01.java";

        // Java defaults: one candidate, probe runs `sh -c … jdtls`.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_probe_request(c(java).as_ptr(), std::ptr::null(), &mut out) },
            KestrelStatus::Ok
        );
        let request = read_json(&out);
        free(&out);
        assert_eq!(request["server_id"], "jdtls");
        assert_eq!(request["language"], "Java");
        assert_eq!(request["candidates"], json!(["jdtls"]));
        assert_eq!(request["configured_command"], Value::Null);
        assert_eq!(request["probe_program"], "sh");
        let probe_args = request["probe_args"].as_array().unwrap();
        assert_eq!(probe_args[0], "-c");
        assert_eq!(probe_args[2], "sh");
        assert_eq!(probe_args[3], "jdtls");

        // Python lists both candidates, preferred first.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_probe_request(c("/app/app/mod.py").as_ptr(), std::ptr::null(), &mut out)
            },
            KestrelStatus::Ok
        );
        let request = read_json(&out);
        free(&out);
        assert_eq!(
            request["candidates"],
            json!(["basedpyright-langserver", "pyright-langserver"])
        );

        // Configured command: reported, probe suppressed.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_probe_request(
                    c(java).as_ptr(),
                    c(r#"{"languages":{"java":{"lsp":{"command":"/opt/jdtls/bin/jdtls"}}}}"#)
                        .as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let request = read_json(&out);
        free(&out);
        assert_eq!(request["configured_command"], "/opt/jdtls/bin/jdtls");
        assert_eq!(request["probe_program"], Value::Null);
        assert_eq!(request["probe_args"], json!([]));
        assert_eq!(request["candidates"], json!(["jdtls"]));

        // Disabled language, Blood, and unknown extension: JSON null.
        for (path, settings) in [
            (
                java,
                Some(r#"{"languages":{"java":{"lsp":{"enabled":false}}}}"#),
            ),
            ("/ws/main.blood", None),
            ("/ws/data.zzz", None),
        ] {
            let mut out = KestrelString::EMPTY;
            let settings_text = settings.map(c);
            let settings_ptr = settings_text
                .as_ref()
                .map_or(std::ptr::null(), |text| text.as_ptr());
            assert_eq!(
                unsafe { kestrel_lsp_probe_request(c(path).as_ptr(), settings_ptr, &mut out) },
                KestrelStatus::Ok,
                "{path}"
            );
            assert_eq!(read_json(&out), Value::Null, "{path}");
            free(&out);
        }

        // Malformed settings → InvalidArgument, out zeroed; null
        // path → NullString.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe { kestrel_lsp_probe_request(c(java).as_ptr(), c("{oops").as_ptr(), &mut out) },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null() && out.len == 0);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_lsp_probe_request(std::ptr::null(), std::ptr::null(), &mut out) },
            KestrelStatus::NullString
        );
        free(&out);
    }

    #[test]
    fn lsp_launch_plan_with_probe_constrains_to_available_candidates() {
        let java = "/ws/src/main/java/aoc/day01/Day01.java";
        let python = "/app/app/mod.py";

        // Null probe_output == no probe: byte-identical to the
        // settings-aware export (legacy blind default).
        let mut blind = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_settings(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    std::ptr::null(),
                    &mut blind,
                )
            },
            KestrelStatus::Ok
        );
        let blind_text = read(&blind);
        free(&blind);
        let mut unprobed = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_probe(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut unprobed,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read(&unprobed), blind_text);
        free(&unprobed);

        // Probe confirmed jdtls on the host: same plan as blind.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_probe(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    std::ptr::null(),
                    c("available:jdtls\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read(&out), blind_text);
        free(&out);

        // Probe ran, found nothing (empty stdout): JSON null — the
        // shell must not spawn. Same for output naming only
        // unrelated tools.
        for probe_output in ["", "available:unrelated-tool\n"] {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe {
                    kestrel_lsp_launch_plan_with_probe(
                        c(java).as_ptr(),
                        c("/ws").as_ptr(),
                        std::ptr::null(),
                        c(probe_output).as_ptr(),
                        &mut out,
                    )
                },
                KestrelStatus::Ok,
                "probe_output={probe_output:?}"
            );
            assert_eq!(
                read_json(&out),
                Value::Null,
                "probe_output={probe_output:?}"
            );
            free(&out);
        }

        // Python: only the fallback probed available -> fallback.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_probe(
                    c(python).as_ptr(),
                    c("/app").as_ptr(),
                    std::ptr::null(),
                    c("available:pyright-langserver\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["command"], "pyright-langserver");
        assert_eq!(plan["args"], json!(["--stdio"]));

        // Configured command beats an empty probe (verbatim launch).
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_probe(
                    c(java).as_ptr(),
                    c("/ws").as_ptr(),
                    c(r#"{"languages":{"java":{"lsp":{"command":"/opt/jdtls/bin/jdtls"}}}}"#)
                        .as_ptr(),
                    c("").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let plan = read_json(&out);
        free(&out);
        assert_eq!(plan["command"], "/opt/jdtls/bin/jdtls");

        // Malformed settings → InvalidArgument, out zeroed.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe {
                kestrel_lsp_launch_plan_with_probe(
                    c(java).as_ptr(),
                    std::ptr::null(),
                    c("{oops").as_ptr(),
                    c("available:jdtls\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null() && out.len == 0);
    }

    // -----------------------------------------------------------------
    // Daemon shuttle: builder frames → real `DaemonFs` → feed back.
    // -----------------------------------------------------------------

    /// Unique temp directory under the system temp dir.
    fn temp_root(tag: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kestrel-capi-remote-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn daemon_shuttle_write_read_list_stat_search_and_watch() {
        use kestrel_remote::DaemonFs;

        let root = temp_root("shuttle");
        let root_str = root.to_string_lossy().into_owned();
        let daemon = DaemonFs::new([root.clone()]).unwrap();
        let (tx, rx) = sync_channel::<Response>(64);
        let ws = new_ws();

        // Helper: run one unary builder frame through the daemon and
        // feed all replies back into the handle.
        fn roundtrip(
            ws: *mut KestrelRemoteWorkspace,
            daemon: &DaemonFs,
            tx: &std::sync::mpsc::SyncSender<Response>,
            rx: &Receiver<Response>,
            frame: Vec<u8>,
        ) -> Vec<Value> {
            let (req, _): (Request, usize) = decode(&frame).unwrap().unwrap();
            assert!(
                daemon.handle(&req, tx),
                "daemon must consume unary/fs requests"
            );
            // Unary replies are sent synchronously by handle().
            while let Ok(resp) = rx.try_recv() {
                let (status, _) = feed(ws, &resp);
                assert_eq!(status, KestrelStatus::Ok);
            }
            drain(ws)
        }

        // FsWrite (atomic) → Ack; file lands on disk.
        let target = format!("{root_str}/hello.rs");
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_write(
                    ws,
                    c(&target).as_ptr(),
                    c("let needle = 42;\nsecond line\n").as_ptr(),
                    1,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let events = roundtrip(ws, &daemon, &tx, &rx, frame_bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "ack");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "let needle = 42;\nsecond line\n"
        );

        // FsRead → fs_read event with the contents.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_read(
                    ws,
                    c(&target).as_ptr(),
                    -1,
                    -1,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let events = roundtrip(ws, &daemon, &tx, &rx, frame_bytes);
        assert_eq!(events[0]["kind"], "fs_read");
        assert_eq!(events[0]["data"], "let needle = 42;\nsecond line\n");
        assert_eq!(events[0]["eof"], true);

        // FsList → our file shows up.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_list(
                    ws,
                    c(&root_str).as_ptr(),
                    0,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let events = roundtrip(ws, &daemon, &tx, &rx, frame_bytes);
        assert_eq!(events[0]["kind"], "fs_list");
        let names: Vec<&str> = events[0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"hello.rs"), "{names:?}");

        // FsStat → file kind + size.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_stat(ws, c(&target).as_ptr(), &mut frame, std::ptr::null_mut())
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let events = roundtrip(ws, &daemon, &tx, &rx, frame_bytes);
        assert_eq!(events[0]["kind"], "fs_stat");
        assert_eq!(events[0]["stat"]["kind"], "file");
        assert_eq!(events[0]["stat"]["size"], 29);

        // Search (literal) streams hits then Exit on a daemon thread.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_remote_search(
                    ws,
                    c(&root_str).as_ptr(),
                    c("needle").as_ptr(),
                    0,
                    1,
                    std::ptr::null(),
                    -1,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let (req, _): (Request, usize) = decode(&frame_bytes).unwrap().unwrap();
        assert!(daemon.handle(&req, &tx));
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_hit = false;
        let mut saw_exit = false;
        while Instant::now() < deadline && !saw_exit {
            if let Ok(resp) = rx.recv_timeout(Duration::from_millis(250)) {
                let is_exit = resp.is_terminal();
                let (status, _) = feed(ws, &resp);
                assert_eq!(status, KestrelStatus::Ok);
                saw_exit = is_exit;
            }
        }
        assert!(saw_exit, "search must terminate");
        let events = drain(ws);
        for event in &events {
            if event["kind"] == "search_hit" {
                saw_hit = true;
                assert_eq!(event["hit"]["text"], "let needle = 42;");
                assert_eq!(event["hit"]["line"], 1);
            }
        }
        assert!(saw_hit, "expected at least one search_hit, got {events:?}");
        assert_eq!(events.last().unwrap()["kind"], "exit");
        assert_eq!(status_json(ws)["pending_count"], 0);

        // Watch: subscribe through the daemon, then mutate a file
        // until an event arrives (registration is synchronous, but
        // allow a few write rounds for the OS watcher to settle).
        let mut frame = KestrelString::EMPTY;
        let mut watch_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_remote_fs_watch(ws, c(&root_str).as_ptr(), 0, &mut frame, &mut watch_id)
            },
            KestrelStatus::Ok
        );
        let frame_bytes =
            unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) }.to_vec();
        free(&frame);
        let (req, _): (Request, usize) = decode(&frame_bytes).unwrap().unwrap();
        assert!(daemon.handle(&req, &tx));

        let watched_path = root.join("watched.txt");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_watch_event = false;
        let mut round = 0u32;
        while Instant::now() < deadline && !saw_watch_event {
            std::fs::write(&watched_path, format!("v{round}\n")).unwrap();
            round += 1;
            if let Ok(resp) = rx.recv_timeout(Duration::from_millis(500)) {
                let (status, _) = feed(ws, &resp);
                assert_eq!(status, KestrelStatus::Ok);
                saw_watch_event = drain(ws)
                    .iter()
                    .any(|e| e["kind"] == "fs_watch" && e["id"] == watch_id);
            }
        }
        assert!(
            saw_watch_event,
            "daemon watch must deliver at least one fs_watch event"
        );

        let _ = std::fs::remove_dir_all(&root);
        close_ws(ws);
    }
}
