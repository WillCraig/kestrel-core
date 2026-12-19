//! Vim mode C ABI for the Swift shell (issue #199).
//!
//! Wraps `kestrel-vim`'s `VimState` replay engine behind one opaque
//! handle so the shell's Vim UI can feed hardware-key notation and
//! render the mode indicator, pending-operator/count status line,
//! search/ex cmdlines, visual selections and the which-key popup
//! without reimplementing any of it. The IdeaVim config layer
//! (#96, on main) is reachable too: load `.ideavimrc` text (or the
//! shipped default) into the state and mappings, options and the
//! which-key model apply to subsequent feeds.
//!
//! All exports follow the crate contract in [`crate`]:
//! panic-guarded, [`KestrelStatus`] errors, core-owned
//! [`KestrelString`] outs freed with
//! [`kestrel_string_free`](crate::kestrel_string_free).
//!
//! # Text ownership (important)
//!
//! `VimState` owns a `String` snapshot of the buffer; it is not yet
//! integrated with the rope `Editor`. The intended shell loop is:
//! create the handle over the editor's current text, feed keys, then
//! read [`kestrel_vim_text`] and the status JSON back and apply them
//! to the real editor (text replacement + cursor + visual
//! selections), performing any returned effects (write the file,
//! run registry commands, show messages). When the editor changes
//! outside Vim (touch edits, another pane), the shell pushes the
//! new text in with [`kestrel_vim_set_text`] (registers/macros are
//! kept; visual selections and pending operators drop). Handles are not thread-safe; feed from one thread (the
//! shell's input thread) like the editor handle.
//!
//! # Effects JSON
//!
//! [`kestrel_vim_feed`] / [`kestrel_vim_feed_at`] /
//! [`kestrel_vim_poll_at`] write a JSON array of effects:
//! `{"kind":"write","path":string|null,"range":[first,last]|null}`
//! (`range` is the 0-based inclusive line range of a ranged write
//! like `:1,2w`, #645; `null` = whole buffer; a bare `:w` carries
//! the current filename when one is set, #684 — `null` only for an
//! unnamed buffer),
//! `{"kind":"quit"}`,
//! `{"kind":"write_quit","only_if_modified":bool,"force":bool,"path":string|null,"range":[first,last]|null}`
//! (same bare-form filename rule),
//! `{"kind":"edit","path":string|null,"force":bool}`,
//! `{"kind":"open_file","path":string,"raw":string}` (`gf` on the
//! file name under the cursor, #531: `path` is resolved against
//! the current file's directory, else the workspace root set via
//! [`kestrel_vim_set_workspace_root`]; `raw` is the name as
//! written, for the shell's own workspace-root fallback),
//! `{"kind":"open_url","url":string}` (`gx` on the URL under the
//! cursor, #740: the `scheme://…` span exactly as written; `gx`
//! on a file name emits `open_file` above instead),
//! `{"kind":"message","text":string}`, and
//! `{"kind":"command","id":string}` (a Kestrel command-registry id
//! for the shell to run: tab/window switching, `<Action>`
//! translations, history listings, …; `:bd` also encodes this way
//! — plain `:bd` is exactly `{"kind":"command","id":"buffer.close"}`,
//! while `:2bd`/`:bd name`/`:bd!` add `"buffer":n` / `"range":…` /
//! `"name":…` / `"force":true` target fields, #532 — a shell must
//! honour those fields instead of closing the current buffer), and
//! `{"kind":"unconsumed_key","key":string}` (a key the engine did
//! not consume — an unmapped Insert-mode Ctrl key, #352 — which
//! the shell may handle itself; `key` is its notation, e.g.
//! `"<C-N>"`), and
//! `{"kind":"fold","action":string,"line":number,"count":number|null}` (a `z…` fold
//! command, #741: `action` is one of `close` (`zc`), `open` (`zo`),
//! `toggle` (`za`), `close_recursive` (`zC`), `open_recursive` (`zO`),
//! `toggle_recursive` (`zA`), `open_at_cursor` (`zv`), `update`
//! (`zx`), `reset` (`zX`), `fold_more` (`zm`), `fold_less` (`zr`),
//! `close_all` (`zM`) or `open_all` (`zR`); `line` is the 0-based
//! cursor line and `count` the typed count, additive and null when
//! absent). The engine applies the action to its fold snapshot and
//! still emits the effect for the shell.
//!
//! # Status JSON
//!
//! [`kestrel_vim_status`] writes `{"mode": string, "cursor": char
//! offset, "modified": bool, "pending_operator": string|null,
//! "pending_mark": "'"|"`"|null (additive, kestrel#131: the pending
//! mark-jump key waiting for its mark name; may be non-null in Insert
//! after `<C-o>'` resumes Insert),
//! "typed_count": number|null, "search_input": {"direction":
//! "forward"|"backward", "text": string}|null,
//! "incsearch_preview": [start,end]|null, "ex_input": string|null,
//! "visual_selections": [[start,end]], "pending_mapping": notation
//! string, "show_mode": bool, "show_cmd": bool, "sneak_enabled":
//! bool, "easymotion_overlay": bool, "easymotion_labels":
//! [{"label": string, "offset": number}] (the pending easymotion
//! labels to draw, #473; empty unless a label session is pending),
//! "easymotion_enabled": bool, "wrap_width": number,
//! "now_ms": number,
//! "which_key_delay_ms": number, "last_unconsumed_key":
//! string|null, "options": {"number": bool,
//! "relativenumber": bool, "wrap": bool, "scrolloff": number,
//! "sidescrolloff": number, "viewport_top": number, "timeout": bool,
//! "timeout_effective": bool, "timeoutlen": number,
//! "which_key": bool}}` (the options object is additive, #349;
//! `timeout_effective` is the InsertEnter/InsertLeave-derived
//! value for the current mode, #461;
//! the editor path exposes the same JSON via
//! `kestrel_editor_vim_status`). Modes are
//! `normal|insert|visual|visual_line|visual_block|select|
//! select_line|select_block|replace`; operators are their key
//! spellings (`d`, `c`, `y`, `>`, `<`, `=`, `g~`, `gu`, `gU`).
//! Visual ranges are char offsets, one per segment (block visual
//! maps 1:1 onto editor multi-cursor selections).
//!
//! # Clock
//!
//! Mapping timeouts (`timeoutlen`, e.g. Insert `jj`) run on the
//! engine's fake clock. [`kestrel_vim_feed_at`] /
//! [`kestrel_vim_poll_at`] take the shell's millisecond clock;
//! plain [`kestrel_vim_feed`] never advances it (timeouts only
//! expire through the `_at` calls).
//!
//! # Clipboard
//!
//! With `clipboard=unnamedplus` (the shipped ideavimrc sets it),
//! yanks/deletes mirror to the clipboard and unnamed reads prefer
//! it. [`kestrel_vim_set_clipboard_callbacks`] bridges that to the
//! shell's pasteboard. Callbacks run synchronously on the feeding
//! thread; user-data pointers must stay valid while the handle is
//! alive.
//!
//! # Example
//!
//! ```
//! use kestrel_capi::vim::*;
//! use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
//!
//! unsafe {
//!     let vim = kestrel_vim_new(c"hello world".as_ptr());
//!     assert!(!vim.is_null());
//!     let mut out = KestrelString::EMPTY;
//!     assert_eq!(kestrel_vim_feed(vim, c"ciwbye<Esc>".as_ptr(), &mut out), KestrelStatus::Ok);
//!     assert_eq!(kestrel_string_free(&out), KestrelStatus::Ok);
//!     assert_eq!(kestrel_vim_text(vim, &mut out), KestrelStatus::Ok);
//!     let text = std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len);
//!     assert_eq!(text, b"bye world");
//!     assert_eq!(kestrel_string_free(&out), KestrelStatus::Ok);
//!     assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
//! }
//! ```

use std::ffi::{c_char, c_void, CString};

use kestrel_vim::easymotion::{valid_target, EasymotionKind};
use kestrel_vim::ex::{AddressRange, LineBase, LineExpr};
use kestrel_vim::operator::Operator;
use kestrel_vim::register::{Clipboard, RegisterContent, RegisterKind, RegisterName};
use kestrel_vim::search::SearchDirection;
use kestrel_vim::state::{Key, VimEffect, VimState};
use kestrel_vim::Mode;

use crate::{
    guard, guard_status, json_out, required_string, string_free_impl, string_out, KestrelStatus,
    KestrelString,
};

/// Opaque Vim handle. Created by [`kestrel_vim_new`], released by
/// [`kestrel_vim_close`]; never construct or inspect one directly.
pub struct KestrelVim {
    state: VimState,
    last_error: String,
}

/// Clipboard read callback: return non-zero and fill `out` with a
/// core-owned string (`kestrel_string_clone`) to supply the current
/// pasteboard text (kind is always charwise on read), or 0 for
/// "empty/unavailable".
pub type KestrelVimClipboardGetCallback =
    Option<unsafe extern "C" fn(*mut c_void, *mut KestrelString) -> i32>;

/// Clipboard write callback: receives the register text as a
/// NUL-terminated string (text containing interior NULs is skipped,
/// never truncated) plus its kind code (0 charwise, 1 linewise,
/// 2 blockwise) and block width in chars (0 unless blockwise).
pub type KestrelVimClipboardSetCallback =
    Option<unsafe extern "C" fn(*mut c_void, *const c_char, i32, usize)>;

// ---------------------------------------------------------------------------
// Inner helpers.
// ---------------------------------------------------------------------------

unsafe fn state_mut<'a>(vim: *mut KestrelVim) -> Result<&'a mut KestrelVim, KestrelStatus> {
    if vim.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &mut *vim })
}

unsafe fn state_ref<'a>(vim: *const KestrelVim) -> Result<&'a KestrelVim, KestrelStatus> {
    if vim.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &*vim })
}

/// Zeroes a string out-parameter.
///
/// # Safety
/// `out` must be writable for one `KestrelString` (checked by caller).
unsafe fn zero_out(out: *mut KestrelString) {
    unsafe { *out = KestrelString::EMPTY };
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "normal",
        Mode::Insert => "insert",
        Mode::Visual => "visual",
        Mode::VisualLine => "visual_line",
        Mode::VisualBlock => "visual_block",
        Mode::Select => "select",
        Mode::SelectLine => "select_line",
        Mode::SelectBlock => "select_block",
        Mode::Replace => "replace",
    }
}

fn operator_name(operator: Operator) -> &'static str {
    match operator {
        Operator::Delete => "d",
        Operator::Change => "c",
        Operator::Yank => "y",
        Operator::IndentRight => ">",
        Operator::IndentLeft => "<",
        Operator::Equal => "=",
        Operator::ToggleCase => "g~",
        Operator::Lowercase => "gu",
        Operator::Uppercase => "gU",
        Operator::Format => "gq",
    }
}

/// One ex address (`LineExpr`) as JSON for `:bd` ranges (#532):
/// `{"absolute":n,"offset":o}` / `{"dollar":true,"offset":o}` /
/// `{"dot":true,"offset":o}` / `{"mark":"a","offset":o}` /
/// `{"pattern":p,"backward":bool,"offset":o}`. For `:bd` the shell
/// resolves these against its buffer list (buffer numbers, not
/// lines), so the base kind must survive the crossing verbatim.
fn line_expr_value(expr: &LineExpr) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match &expr.base {
        LineBase::Absolute(n) => {
            obj.insert("absolute".to_string(), serde_json::json!(n));
        }
        LineBase::Dollar => {
            obj.insert("dollar".to_string(), serde_json::json!(true));
        }
        LineBase::Dot => {
            obj.insert("dot".to_string(), serde_json::json!(true));
        }
        LineBase::Mark(c) => {
            obj.insert("mark".to_string(), serde_json::json!(c.to_string()));
        }
        LineBase::Pattern { pattern, backward } => {
            obj.insert("pattern".to_string(), serde_json::json!(pattern));
            obj.insert("backward".to_string(), serde_json::json!(backward));
        }
    }
    obj.insert("offset".to_string(), serde_json::json!(expr.offset));
    serde_json::Value::Object(obj)
}

/// `:bd[elete]` effect JSON (#532): the shell-facing shape stays
/// `{"kind":"command","id":"buffer.close"}` (exactly what plain
/// `:bd` emitted before #532, so existing shell handling keeps
/// working) with additive target fields when typed: `"buffer":n`
/// for a single absolute count (`:2bd`), `"range":{start,end}` for
/// any other leading address (`:1,3bd`, `:%bd`), `"name":…` for the
/// buffer-name argument, and `"force":true` for `:bd!`. A `name`
/// present means *that* buffer, never the current one — shells
/// must prefer the target fields over the bare `buffer.close` id.
fn buffer_delete_value(
    range: Option<&AddressRange>,
    name: Option<&str>,
    force: bool,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("kind".to_string(), serde_json::json!("command"));
    obj.insert("id".to_string(), serde_json::json!("buffer.close"));
    insert_buffer_target(&mut obj, range, name, force);
    serde_json::Value::Object(obj)
}

/// `:buffer {name}` effect JSON (#739): `{"kind":"buffer_switch",…}`
/// with the same additive target fields as `:bd` (`"buffer":n` /
/// `"range":{start,end}` / `"name":…` / `"force":true`). Unlike
/// `:bd` there is no pre-existing shell shape to preserve (the
/// command was E492 before), so the kind is its own rather than a
/// `buffer.alternate`-style command id.
fn buffer_switch_value(
    range: Option<&AddressRange>,
    name: Option<&str>,
    force: bool,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("kind".to_string(), serde_json::json!("buffer_switch"));
    insert_buffer_target(&mut obj, range, name, force);
    serde_json::Value::Object(obj)
}

/// The shared verbatim-target fields of the `:bd`/`:buffer`
/// effect encodings (`"buffer":n` for a single absolute count,
/// `"range":{start,end}` for any other leading address,
/// `"name":…`, `"force":true`).
fn insert_buffer_target(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    range: Option<&AddressRange>,
    name: Option<&str>,
    force: bool,
) {
    if let Some(range) = range {
        let single_absolute = if range.start == range.end {
            match range.start.base {
                LineBase::Absolute(n) if range.start.offset == 0 => Some(n),
                _ => None,
            }
        } else {
            None
        };
        match single_absolute {
            Some(n) => {
                obj.insert("buffer".to_string(), serde_json::json!(n));
            }
            None => {
                obj.insert(
                    "range".to_string(),
                    serde_json::json!({
                        "start": line_expr_value(&range.start),
                        "end": line_expr_value(&range.end),
                    }),
                );
            }
        }
    }
    if let Some(name) = name {
        obj.insert("name".to_string(), serde_json::json!(name));
    }
    if force {
        obj.insert("force".to_string(), serde_json::json!(true));
    }
}

pub(crate) fn effects_value(effects: &[VimEffect]) -> serde_json::Value {
    serde_json::json!(effects
        .iter()
        .map(|effect| match effect {
            VimEffect::Write { path, range } => {
                serde_json::json!({"kind": "write", "path": path, "range": range})
            }
            VimEffect::Quit => serde_json::json!({"kind": "quit"}),
            VimEffect::WriteQuit {
                only_if_modified,
                force,
                path,
                range,
            } => serde_json::json!({
                "kind": "write_quit",
                "only_if_modified": only_if_modified,
                "force": force,
                "path": path,
                "range": range,
            }),
            VimEffect::Edit { path, force } => serde_json::json!({
                "kind": "edit", "path": path, "force": force,
            }),
            VimEffect::OpenFile { path, raw } => serde_json::json!({
                "kind": "open_file", "path": path, "raw": raw,
            }),
            VimEffect::OpenUrl { url } => serde_json::json!({
                "kind": "open_url", "url": url,
            }),
            VimEffect::BufferDelete { range, name, force } => {
                buffer_delete_value(range.as_ref(), name.as_deref(), *force)
            }
            VimEffect::BufferSwitch { range, name, force } => {
                buffer_switch_value(range.as_ref(), name.as_deref(), *force)
            }
            VimEffect::Message(text) => {
                serde_json::json!({"kind": "message", "text": text})
            }
            VimEffect::Command(id) => serde_json::json!({"kind": "command", "id": id}),
            VimEffect::UnconsumedKey(key) => {
                serde_json::json!({"kind": "unconsumed_key", "key": key.notation()})
            }
            VimEffect::YankHighlight { ranges } => serde_json::json!({
                "kind": "yank_highlight",
                "ranges": ranges
                    .iter()
                    .map(|(start, end)| serde_json::json!([start, end]))
                    .collect::<Vec<_>>(),
            }),
            VimEffect::Fold {
                action,
                line,
                count,
            } => serde_json::json!({
                "kind": "fold",
                "action": action.as_str(),
                "line": line,
                "count": count.map(|n| n.get()),
            }),
        })
        .collect::<Vec<_>>())
}

pub(crate) fn diagnostics_value(
    diagnostics: &[kestrel_vim::config::Diagnostic],
) -> serde_json::Value {
    serde_json::json!(diagnostics
        .iter()
        .map(|d| serde_json::json!({"line": d.line, "message": d.message}))
        .collect::<Vec<_>>())
}

pub(crate) fn status_value(state: &VimState) -> serde_json::Value {
    let search_input = state.search_input().map(|(direction, text)| {
        serde_json::json!({
            "direction": match direction {
                SearchDirection::Forward => "forward",
                SearchDirection::Backward => "backward",
            },
            "text": text,
        })
    });
    let pending_mapping: String = state
        .pending_mapping()
        .iter()
        .map(Key::notation)
        .collect::<Vec<_>>()
        .join("");
    serde_json::json!({
        "mode": mode_name(state.mode()),
        "cursor": state.cursor(),
        // Engine viewport top (#632, additive): where `<C-e>` /
        // `<C-y>` and scrolloff adjustment scrolled the window.
        // Mirrors `options.viewport_top`; shells following
        // engine-driven scrolls adopt it as the next frame's
        // `first_row` (the shell's frame value stays authoritative
        // until it does).
        "viewport_top": state.viewport_top(),
        "modified": state.modified(),
        "pending_operator": state.pending_operator().map(operator_name),
        // Pending mark-jump key (kestrel#131, additive): "'" or "`" while
        // waiting for the mark name, null otherwise. Can be non-null in
        // Insert after `<C-o>'` resumes Insert.
        "pending_mark": state.pending_mark().map(|c| c.to_string()),
        "typed_count": state.typed_count(),
        "search_input": search_input,
        "incsearch_preview": state.incsearch_preview(),
        "ex_input": state.ex_input(),
        "visual_selections": state
            .visual_selections()
            .iter()
            .map(|r| serde_json::json!([r.start, r.end]))
            .collect::<Vec<_>>(),
        "pending_mapping": pending_mapping,
        "show_mode": state.show_mode(),
        "show_cmd": state.show_cmd(),
        "sneak_enabled": state.sneak_enabled(),
        // Jump/change lists (#520, additive): char offsets, oldest
        // first, for the shell's :jumps panel and status display.
        "jumps": state.jump_positions(),
        "changes": state.change_positions(),
        // Current jump entry (kestrel #101, additive): index into
        // `jumps` for the panel's `>` row, or null at the present
        // (no `<C-o>` navigation outstanding).
        "jump_index": state.jump_index(),
        // Named marks (kestrel #101, additive): `[{"mark", "line",
        // "col"}]` with 0-based char positions, sorted by name,
        // for the shell's :marks panel.
        "marks": marks_value(state),
        // Easymotion label overlay (#473, additive): whether the
        // overlay is opted in, and the labels the shell should draw
        // at their char offsets while a session is pending.
        "easymotion_overlay": state.easymotion_overlay_enabled(),
        "easymotion_labels": easymotion_labels_value(state),
        "easymotion_enabled": state.easymotion_enabled(),
        "wrap_width": state.wrap_width(),
        "now_ms": state.now_ms(),
        "which_key_delay_ms": state.which_key_delay_ms(),
        // Unconsumed-key signal (#352, additive): notation of the
        // last key the engine did not consume, or null. Mirrors the
        // `unconsumed_key` effect; polling shells can read it here
        // without draining effects.
        "last_unconsumed_key": state.last_unconsumed_key().map(|k| k.notation()),
        // Display/behaviour options in force (additive, #349): the
        // shell renderer/status bar reads these instead of
        // duplicating the ideavimrc values.
        "options": {
            "number": state.options().number,
            "relativenumber": state.options().relativenumber,
            "wrap": state.options().wrap,
            "scrolloff": state.options().scrolloff,
            "sidescrolloff": state.options().sidescrolloff,
            // Viewport top (#632): engine state echoed beside the
            // scroll options so the shell can follow scrolls.
            "viewport_top": state.viewport_top(),
            "timeout": state.options().timeout,
            // InsertEnter/InsertLeave-effective value (#461): with
            // the shipped config the base is `notimeout` while
            // Insert mappings (jj) do expire.
            "timeout_effective": state.effective_timeout(),
            "timeoutlen": state.options().timeoutlen,
            "which_key": state.options().which_key,
        },
    })
}

/// Which-Key hints JSON for `state` (shared by the pure and
/// editor-path exports, #349).
pub(crate) fn which_key_hints_value(state: &VimState) -> serde_json::Value {
    serde_json::json!(state
        .which_key_hints()
        .iter()
        .map(|e| serde_json::json!({
            "name": e.name,
            "keys_display": e.keys_display,
            "description": e.description,
            "hidden": e.hidden,
            "is_group": e.is_group,
            "next_key": e.keys.last().map(|k| k.notation()).unwrap_or_default(),
        }))
        .collect::<Vec<_>>())
}

/// Easymotion label JSON for `state` (issue #473, shared by the
/// pure and editor-path exports): `[{"label": string, "offset":
/// char offset}]`, empty unless a label session is pending (and
/// narrowed by any label prefix already typed). The shell draws
/// each label at its offset; the next fed keypress resolves it.
pub(crate) fn easymotion_labels_value(state: &VimState) -> serde_json::Value {
    serde_json::json!(state
        .easymotion_labels()
        .iter()
        .map(|c| serde_json::json!({
            "label": c.label,
            "offset": c.offset,
        }))
        .collect::<Vec<_>>())
}

/// Named-marks JSON for `state` (kestrel #101, shared by the pure
/// and editor-path exports): `[{"mark": string, "line": 0-based
/// line, "col": 0-based char column}]`, sorted by mark name (the
/// engine's `BTreeMap` order). Empty until a mark is set; the
/// shell displays lines/columns 1-based.
pub(crate) fn marks_value(state: &VimState) -> serde_json::Value {
    serde_json::json!(state
        .marks()
        .iter()
        .map(|(name, line, col)| serde_json::json!({
            "mark": name.to_string(),
            "line": line,
            "col": col,
        }))
        .collect::<Vec<_>>())
}

pub(crate) struct ClipboardBridge {
    pub(crate) get: KestrelVimClipboardGetCallback,
    pub(crate) get_data: *mut c_void,
    pub(crate) set: KestrelVimClipboardSetCallback,
    pub(crate) set_data: *mut c_void,
}

// SAFETY: only invoked with the shell's user-data pointers, whose
// validity while the handle lives is the caller's documented
// contract; the bridge holds no interior state.
unsafe impl Send for ClipboardBridge {}
unsafe impl Sync for ClipboardBridge {}

fn kind_code(kind: &RegisterKind) -> (i32, usize) {
    match kind {
        RegisterKind::Charwise => (0, 0),
        RegisterKind::Linewise => (1, 0),
        RegisterKind::Blockwise { width } => (2, *width),
    }
}

impl Clipboard for ClipboardBridge {
    fn set_text(&mut self, content: &RegisterContent) {
        let Some(callback) = self.set else { return };
        // Interior NULs cannot cross as a C string; skip rather than
        // truncate (register text with NULs is vanishingly rare).
        let Ok(text) = CString::new(content.text.as_str()) else {
            return;
        };
        let (code, width) = kind_code(&content.kind);
        let _ = guard(|| unsafe {
            callback(self.set_data, text.as_ptr(), code, width);
        });
    }

    fn get_text(&self) -> Option<RegisterContent> {
        let callback = self.get?;
        let mut out = KestrelString::EMPTY;
        let supplied = guard(|| unsafe { callback(self.get_data, &mut out) }).unwrap_or(0);
        let text = if out.len == 0 || out.ptr.is_null() {
            String::new()
        } else {
            // SAFETY: `out` came from the callback's kestrel_string_clone.
            let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
            String::from_utf8_lossy(bytes).into_owned()
        };
        let _ = string_free_impl(&out);
        (supplied != 0).then(|| RegisterContent::charwise(text))
    }
}

// ---------------------------------------------------------------------------
// Exports.
// ---------------------------------------------------------------------------

/// Creates a Vim state over `text` (null opens an empty buffer;
/// invalid UTF-8 returns null). Free with [`kestrel_vim_close`].
///
/// # Safety
/// `text` must be a valid NUL-terminated string, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_new(text: *const c_char) -> *mut KestrelVim {
    guard(|| {
        let initial = if text.is_null() {
            String::new()
        } else {
            // SAFETY: caller guarantees NUL-terminated or null.
            match unsafe { required_string(text) } {
                Ok(text) => text,
                Err(_) => return std::ptr::null_mut(),
            }
        };
        Box::into_raw(Box::new(KestrelVim {
            state: VimState::new(&initial),
            last_error: String::new(),
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a Vim handle. Null is a no-op returning `Ok`.
///
/// # Safety
/// `vim` must come from [`kestrel_vim_new`] and must not be used
/// afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_close(vim: *mut KestrelVim) -> KestrelStatus {
    guard_status(|| {
        if vim.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live handle, unused afterwards.
        drop(unsafe { Box::from_raw(vim) });
        KestrelStatus::Ok
    })
}

/// Writes the handle's last error message (empty after success) to
/// `out`.
///
/// # Safety
/// `vim` must be a live handle (or null, reported), and `out`
/// writable for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_last_error(
    vim: *const KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, state.last_error.as_bytes()) }
    })
}

/// Feeds one notation string (`"dw"`, `"ciwbye<Esc>"`,
/// `"<C-V>jld"`, `"/pat<CR>"`, `":%s/a/b/g<CR>"`) and writes the
/// effects JSON array (see the module docs) to `out`. The fake
/// clock does not advance; use [`kestrel_vim_feed_at`] for timeout
/// behavior.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `notation` must
/// be a valid NUL-terminated string; `out` must be writable (or
/// null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_feed(
    vim: *mut KestrelVim,
    notation: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    feed_common(vim, notation, None, out)
}

/// Like [`kestrel_vim_feed`], but sets the engine clock to `at_ms`
/// first, so mapping timeouts (`timeoutlen`) apply.
///
/// # Safety
/// Same contract as [`kestrel_vim_feed`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_feed_at(
    vim: *mut KestrelVim,
    notation: *const c_char,
    at_ms: u64,
    out: *mut KestrelString,
) -> KestrelStatus {
    feed_common(vim, notation, Some(at_ms), out)
}

fn feed_common(
    vim: *mut KestrelVim,
    notation: *const c_char,
    at_ms: Option<u64>,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `notation` NUL-terminated or null.
        let Ok(notation) = (unsafe { required_string(notation) }) else {
            state.last_error = "notation is null or not UTF-8".to_string();
            return if notation.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let effects = match at_ms {
            Some(at) => state.state.feed_at(&notation, at),
            None => state.state.feed(&notation),
        };
        state.last_error.clear();
        let value = effects_value(&effects);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Advances the engine clock to `at_ms`, expiring a pending mapping
/// whose `timeoutlen` elapsed (a lone buffered Insert `j` lands as
/// text; an exact mapping fires), and writes any effects JSON.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `out` writable
/// (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_poll_at(
    vim: *mut KestrelVim,
    at_ms: u64,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let effects = state.state.poll_at(at_ms);
        state.last_error.clear();
        let value = effects_value(&effects);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the current buffer text to `out`.
///
/// # Safety
/// Same out contract as [`kestrel_vim_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_text(
    vim: *const KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, state.state.text().as_bytes()) }
    })
}

/// Writes the status JSON object (see the module docs) to `out`.
///
/// # Safety
/// Same out contract as [`kestrel_vim_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_status(
    vim: *const KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = status_value(&state.state);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Writes which-key hints for the currently buffered mapping prefix
/// (leader-level hints when nothing is buffered) as a JSON array:
/// `[{"name", "keys_display", "description", "hidden": bool,
/// "is_group": bool}]`. Empty when `which-key` is off or no config
/// declared hints.
///
/// # Safety
/// Same out contract as [`kestrel_vim_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_which_key_hints(
    vim: *const KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = which_key_hints_value(&state.state);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the pending easymotion labels (issue #473) as a JSON
/// array: `[{"label": string, "offset": char offset}]` — the same
/// value the `easymotion_labels` status field carries. Empty
/// unless a label session is pending. The shell draws each label
/// at its offset; the next key fed through
/// [`kestrel_vim_feed`] resolves it.
///
/// # Safety
/// Same out contract as [`kestrel_vim_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_easymotion_labels(
    vim: *const KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = easymotion_labels_value(&state.state);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Begins an easymotion label session for `target` ahead of the
/// cursor (issue #473) and writes the offered labels JSON (same
/// shape as [`kestrel_vim_easymotion_labels`]) to `out`. `kind` is
/// `0` for a two-character target (`(easymotion-s)`) or `1` for a
/// one-character target (`(easymotion-f)`); a pending operator
/// (e.g. after feeding `d`) is captured and applies to the chosen
/// match. With several matches the session pends for label
/// keypresses fed through [`kestrel_vim_feed`]; with exactly one
/// the jump already happened and with none nothing moved — both
/// write `[]` (tell them apart via the status cursor). An unknown
/// `kind` or a target of the wrong length reports
/// [`KestrelStatus::InvalidArgument`] with `out` zeroed and no
/// state change.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `target` must
/// be a valid NUL-terminated string (or null, reported); `out`
/// must be writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_easymotion_begin(
    vim: *mut KestrelVim,
    kind: i32,
    target: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let Some(kind) = EasymotionKind::from_code(kind) else {
            state.last_error = "easymotion kind must be 0 (two-char) or 1 (one-char)".to_string();
            return KestrelStatus::InvalidArgument;
        };
        // SAFETY: caller guarantees `target` NUL-terminated or null.
        let Ok(target) = (unsafe { required_string(target) }) else {
            state.last_error = "target is null or not UTF-8".to_string();
            return if target.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if !valid_target(kind, &target) {
            state.last_error =
                "easymotion target must be 2 chars (kind 0) or 1 char (kind 1)".to_string();
            return KestrelStatus::InvalidArgument;
        }
        state.state.begin_easymotion(kind, &target);
        state.last_error.clear();
        let value = easymotion_labels_value(&state.state);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Loads an `.ideavimrc` text into the state (options, mappings,
/// which-key model) and writes loader diagnostics JSON
/// (`[{"line": n, "message": string}]`, empty for a clean file) to
/// `out`. Loading never aborts on a bad line; each problem is a
/// diagnostic.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `text` must be a
/// valid NUL-terminated string; `out` must be writable (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_load_ideavimrc(
    vim: *mut KestrelVim,
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            state.last_error = "ideavimrc text is null or not UTF-8".to_string();
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let diagnostics = state.state.load_ideavimrc(&text);
        state.last_error.clear();
        let value = diagnostics_value(&diagnostics);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Loads Will's shipped default ideavimrc (zero diagnostics) and
/// writes the diagnostics JSON to `out` like
/// [`kestrel_vim_load_ideavimrc`].
///
/// # Safety
/// Same handle/out contract as [`kestrel_vim_load_ideavimrc`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_load_shipped_ideavimrc(
    vim: *mut KestrelVim,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        let diagnostics = state.state.load_shipped_ideavimrc();
        state.last_error.clear();
        let value = diagnostics_value(&diagnostics);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Moves the cursor to char offset `pos` (clamped by the engine;
/// for shell taps/clicks).
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_cursor(vim: *mut KestrelVim, pos: usize) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_cursor(pos);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Replaces the buffer text (keeps the mode and registers; drops
/// visual selections and pending operators) and moves the cursor
/// to char offset `cursor` exactly (no Normal-mode clamp, so a
/// shell caret at end-of-line in Insert mode round-trips). This is
/// the sync entry point for edits made outside Vim (IME-committed
/// text, Pencil selections, undo): the shell calls it when its
/// text diverges, instead of recreating the handle and losing
/// registers/macros. `modified` becomes true iff the text changed.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `text` must be
/// a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_text(
    vim: *mut KestrelVim,
    text: *const c_char,
    cursor: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            state.last_error = "text is null or not UTF-8".to_string();
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        state.state.replace_text(&text, cursor);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the current file name (for `%` and `:e %`).
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `name` must be a
/// valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_filename(
    vim: *mut KestrelVim,
    name: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `name` NUL-terminated or null.
        let Ok(name) = (unsafe { required_string(name) }) else {
            state.last_error = "filename is null or not UTF-8".to_string();
            return if name.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        state.state.set_filename(name);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the workspace root used to resolve `gf` file names when
/// the current file has no directory component (#531). An empty
/// string clears it.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `root` must be
/// a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_workspace_root(
    vim: *mut KestrelVim,
    root: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `root` NUL-terminated or null.
        let Ok(root) = (unsafe { required_string(root) }) else {
            state.last_error = "workspace root is null or not UTF-8".to_string();
            return if root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        state.state.set_workspace_root(root);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the `>`/`<` shift width in columns (engine clamps to ≥ 1).
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_shiftwidth(
    vim: *mut KestrelVim,
    columns: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_shiftwidth(columns);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the full-page line count for `<C-F>`/`<C-B>`.
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_page_lines(
    vim: *mut KestrelVim,
    lines: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_page_lines(lines);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the 0-based line at the top of the screen, which
/// `H`/`M`/`L` measure from (#528). The editor shell syncs this
/// from its frame viewport; standalone states take it from here.
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_viewport_top(
    vim: *mut KestrelVim,
    line: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_viewport_top(line);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the `commentstring` for `gcc`/`gc{motion}` (e.g. `"// %s"`).
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `value` must be
/// a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_commentstring(
    vim: *mut KestrelVim,
    value: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `value` NUL-terminated or null.
        let Ok(value) = (unsafe { required_string(value) }) else {
            state.last_error = "commentstring is null or not UTF-8".to_string();
            return if value.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        state.state.set_commentstring(value);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Sets the soft-wrap width in columns used by `gj`/`gk` (0 off).
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_wrap_width(
    vim: *mut KestrelVim,
    columns: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_wrap_width(columns);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Opts in/out of the easymotion label overlay (issue #473): when
/// enabled (nonzero), a typed forward sneak gesture labels every
/// match and waits for a label keypress instead of landing on the
/// first match. Off (the default) keeps plain sneak landing.
/// Turning it off drops any pending label session.
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_easymotion_overlay(
    vim: *mut KestrelVim,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.set_easymotion_overlay(enabled != 0);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Marks the buffer clean (call after a successful `:w` write).
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_mark_saved(vim: *mut KestrelVim) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.mark_saved();
        KestrelStatus::Ok
    })
}

/// Marks the buffer dirty (e.g. a write failed in the shell).
///
/// # Safety
/// `vim` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_mark_modified(vim: *mut KestrelVim) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        state.state.mark_modified();
        KestrelStatus::Ok
    })
}

/// Queues substitute-confirmation answers for upcoming `:s///c`
/// commands: each character of `answers` answers one confirmation
/// (`y`/`Y` yes, `n`/`N` no; anything else is rejected and nothing
/// is queued). An exhausted queue declines, like the engine.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `answers` must
/// be a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_queue_confirmations(
    vim: *mut KestrelVim,
    answers: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `answers` NUL-terminated or null.
        let Ok(answers) = (unsafe { required_string(answers) }) else {
            state.last_error = "answers is null or not UTF-8".to_string();
            return if answers.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if !answers.chars().all(|c| matches!(c, 'y' | 'Y' | 'n' | 'N')) {
            state.last_error = "answers must contain only y/Y/n/N".to_string();
            return KestrelStatus::InvalidArgument;
        }
        let flags = answers.chars().map(|c| matches!(c, 'y' | 'Y'));
        state.state.queue_substitute_confirmations(flags);
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

/// Writes one register's content as JSON to `out`:
/// `{"text": string, "kind": "charwise"|"linewise"|"blockwise",
/// "width": number|null}`, or the JSON literal `null` when the
/// register is empty. `name` is the single register character as
/// typed after `"` (`a`–`z`, `A`–`Z`, `0`–`9`, `-`, `+`, `*`, `/`,
/// `%`, `"`, `_`); anything else (or a multi-char string) reports
/// [`KestrelStatus::InvalidArgument`].
///
/// # Safety
/// `vim` must be a live handle (or null, reported); `name` must be a
/// valid NUL-terminated string; `out` must be writable (or null,
/// reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_register(
    vim: *const KestrelVim,
    name: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `name` NUL-terminated or null.
        let Ok(name) = (unsafe { required_string(name) }) else {
            return if name.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let mut chars = name.chars();
        let parsed = match (chars.next(), chars.next()) {
            (Some(c), None) => RegisterName::from_char(c),
            _ => None,
        };
        let Some(register) = parsed else {
            return KestrelStatus::InvalidArgument;
        };
        let value = match state.state.registers().get(register) {
            Some(content) => {
                let (kind, width) = match &content.kind {
                    RegisterKind::Charwise => ("charwise", None),
                    RegisterKind::Linewise => ("linewise", None),
                    RegisterKind::Blockwise { width } => ("blockwise", Some(*width)),
                };
                serde_json::json!({
                    "text": content.text,
                    "kind": kind,
                    "width": width,
                })
            }
            None => serde_json::Value::Null,
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { json_out(out, &value) }
    })
}

/// Installs pasteboard callbacks for `clipboard=unnamedplus`
/// routing (null callbacks restore the engine's in-memory
/// clipboard). User-data pointers must stay valid while the handle
/// is alive. Callbacks run on the feeding thread. Without
/// `unnamedplus` in force the callbacks are dormant.
///
/// # Safety
/// `vim` must be a live handle (or null, reported); callbacks must
/// be valid C callbacks (or null) honoring the
/// [`KestrelVimClipboardGetCallback`] /
/// [`KestrelVimClipboardSetCallback`] contracts.
#[no_mangle]
pub unsafe extern "C" fn kestrel_vim_set_clipboard_callbacks(
    vim: *mut KestrelVim,
    get: KestrelVimClipboardGetCallback,
    get_user_data: *mut c_void,
    set: KestrelVimClipboardSetCallback,
    set_user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(vim) }) else {
            return KestrelStatus::NullHandle;
        };
        if get.is_none() && set.is_none() {
            state
                .state
                .registers_mut()
                .set_clipboard(Box::new(kestrel_vim::register::InMemoryClipboard::new()));
        } else {
            state
                .state
                .registers_mut()
                .set_clipboard(Box::new(ClipboardBridge {
                    get,
                    get_data: get_user_data,
                    set,
                    set_data: set_user_data,
                }));
        }
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kestrel_string_free;
    use std::ffi::CString;

    /// # Safety-caller: `out` must hold a live core string.
    unsafe fn take_string(out: &KestrelString) -> String {
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
        String::from_utf8(bytes).unwrap()
    }

    fn json_of(out: &KestrelString) -> serde_json::Value {
        let text = unsafe { take_string(out) };
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad JSON {text:?}: {e}"))
    }

    #[test]
    fn gf_emits_open_file_effect_through_c_abi() {
        // #531: `gf` carries the file name under the cursor as an
        // `open_file` effect, resolved against the current file's
        // directory; the workspace-root setter is the fallback
        // when the buffer has no filename.
        let vim = unsafe { kestrel_vim_new(c"see Main.java here".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(
                kestrel_vim_set_workspace_root(std::ptr::null_mut(), c"/aoc".as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_vim_set_workspace_root(vim, std::ptr::null()),
                KestrelStatus::NullString
            );
            assert_eq!(
                kestrel_vim_set_filename(vim, c"/aoc/src/Day01.java".as_ptr()),
                KestrelStatus::Ok
            );
            feed_json(vim, "w");
            assert_eq!(
                feed_json(vim, "gf"),
                serde_json::json!([{
                    "kind": "open_file",
                    "path": "/aoc/src/Main.java",
                    "raw": "Main.java",
                }])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }

        let vim = unsafe { kestrel_vim_new(c"inputs/day15.txt".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(
                kestrel_vim_set_workspace_root(vim, c"/aoc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                feed_json(vim, "gf"),
                serde_json::json!([{
                    "kind": "open_file",
                    "path": "/aoc/inputs/day15.txt",
                    "raw": "inputs/day15.txt",
                }])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn status_json_carries_viewport_top() {
        // #632: `viewport_top` is reported (top level and beside
        // `scrolloff`/`sidescrolloff` in `options`) so the shell
        // can follow engine-driven scrolls (`<C-e>`, scrolloff).
        let text = vec!["xx"; 30].join("\n");
        let text_c = CString::new(text).unwrap();
        let vim = unsafe { kestrel_vim_new(text_c.as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(kestrel_vim_set_page_lines(vim, 10), KestrelStatus::Ok);
            let status = status_json(vim);
            assert_eq!(status["viewport_top"], 0);
            assert_eq!(status["options"]["viewport_top"], 0);
            // `G` scrolls the engine viewport to the last full page.
            let _ = feed_json(vim, "G");
            let status = status_json(vim);
            assert_eq!(status["viewport_top"], 20);
            assert_eq!(status["options"]["viewport_top"], 20);
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn status_json_carries_marks_and_jump_index() {
        // kestrel #101: `marks` (0-based line/col, sorted by name)
        // and `jump_index` (the :jumps panel's `>` row; null at the
        // present) ride the additive status JSON so the shell's
        // :marks/:jumps panels show real engine state.
        let vim = unsafe { kestrel_vim_new(c"alpha\nbeta\ngamma\ndelta".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let status = status_json(vim);
            assert_eq!(status["marks"], serde_json::json!([]));
            assert_eq!(status["jump_index"], serde_json::Value::Null);
            assert_eq!(status["jumps"], serde_json::json!([]));
            // Mark `a` on line 2 (`beta`, char offset 6).
            let _ = feed_json(vim, "j");
            let _ = feed_json(vim, "ma");
            // Search to `delta` records the origin (offset 6) as a
            // jump; at the present the index is null again.
            let _ = feed_json(vim, "/delta<CR>");
            let _ = feed_json(vim, "mB");
            let status = status_json(vim);
            // Sorted by name; the search landing also set the
            // context marks (' and `) at its origin (line 2).
            assert_eq!(
                status["marks"],
                serde_json::json!([
                    {"mark": "'", "line": 1, "col": 0},
                    {"mark": "B", "line": 3, "col": 0},
                    {"mark": "`", "line": 1, "col": 0},
                    {"mark": "a", "line": 1, "col": 0},
                ])
            );
            assert_eq!(status["jumps"], serde_json::json!([6]));
            assert_eq!(status["jump_index"], serde_json::Value::Null);
            // `<C-o>` pushes the present (offset 17) and steps to
            // the recorded origin; `<Tab>` (forward) returns.
            let _ = feed_json(vim, "<C-o>");
            let status = status_json(vim);
            assert_eq!(status["jumps"], serde_json::json!([6, 17]));
            assert_eq!(status["jump_index"], 0);
            let _ = feed_json(vim, "<Tab>");
            let status = status_json(vim);
            assert_eq!(status["jump_index"], 1);
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn fold_commands_emit_fold_effect_through_c_abi() {
        // #741 (slice 5): every `z…` fold command surfaces as a
        // `fold` effect carrying the action spelling, the 0-based
        // cursor line and the additive count (null when absent); the
        // scroll commands emit nothing.
        let vim = unsafe { kestrel_vim_new(c"fn a() {\n    x();\n}".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            // Cursor on line 1 (char offset 10, inside `    x();`).
            assert_eq!(kestrel_vim_set_cursor(vim, 10), KestrelStatus::Ok);
            for (keys, action) in [
                ("zc", "close"),
                ("zo", "open"),
                ("za", "toggle"),
                ("zC", "close_recursive"),
                ("zO", "open_recursive"),
                ("zA", "toggle_recursive"),
                ("zx", "update"),
                ("zX", "reset"),
                ("zm", "fold_more"),
                ("zr", "fold_less"),
                ("zM", "close_all"),
                ("zR", "open_all"),
                ("zv", "open_at_cursor"),
            ] {
                assert_eq!(
                    feed_json(vim, keys),
                    serde_json::json!([{
                        "kind": "fold", "action": action, "line": 1, "count": null,
                    }]),
                    "{keys} must encode as a fold effect at the cursor line"
                );
            }
            assert_eq!(
                feed_json(vim, "2zc"),
                serde_json::json!([{
                    "kind": "fold", "action": "close", "line": 1, "count": 2,
                }]),
                "a counted fold command carries its count additively"
            );
            assert_eq!(feed_json(vim, "zt"), serde_json::json!([]));
            assert_eq!(feed_json(vim, "zz"), serde_json::json!([]));
            assert_eq!(feed_json(vim, "zb"), serde_json::json!([]));
            assert_eq!(text_of(vim), "fn a() {\n    x();\n}");
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn gx_emits_open_url_effect_through_c_abi() {
        // #740: `gx` mid-URL carries the whole `scheme://…` span
        // as an `open_url` effect; `gx` on a file name encodes
        // as `open_file` exactly like `gf`.
        let vim = unsafe { kestrel_vim_new(c"go https://example.com/day1 end".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            feed_json(vim, "w");
            feed_json(vim, "10l");
            assert_eq!(
                feed_json(vim, "gx"),
                serde_json::json!([{
                    "kind": "open_url",
                    "url": "https://example.com/day1",
                }])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }

        let vim = unsafe { kestrel_vim_new(c"see Day1.java here".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(
                kestrel_vim_set_filename(vim, c"/aoc/src/Main.java".as_ptr()),
                KestrelStatus::Ok
            );
            feed_json(vim, "w");
            assert_eq!(
                feed_json(vim, "gx"),
                serde_json::json!([{
                    "kind": "open_file",
                    "path": "/aoc/src/Day1.java",
                    "raw": "Day1.java",
                }])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    fn feed_json(vim: *mut KestrelVim, notation: &str) -> serde_json::Value {
        let c = CString::new(notation).unwrap();
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_feed(vim, c.as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        json_of(&out)
    }

    fn status_json(vim: *mut KestrelVim) -> serde_json::Value {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_status(vim, &mut out) },
            KestrelStatus::Ok
        );
        json_of(&out)
    }

    fn text_of(vim: *mut KestrelVim) -> String {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_text(vim, &mut out) },
            KestrelStatus::Ok
        );
        unsafe { take_string(&out) }
    }

    #[test]
    fn ranged_write_effect_json_carries_range() {
        // Issue #645: `:1,2w` must tell the shell WHICH lines to
        // write; a bare :w carries range:null (whole buffer).
        let vim = unsafe { kestrel_vim_new(c"a\nb\nc".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let effects = feed_json(vim, ":2,3w<CR>");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "write", "path": null, "range": [1, 2]}])
            );
            let effects = feed_json(vim, ":1,2wq<CR>");
            assert_eq!(
                effects,
                serde_json::json!([{
                    "kind": "write_quit",
                    "only_if_modified": false,
                    "force": false,
                    "path": null,
                    "range": [0, 1],
                }])
            );
            // E481 over the wire: :2noh errors and clears nothing.
            let effects = feed_json(vim, ":2noh<CR>");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "message", "text": "E481: No range allowed"}])
            );
            let _ = kestrel_vim_close(vim);
        }
    }

    #[test]
    fn feed_edits_status_and_effects_round_trip() {
        let vim = unsafe { kestrel_vim_new(c"hello world\nfoo bar".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            // ciwbye<Esc> + dot-repeat on the next line (rustdoc path).
            assert_eq!(feed_json(vim, "ciwbye<Esc>"), serde_json::json!([]));
            assert_eq!(text_of(vim), "bye world\nfoo bar");
            assert_eq!(status_json(vim)["mode"], "normal");
            feed_json(vim, "j.");
            assert_eq!(text_of(vim), "bye world\nbye bar");

            // Search input + cursor.
            feed_json(vim, "/world<CR>");
            let status = status_json(vim);
            assert_eq!(status["cursor"], 4);
            assert_eq!(status["search_input"], serde_json::Value::Null);

            // Pending operator + count in status. (After the
            // operator lands, the pre-operator count moves into the
            // pending op context; the engine's typed_count() then
            // reports None until a motion count is typed — asserted
            // here so the FFI mirrors the engine exactly.)
            feed_json(vim, "2");
            assert_eq!(status_json(vim)["typed_count"], 2);
            feed_json(vim, "d");
            let status = status_json(vim);
            assert_eq!(status["pending_operator"], "d");
            assert_eq!(status["typed_count"], serde_json::Value::Null);
            feed_json(vim, "<Esc>");

            // Visual selections are char ranges.
            feed_json(vim, "vll");
            let status = status_json(vim);
            assert_eq!(status["mode"], "visual");
            let sels = status["visual_selections"].as_array().unwrap();
            assert_eq!(sels.len(), 1);
            assert_eq!(
                sels[0][1].as_u64().unwrap() - sels[0][0].as_u64().unwrap(),
                3
            );
            feed_json(vim, "<Esc>");

            // :w effect, then mark_saved clears modified.
            assert!(status_json(vim)["modified"].as_bool().unwrap());
            let effects = feed_json(vim, ":w<CR>");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "write", "path": null, "range": null}])
            );
            assert_eq!(kestrel_vim_mark_saved(vim), KestrelStatus::Ok);
            assert_eq!(status_json(vim)["modified"], false);

            // Yank register read-back.
            feed_json(vim, "gg0yiw");
            let mut out = KestrelString::EMPTY;
            let unnamed = CString::new("\"").unwrap();
            assert_eq!(
                kestrel_vim_register(vim, unnamed.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let value = json_of(&out);
            assert_eq!(value["text"], "bye");
            assert_eq!(value["kind"], "charwise");
            // Empty named register reads as JSON null.
            let a = CString::new("q").unwrap();
            assert_eq!(
                kestrel_vim_register(vim, a.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), serde_json::Value::Null);

            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn bd_effects_carry_count_name_and_force() {
        // #532: plain :bd keeps the pre-existing shell shape
        // byte-for-byte; targeted forms add fields instead of
        // silently closing the current buffer or erroring E492.
        let vim = unsafe { kestrel_vim_new(c"hello".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(
                feed_json(vim, ":bd<CR>"),
                serde_json::json!([{"kind": "command", "id": "buffer.close"}])
            );
            assert_eq!(
                feed_json(vim, ":2bd<CR>"),
                serde_json::json!([{
                    "kind": "command", "id": "buffer.close", "buffer": 2,
                }])
            );
            assert_eq!(
                feed_json(vim, ":bdelete!<CR>"),
                serde_json::json!([{
                    "kind": "command", "id": "buffer.close", "force": true,
                }])
            );
            assert_eq!(
                feed_json(vim, ":bd foo.txt<CR>"),
                serde_json::json!([{
                    "kind": "command", "id": "buffer.close", "name": "foo.txt",
                }])
            );
            assert_eq!(
                feed_json(vim, ":2bdelete! foo.txt<CR>"),
                serde_json::json!([{
                    "kind": "command", "id": "buffer.close", "buffer": 2,
                    "name": "foo.txt", "force": true,
                }])
            );
            // A buffer-number range keeps both ends (shell resolves
            // non-absolute bases against its buffer list).
            assert_eq!(
                feed_json(vim, ":1,3bd<CR>"),
                serde_json::json!([{
                    "kind": "command",
                    "id": "buffer.close",
                    "range": {
                        "start": {"absolute": 1, "offset": 0},
                        "end": {"absolute": 3, "offset": 0},
                    },
                }])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn buffer_switch_effects_carry_target() {
        // #739: `:buffer {name}` emits a typed buffer_switch
        // effect with the same verbatim target fields as `:bd`;
        // navigation commands ride the plain command shape.
        let vim = unsafe { kestrel_vim_new(c"hello".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            assert_eq!(
                feed_json(vim, ":buffer<CR>"),
                serde_json::json!([{"kind": "buffer_switch"}])
            );
            assert_eq!(
                feed_json(vim, ":2buffer<CR>"),
                serde_json::json!([{"kind": "buffer_switch", "buffer": 2}])
            );
            assert_eq!(
                feed_json(vim, ":b foo.txt<CR>"),
                serde_json::json!([{
                    "kind": "buffer_switch", "name": "foo.txt",
                }])
            );
            assert_eq!(
                feed_json(vim, ":bnext<CR>"),
                serde_json::json!([{"kind": "command", "id": "buffer.nextTab"}])
            );
            assert_eq!(
                feed_json(vim, ":split<CR>"),
                serde_json::json!([{"kind": "command", "id": "window.splitBelow"}])
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn shipped_ideavimrc_loads_clean_with_which_key_hints() {
        let vim = unsafe { kestrel_vim_new(c"hello".as_ptr()) };
        unsafe {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), serde_json::json!([]));

            // Leader-level which-key hints exist after loading.
            assert_eq!(
                kestrel_vim_which_key_hints(vim, &mut out),
                KestrelStatus::Ok
            );
            let hints = json_of(&out);
            let hints = hints.as_array().expect("hints array");
            assert!(!hints.is_empty(), "expected shipped hints");
            assert!(
                hints.iter().any(|h| h["description"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("find")),
                "expected a Find hint in {hints:?}"
            );

            // jj escape honours timeoutlen=500 via the _at clock:
            // second j inside the window leaves Insert.
            feed_json(vim, "i");
            let j = CString::new("j").unwrap();
            let mut effects = KestrelString::EMPTY;
            assert_eq!(
                kestrel_vim_feed_at(vim, j.as_ptr(), 1_000, &mut effects),
                KestrelStatus::Ok
            );
            let _ = take_string(&effects);
            assert_eq!(
                kestrel_vim_feed_at(vim, j.as_ptr(), 1_100, &mut effects),
                KestrelStatus::Ok
            );
            let _ = take_string(&effects);
            assert_eq!(status_json(vim)["mode"], "normal");
            assert_eq!(text_of(vim), "hello", "jj must not insert text");

            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn highlightedyank_effect_through_c_api() {
        // Issue #459: `set highlightedyank` (no E518) + a yank
        // surfaces a yank_highlight effect with char ranges.
        let vim = unsafe { kestrel_vim_new(c"hello world".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            let rc = CString::new("set highlightedyank\n").unwrap();
            assert_eq!(
                kestrel_vim_load_ideavimrc(vim, rc.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), serde_json::json!([]), "no E518");

            let effects = feed_json(vim, "yiw");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "yank_highlight", "ranges": [[0, 5]]}])
            );
            assert_eq!(text_of(vim), "hello world", "yank changes nothing");

            let effects = feed_json(vim, "viwy");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "yank_highlight", "ranges": [[0, 5]]}])
            );

            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn status_json_carries_pending_mark() {
        // kestrel#131 core slice: additive pending_mark status field
        // (the typed mark key, or null) so shells can resync after a
        // config reload, including Insert <C-o>' which resumes Insert
        // while core still holds the pending mark.
        let vim = unsafe { kestrel_vim_new(c"one two\nthree".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), serde_json::json!([]));
            assert_eq!(status_json(vim)["pending_mark"], serde_json::Value::Null);

            feed_json(vim, "'");
            assert_eq!(status_json(vim)["pending_mark"], "'");
            feed_json(vim, "<Esc>");
            assert_eq!(status_json(vim)["pending_mark"], serde_json::Value::Null);

            feed_json(vim, "`");
            assert_eq!(status_json(vim)["pending_mark"], "`");
            feed_json(vim, "<Esc>");
            assert_eq!(status_json(vim)["pending_mark"], serde_json::Value::Null);

            feed_json(vim, "i<C-o>'");
            let status = status_json(vim);
            assert_eq!(status["mode"], "insert");
            assert_eq!(status["pending_mark"], "'");
            // The pending mark survives leaving Insert (the kestrel#131
            // edge), and the next Normal key is consumed as mark input
            // rather than a command (so `x` deletes nothing).
            let text_before = text_of(vim);
            feed_json(vim, "<Esc>");
            let status = status_json(vim);
            assert_eq!(status["mode"], "normal");
            assert_eq!(status["pending_mark"], "'");
            feed_json(vim, "x");
            assert_eq!(status_json(vim)["pending_mark"], serde_json::Value::Null);
            assert_eq!(text_of(vim), text_before);
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn shipped_ideavimrc_load_is_safe_from_transients_through_c_api() {
        // kestrel#131 core slice: the C ABI's shipped-config load alone
        // enables highlightedyank and leaves text/mode intact in Insert,
        // Replace and pending-bracket states (no raw key feed needed).
        let yank_effects = |effects: &serde_json::Value| -> bool {
            effects
                .as_array()
                .is_some_and(|a| a.iter().any(|e| e["kind"] == "yank_highlight"))
        };
        for (setup, expected_mode) in [("i", "insert"), ("R", "replace"), ("G[", "normal")] {
            let text = "{\n  a;\n  b;\n}";
            let text_c = CString::new(text).unwrap();
            let vim = unsafe { kestrel_vim_new(text_c.as_ptr()) };
            assert!(!vim.is_null());
            unsafe {
                let mut out = KestrelString::EMPTY;
                // Begin on a user config without `[` mappings so the
                // pending-bracket case really holds pending_bracket.
                let rc = CString::new("set number\n").unwrap();
                assert_eq!(
                    kestrel_vim_load_ideavimrc(vim, rc.as_ptr(), &mut out),
                    KestrelStatus::Ok
                );
                assert_eq!(json_of(&out), serde_json::json!([]));
                feed_json(vim, setup);
                assert_eq!(status_json(vim)["mode"], expected_mode);

                assert_eq!(
                    kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
                    KestrelStatus::Ok
                );
                assert_eq!(json_of(&out), serde_json::json!([]));
                assert_eq!(text_of(vim), text, "{expected_mode}: text intact");
                assert_eq!(
                    status_json(vim)["mode"],
                    expected_mode,
                    "{expected_mode}: mode intact"
                );
                if setup == "G[" {
                    // Pending `[` survived the shipped config load and
                    // completes `[[` to the first line.
                    feed_json(vim, "[");
                    assert_eq!(status_json(vim)["cursor"], 0);
                    assert_eq!(text_of(vim), text);
                }

                // No raw `:set highlightedyank<CR>` feed: a yank after
                // returning to Normal already flashes.
                feed_json(vim, "<Esc>");
                assert_eq!(status_json(vim)["mode"], "normal");
                assert!(
                    yank_effects(&feed_json(vim, "yiw")),
                    "{expected_mode}: shipped load enabled highlightedyank"
                );
                assert_eq!(text_of(vim), text);
                assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
            }
        }
    }

    #[test]
    fn custom_ideavimrc_diagnostics_and_error_paths() {
        let vim = unsafe { kestrel_vim_new(c"x".as_ptr()) };
        unsafe {
            let mut out = KestrelString::EMPTY;
            let rc = CString::new("set number\nnonsense line here\n").unwrap();
            assert_eq!(
                kestrel_vim_load_ideavimrc(vim, rc.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let diagnostics = json_of(&out);
            assert!(
                !diagnostics.as_array().unwrap().is_empty(),
                "bad line must diagnose: {diagnostics}"
            );
            assert_eq!(diagnostics[0]["line"], 2);

            // Null handle / null out / bad register names.
            let sentinel = KestrelString {
                ptr: b"stale!".as_ptr().cast(),
                len: 99,
            };
            let mut stale = sentinel;
            assert_eq!(
                kestrel_vim_feed(std::ptr::null_mut(), c"x".as_ptr(), &mut stale),
                KestrelStatus::NullHandle
            );
            assert!(stale.ptr.is_null() && stale.len == 0);
            assert_eq!(
                kestrel_vim_feed(vim, std::ptr::null(), &mut stale),
                KestrelStatus::NullString
            );
            assert!(stale.ptr.is_null() && stale.len == 0);
            assert_eq!(
                kestrel_vim_feed(vim, c"x".as_ptr(), std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            let ab = CString::new("ab").unwrap();
            assert_eq!(
                kestrel_vim_register(vim, ab.as_ptr(), &mut stale),
                KestrelStatus::InvalidArgument
            );
            let bang = CString::new("!").unwrap();
            assert_eq!(
                kestrel_vim_register(vim, bang.as_ptr(), &mut stale),
                KestrelStatus::InvalidArgument
            );
            let bad_answers = CString::new("maybe").unwrap();
            assert_eq!(
                kestrel_vim_queue_confirmations(vim, bad_answers.as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
            assert_eq!(kestrel_vim_close(std::ptr::null_mut()), KestrelStatus::Ok);
        }
    }

    #[test]
    fn easymotion_config_plugs_resolve_and_unsupported_reports() {
        let vim = unsafe { kestrel_vim_new(c"hello world hello".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            // The IdeaVim README shape (#460): `set easymotion` plus
            // `<Plug>(easymotion-…)` mappings load with no E518 and
            // no tokenise diagnostic.
            let mut out = KestrelString::EMPTY;
            let rc = CString::new(
                "set easymotion\nlet mapleader = \" \"\n\
                 map <leader>f <Plug>(easymotion-s)\n\
                 map <leader>e <Plug>(easymotion-f)\n\
                 nmap <leader>w <Plug>(easymotion-w)\n",
            )
            .unwrap();
            assert_eq!(
                kestrel_vim_load_ideavimrc(vim, rc.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), serde_json::json!([]));
            assert_eq!(
                status_json(vim)["easymotion_enabled"],
                serde_json::json!(true)
            );

            // (easymotion-s) = two-char sneak jump; (easymotion-f) =
            // one-char forward find. Neither emits effects. With
            // `set easymotion` both offer labels (#473): the target
            // feed pends, the label feed lands.
            assert_eq!(feed_json(vim, " flo"), serde_json::json!([]));
            assert_eq!(
                status_json(vim)["easymotion_labels"],
                serde_json::json!([
                    {"label": "a", "offset": 3},
                    {"label": "s", "offset": 15},
                ])
            );
            assert_eq!(feed_json(vim, "a"), serde_json::json!([]));
            assert_eq!(status_json(vim)["cursor"], 3);
            assert_eq!(feed_json(vim, " el"), serde_json::json!([]));
            assert_eq!(feed_json(vim, "a"), serde_json::json!([]));
            assert_eq!(status_json(vim)["cursor"], 9);

            // Other easymotion plugs say so instead of silence.
            let effects = feed_json(vim, " w");
            assert_eq!(effects.as_array().unwrap().len(), 1);
            let text = effects[0]["text"].as_str().unwrap_or("");
            assert!(
                text.contains("Unsupported <Plug> mapping: <Plug>(easymotion-w)"),
                "{effects}"
            );
            assert_eq!(effects[0]["kind"], "message");

            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    struct TestClipboard {
        stored: String,
        gets: usize,
        sets: usize,
    }

    unsafe extern "C" fn clip_get(data: *mut c_void, out: *mut KestrelString) -> i32 {
        let clip = unsafe { &mut *(data as *mut TestClipboard) };
        clip.gets += 1;
        if clip.stored.is_empty() {
            0
        } else {
            let status = unsafe {
                crate::kestrel_string_clone(clip.stored.as_ptr(), clip.stored.len(), out)
            };
            (status == KestrelStatus::Ok) as i32
        }
    }

    unsafe extern "C" fn clip_set(
        data: *mut c_void,
        text: *const c_char,
        _kind: i32,
        _width: usize,
    ) {
        let clip = unsafe { &mut *(data as *mut TestClipboard) };
        clip.sets += 1;
        clip.stored = unsafe { std::ffi::CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
    }

    #[test]
    fn clipboard_callbacks_bridge_unnamedplus() {
        let vim = unsafe { kestrel_vim_new(c"hello world".as_ptr()) };
        let mut clip = TestClipboard {
            stored: String::new(),
            gets: 0,
            sets: 0,
        };
        unsafe {
            // Shipped config enables clipboard=unnamedplus.
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_vim_load_shipped_ideavimrc(vim, &mut out),
                KestrelStatus::Ok
            );
            let _ = take_string(&out);
            assert_eq!(
                kestrel_vim_set_clipboard_callbacks(
                    vim,
                    Some(clip_get),
                    &mut clip as *mut TestClipboard as *mut c_void,
                    Some(clip_set),
                    &mut clip as *mut TestClipboard as *mut c_void,
                ),
                KestrelStatus::Ok
            );
            // Yank mirrors to the (test) pasteboard.
            feed_json(vim, "yiw");
            assert_eq!(clip.stored, "hello");
            assert!(clip.sets >= 1);
            // External pasteboard content wins unnamed reads: seed a
            // new value, then read the unnamed register back.
            clip.stored = "seeded".to_string();
            let unnamed = CString::new("\"").unwrap();
            assert_eq!(
                kestrel_vim_register(vim, unnamed.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out)["text"], "seeded");
            assert!(clip.gets >= 1);
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn easymotion_begin_labels_status_and_resolution() {
        // #473: begin writes the offered labels, the status JSON
        // carries the same labels (and the overlay flag), and the
        // label keypress resolves through the normal feed path.
        let vim = unsafe { kestrel_vim_new(c"axaxax".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Bad kind / wrong-length target: InvalidArgument, out zeroed.
            assert_eq!(
                kestrel_vim_easymotion_begin(vim, 7, c"a".as_ptr(), &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(out.len, 0);
            assert_eq!(
                kestrel_vim_easymotion_begin(vim, 0, c"a".as_ptr(), &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_vim_easymotion_begin(vim, 1, std::ptr::null(), &mut out),
                KestrelStatus::NullString
            );

            assert_eq!(
                kestrel_vim_easymotion_begin(vim, 1, c"a".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let labels = json_of(&out);
            let expected = serde_json::json!([
                {"label": "a", "offset": 2},
                {"label": "s", "offset": 4},
            ]);
            assert_eq!(labels, expected);

            let status = status_json(vim);
            assert_eq!(status["easymotion_overlay"], serde_json::json!(false));
            assert_eq!(status["easymotion_labels"], expected);

            // The dedicated labels export mirrors the status field.
            assert_eq!(
                kestrel_vim_easymotion_labels(vim, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(json_of(&out), expected);

            // Label `s` resolves through feed: cursor lands on 4.
            assert_eq!(
                kestrel_vim_feed(vim, c"s".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let _ = json_of(&out);
            let status = status_json(vim);
            assert_eq!(status["cursor"], serde_json::json!(4));
            assert_eq!(status["easymotion_labels"], serde_json::json!([]));

            // The overlay setter flips the status flag.
            assert_eq!(
                kestrel_vim_set_easymotion_overlay(vim, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                status_json(vim)["easymotion_overlay"],
                serde_json::json!(true)
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn easymotion_overlay_labels_typed_sneak_through_capi() {
        // #473: with sneak on (via ideavimrc) and the overlay opted
        // in, a typed `s{aa}` gesture offers labels in the status
        // JSON instead of landing on the first match.
        let vim = unsafe { kestrel_vim_new(c"hello hello hello".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_vim_load_ideavimrc(vim, c"set sneak\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let _ = json_of(&out);
            assert_eq!(
                kestrel_vim_set_easymotion_overlay(vim, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_vim_feed(vim, c"slo".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let _ = json_of(&out);
            let status = status_json(vim);
            assert_eq!(status["cursor"], serde_json::json!(0));
            assert_eq!(
                status["easymotion_labels"],
                serde_json::json!([
                    {"label": "a", "offset": 3},
                    {"label": "s", "offset": 9},
                    {"label": "d", "offset": 15},
                ])
            );
            assert_eq!(
                kestrel_vim_feed(vim, c"s".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let _ = json_of(&out);
            assert_eq!(status_json(vim)["cursor"], serde_json::json!(9));
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn insert_unconsumed_key_surfaces_in_effects_and_status() {
        // Issue #352, standalone surface: an unmapped Insert Ctrl
        // key comes back as an `unconsumed_key` effect (same call)
        // and in the status JSON, changes nothing, and clears on
        // the next consumed key. Insert <C-w> is engine-owned.
        let vim = unsafe { kestrel_vim_new(c"hi".as_ptr()) };
        assert!(!vim.is_null());
        unsafe {
            let effects = feed_json(vim, "i<C-x>");
            assert_eq!(
                effects,
                serde_json::json!([{"kind": "unconsumed_key", "key": "<C-X>"}])
            );
            assert_eq!(text_of(vim), "hi");
            let status = status_json(vim);
            assert_eq!(status["last_unconsumed_key"], "<C-X>");
            assert_eq!(status["mode"], "insert");

            // <C-w> at line start is consumed (no-op), typing works.
            let effects = feed_json(vim, "<C-w>z<Esc>");
            assert_eq!(effects, serde_json::json!([]));
            assert_eq!(text_of(vim), "zhi");
            assert_eq!(
                status_json(vim)["last_unconsumed_key"],
                serde_json::Value::Null
            );
            assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        }
    }

    #[test]
    fn new_accepts_null_and_rejects_invalid_utf8() {
        let empty = unsafe { kestrel_vim_new(std::ptr::null()) };
        assert!(!empty.is_null());
        assert_eq!(text_of(empty), "");
        let bad: [u8; 2] = [0xFF, 0x00];
        let null = unsafe { kestrel_vim_new(bad.as_ptr().cast()) };
        assert!(null.is_null());
        unsafe {
            assert_eq!(kestrel_vim_close(empty), KestrelStatus::Ok);
        }
    }
}
