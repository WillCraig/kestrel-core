//! Editor, frame and event-queue C ABI for the Swift shell (issue #57).
//!
//! This module is the shell-facing half of the keystroke-to-pixel path:
//! the shell opens an editor over initial text, drives it with commands
//! and IME marked text, polls one encoded frame per display pass, and
//! drains the event queue once per frame. All exports follow the crate
//! contract in [`crate`]: panic-guarded, [`KestrelStatus`] errors, and
//! core-owned `(ptr, len)` byte strings released with
//! [`kestrel_string_free`].
//!
//! # Positions cross in UTF-16
//!
//! Selection and marked-text locations are **UTF-16 code-unit offsets**
//! (what `UITextInput` uses), converted through
//! `kestrel-buffer`'s index: out-of-range offsets clamp to the document
//! and an offset between the halves of a surrogate pair snaps down to
//! the owning char. Internally the editor keeps char offsets.
//!
//! # Frame blobs
//!
//! [`kestrel_frame`] returns the `KDL1` display-list blob defined by
//! `kestrel-render`'s encode module (the format `ARCHITECTURE.md`
//! summarises): a 24-byte header, damage rects, then tagged primitives
//! the shell walks with unaligned loads. The blob is a core-owned byte
//! string — valid UTF-8 is *not* guaranteed (it is binary) — freed with
//! [`kestrel_string_free`].
//!
//! # Events
//!
//! [`kestrel_editor_next_event`] pops one [`KestrelEvent`] FIFO, or
//! returns [`KestrelStatus::NoEvent`] when the queue is empty. An event
//! whose command changed the buffer ([`KestrelEventKind::BufferChanged`])
//! is queued by the editor itself; diagnostics are produced by
//! `push_diagnostic` (LSP publishes) and `push_problems` (task
//! problem-matcher hits, issue #206), task output by
//! `push_task_output` / `push_response` / `push_run_summary`, and git
//! status by `push_git_status` once that layer lands. The queue
//! is capped at [`MAX_PENDING_EVENTS`]; past the cap the oldest event is
//! dropped so a shell that stops polling cannot grow memory without
//! bound. Every event's `message` is core-owned (possibly empty) and
//! must be released exactly once with [`kestrel_string_free`] after
//! consumption; queued-but-unconsumed messages are freed by
//! [`kestrel_editor_close`].
//!
//! # Vim mode
//!
//! [`kestrel_editor_set_vim_enabled`] attaches the `kestrel-vim`
//! bridge (issue #205) to the editor; while enabled,
//! [`kestrel_editor_vim_feed`] applies notation sequences (`"dw"`,
//! `"ciwbye<Esc>"`, `"."`) onto the editor as one undo transaction
//! per feed (insert-mode typing fed key by key groups like typed
//! input), queues a buffer-changed event when the text changed, and
//! [`kestrel_editor_vim_mode`] reports the engine mode for the status line.
//! The latest feed's effects (command ids, messages, ex file
//! effects) are drained with [`kestrel_editor_vim_effects`] (#306).
//! Enabling Vim loads the shipped `.ideavimrc` (issue #304);
//! [`kestrel_editor_vim_load_ideavimrc`] replaces it with the shell's
//! own config text, and [`kestrel_editor_vim_load_shipped_ideavimrc`]
//! reloads the shipped default.
//! [`kestrel_editor_vim_feed_at`] / [`kestrel_editor_vim_poll_at`] carry
//! the shell's monotonic clock for `timeoutlen` expiry, and
//! [`kestrel_editor_set_filename`] names the file (issue #662;
//! the Vim export [`kestrel_editor_vim_set_filename`] shares the
//! same editor-owned store) and supplies the commentstring
//! derivation input (issue #307), and the viewport setters
//! [`kestrel_editor_vim_set_page_lines`] /
//! [`kestrel_editor_vim_set_viewport_top`] /
//! [`kestrel_editor_vim_set_wrap_width`] /
//! [`kestrel_editor_vim_set_shiftwidth`] /
//! [`kestrel_editor_vim_set_commentstring`] supply page size,
//! wrap width, indent width and an explicit commentstring (#348), and
//! [`kestrel_editor_vim_set_clipboard_callbacks`] bridges
//! `clipboard=unnamedplus` to the shell pasteboard (#350).
//! Cursor/visual selections are readable through the ordinary
//! selection exports. While Vim is enabled, undo goes through Vim
//! (`u`) — including [`KestrelCommand::Undo`] / `Redo` via
//! `kestrel_editor_handle_command` in Normal mode, which route to
//! the bridge as `u` / `<C-r>` so the Vim undo/redo stacks are never
//! discarded by an editor-tree undo + reseed (issue #467); in
//! Insert/Replace/Visual/Select modes those commands use the editor
//! undo tree instead (issue #501). See `kestrel-vim::bridge` for
//! the reconciliation rules.
//!
//! # Files (bytes, issue #342)
//!
//! [`kestrel_editor_open_bytes`] loads raw file bytes through
//! `Buffer::load` (BOM stripped and remembered, UTF-16 LE/BE
//! detected, CRLF/mixed endings preserved, invalid bytes replaced);
//! [`kestrel_editor_save_bytes`] returns `Buffer::to_bytes` — the
//! original encoding and BOM — for save/save-as; and
//! [`kestrel_editor_replace_bytes`] reseeds an open editor after an
//! external edit changed the file on disk (selections clamped, undo
//! reset, `BufferChanged` iff the text changed). Prefer these over
//! the C-string [`kestrel_editor_open`] for file contents: a C string
//! truncates at the first interior NUL and cannot represent a BOM
//! apart from the text.
//!
//! # Dirty tracking + external changes (issue #450)
//!
//! [`kestrel_editor_is_dirty`] reports whether the buffer differs
//! from the saved state (edits dirty it; saving, undo-to-saved and
//! reseed clean it), [`kestrel_editor_mark_saved`] records the saved
//! state after the shell writes [`kestrel_editor_save_bytes`] output
//! itself, and [`kestrel_editor_check_external`] classifies the
//! on-disk bytes against both (null `disk_bytes` = file deleted) so
//! the shell can reload safely, save plainly, or prompt on conflict.
//! Comparison is over serialized bytes — encoding/BOM agnostic.
//!
//! # Atomic save + load info (issue #452)
//!
//! [`kestrel_editor_save_to_path`] writes `Buffer::to_bytes` through
//! `LocalFs::write_atomic` (temp + fsync + rename, permissions
//! preserved) and marks the editor saved, so a crash cannot tear the
//! user's file the way a shell-side non-atomic write could; failures
//! report [`KestrelStatus::IoError`] and leave the dirty state alone.
//! [`kestrel_editor_save_to_path_guarded`] adds an external-change
//! guard for regular saves (issue #510): it re-reads the target and
//! refuses (`IoError`, nothing written) when the disk moved since
//! the editor's saved fingerprint to content the buffer does not
//! have, closing the check-then-save clobber window a shell-side
//! [`kestrel_editor_check_external`] poll cannot.
//! [`kestrel_editor_load_info`] exports the load metadata as JSON
//! (encoding, BOM, replacement count, low-confidence flag, line
//! endings, source size, large-file flag) so the shell can warn
//! before a save bakes in lossy decoding.
//!
//! # Syntax highlighting (issue #329)
//!
//! [`kestrel_editor_set_language`] installs tree-sitter highlighting
//! for the document's language (by name, extension, or path — Java
//! first, then every other grammar in the builtin registry): the
//! core keeps an incremental parse session: the first
//! [`kestrel_frame`] after install parses once and colours that
//! frame's viewport (plus a margin), further edits reparse
//! incrementally on a background job (issue #411) — frames never
//! wait for the reparse and meanwhile serve the last installed
//! spans with the edited region invalidated — and scrolls
//! re-highlight the new viewport from the cached tree (issue
//! #407), so no keystroke pays a whole-document highlight or any
//! reparse at all.
//! [`kestrel_editor_set_highlights`] is the manual counterpart: the
//! shell installs precomputed byte-range spans with packed
//! `0xRRGGBBAA` colours (empty/reversed/stale spans are dropped in
//! core), which replaces language highlighting until the next
//! [`kestrel_editor_set_language`] call. That export also clears to
//! plain text (issue #469) for an explicit no-language designator
//! (`""`, `"none"`, `"text"`, …) or a path/dotted file designator
//! with no grammar such as `"inputs/day15.txt"`, so the shell can
//! call it unconditionally on open-file; bare unknown names still
//! report `InvalidArgument` with prior highlights untouched.
//!
//! # Find and replace in-file (issue #468)
//!
//! [`kestrel_editor_find_next`] / [`kestrel_editor_find_prev`] search
//! from the primary selection and move it onto the match, reporting
//! the match as a UTF-16 range; [`kestrel_editor_find_count`] counts
//! matches without moving anything; [`kestrel_editor_replace_next`]
//! and [`kestrel_editor_replace_all`] replace through the editor's
//! own transaction recording, so a replace is one undo step (undo
//! restores the pre-replace text and selections) and queues a
//! buffer-changed event exactly when the text changed.
//! [`KestrelFindOptions`] carries the case / whole-word / regex
//! flags (nonzero is true); with regex on, replacement text expands
//! captures (`$1`, `${name}`, `$$`). An empty pattern or a regex
//! that does not compile reports
//! [`KestrelStatus::InvalidPattern`] and changes nothing. These
//! exports work whether or not Vim mode is enabled; with Vim on,
//! the next feed reconciles the bridge from the editor (see the
//! Vim section above), so the shell may drive either search.
//!
//! # Example
//!
//! ```
//! use kestrel_capi::editor::*;
//! use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
//! use std::ffi::CString;
//!
//! unsafe {
//!     let initial = CString::new("hi").unwrap();
//!     let ed = kestrel_editor_open(initial.as_ptr());
//!     assert!(!ed.is_null());
//!     assert_eq!(kestrel_editor_insert_text(ed, c"!".as_ptr()), KestrelStatus::Ok);
//!
//!     let mut blob = KestrelString::EMPTY;
//!     assert_eq!(kestrel_frame(ed, 0, 1, 400.0, &mut blob), KestrelStatus::Ok);
//!     assert!(blob.len > 24, "KDL1 header at minimum");
//!     assert_eq!(kestrel_string_free(&blob), KestrelStatus::Ok);
//!
//!     let mut ev: KestrelEvent = unsafe { std::mem::zeroed() };
//!     assert_eq!(kestrel_editor_next_event(ed, &mut ev), KestrelStatus::Ok);
//!     assert_eq!(ev.kind, KestrelEventKind::BufferChanged);
//!     assert_eq!(kestrel_string_free(&ev.message), KestrelStatus::Ok);
//!     assert_eq!(kestrel_editor_next_event(ed, &mut ev), KestrelStatus::NoEvent);
//!     assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
//! }
//! ```

use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr, OsString};
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kestrel_buffer::{Buffer, Encoding, LineEnding, Point};
use kestrel_editor::movement::{Motion, WordKind};
use kestrel_editor::{
    Editor, EditorCommand, ExternalChange, FindError, FindOptions, FoldAction, FrameInfo,
    HighlightSpan as EditorHighlightSpan, SavedFingerprint, Selection, SelectionSet, Viewport,
};
use kestrel_project::fs::{block_on, Fs, FsErrorKind, LocalFs};
use kestrel_remote_proto::{Response, Stream};
use kestrel_syntax::indent::IndentOptions;
use kestrel_syntax::{
    ByteEdit, CancellationToken, CommitOutcome, Folder, IncrementalSession, Language,
    LanguageRegistry, Parser, ReparseJob, ReparseResult,
};
use kestrel_tasks::problems::{MatcherKind, Problem, Severity as ProblemSeverity};
use kestrel_tasks::RunSummary;
use kestrel_theme::Theme;
use kestrel_vim::bridge::VimBridge;
use kestrel_vim::easymotion::{valid_target, EasymotionKind};
use kestrel_vim::state::VimEffect;
use kestrel_vim::Mode;

use crate::{
    guard, guard_status, json_out, owned_string, required_string, string_free_impl, text_checked,
    KestrelStatus, KestrelString,
};

/// Maximum queued events; pushing past the cap drops the oldest event.
pub const MAX_PENDING_EVENTS: usize = 1024;

/// Opaque editor handle. Created by [`kestrel_editor_open`], released by
/// [`kestrel_editor_close`]; never construct or inspect one directly.
///
/// An editor is foreground-thread state (see ARCHITECTURE.md): call its
/// exports from the thread that created it, and never hold one across
/// calls on another handle.
pub struct KestrelEditor {
    inner: EditorState,
}

/// A background reparse job in flight off the frame thread
/// (issue #411): the worker thread owns its job's tree/source
/// clones, and dropping this struct (editor close, reseed,
/// language/manual switch) cancels the token so a still-running
/// parse aborts at its next progress poll instead of leaking.
struct SyntaxInflight {
    // `Option` so the poll path can take the handle out for
    // joining without moving out of a `Drop` type.
    handle: Option<std::thread::JoinHandle<Option<ReparseResult>>>,
    token: CancellationToken,
}

impl Drop for SyntaxInflight {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

struct EditorState {
    editor: Editor,
    events: VecDeque<KestrelEvent>,
    /// Live Vim bridge when Vim mode is enabled (issue #205).
    vim: Option<VimBridge>,
    /// Buffer filename supplied by the shell
    /// ([`kestrel_editor_set_filename`], issue #662), independent of
    /// the Vim bridge: it survives Vim off/on toggles, seeds the
    /// bridge when Vim is enabled, and is what
    /// [`kestrel_editor_push_problems_json`] measures problem
    /// columns against. `None` until the shell names the file.
    filename: Option<String>,
    /// Effects of the most recent Vim feed, awaiting drain via
    /// `kestrel_editor_vim_effects` (#306).
    vim_effects: Vec<VimEffect>,
    /// Char range of the current IME composition, if any.
    marked: Option<Range<usize>>,
    /// Reused encode buffer for [`kestrel_frame`]; the blob handed out
    /// is a copy, so it survives later frames.
    frame_blob: Vec<u8>,
    /// Language installed by [`kestrel_editor_set_language`]
    /// (issue #329). `None` in manual mode
    /// ([`kestrel_editor_set_highlights`]) or before any install.
    syntax_language: Option<Language>,
    /// Incremental parse/highlight session + parser for the installed
    /// language (issue #407): the cached tree makes per-edit refreshes
    /// incremental reparses and scrolling a viewport-only highlight,
    /// instead of a whole-document parse + `highlight_all` per frame.
    /// Dropped on reseed/manual install; recreated lazily by refresh.
    syntax_session: Option<IncrementalSession>,
    syntax_parser: Option<Parser>,
    /// Source bytes the session tree was last synced to (the diff base
    /// for the next incremental edit), and the buffer version at that
    /// sync. Both `None` until the first successful refresh.
    syntax_source: Option<Arc<[u8]>>,
    syntax_version: Option<u64>,
    /// Logical lines the currently installed spans cover (the last
    /// refreshed viewport ± margin, issue #407).
    syntax_covered_lines: Range<usize>,
    /// Background reparse currently running off the frame thread,
    /// and the latest issued job waiting behind it (coalescing:
    /// a newer issue replaces the stash, issue #411).
    syntax_inflight: Option<SyntaxInflight>,
    syntax_stashed: Option<ReparseJob>,
    /// Source/version of the newest edit issued into the session
    /// (the diff base for the next `apply_edit`); `None` mirrors
    /// the committed `syntax_source`/`syntax_version`.
    syntax_head_source: Option<Arc<[u8]>>,
    syntax_head_version: Option<u64>,
    /// Buffer version whose coordinates the session highlight
    /// cache currently holds (set when spans are served straight
    /// after an `apply_edit` invalidated/shifted the cache,
    /// cleared by any commit); serving cache spans is only sound
    /// while it matches the buffer version.
    syntax_cache_version: Option<u64>,
    /// Buffer text changed since `syntax_language` highlights were
    /// computed (or they never were); the next frame refreshes them.
    highlights_dirty: bool,
    /// Programmatic fold ranges are installed (docs/vim-folds.md §2.2):
    /// syntax fold refreshes are a no-op while true so manual ranges
    /// survive edits until a grammar language is installed, a manual
    /// clear (slice 9's `set_fold_ranges` with count 0), or reseed.
    manual_folds: bool,
    /// Compiled fold query cached per installed language; reset on
    /// language changes and reseed.
    syntax_folder: Option<Folder>,
    /// Fold ranges need a refresh from the committed syntax tree.
    folds_dirty: bool,
    /// Committed syntax-tree buffer version the installed fold ranges
    /// describe (`None` before the first install/reset).
    folds_version: Option<u64>,
    /// Fingerprint of the buffer at the last
    /// [`kestrel_editor_save_bytes`] capture (issue #642). The shell
    /// writes those bytes asynchronously and then calls
    /// [`kestrel_editor_mark_saved`]; the mark only adopts the live
    /// buffer as saved while it still matches this capture, so an
    /// edit landing between capture and mark is never falsely
    /// clean. Cleared when a mark adopts and after a successful
    /// `save_to_path`; `None` until the first capture. Deliberately
    /// NOT cleared on reseed (issue #723): adoption is content-keyed,
    /// so a stale mark after a reseed either matches the captured
    /// bytes the shell wrote or stays dirty — clearing it would let
    /// that stale mark adopt a post-reseed edit unconditionally.
    pending_save: Option<SavedFingerprint>,
}

impl Drop for EditorState {
    fn drop(&mut self) {
        // Queued events own their message/path allocations; the shell
        // never saw them, so releasing them is our job.
        for event in &self.events {
            let _ = string_free_impl(&event.message);
            let _ = string_free_impl(&event.path);
        }
    }
}

/// One editor command crossing the C boundary.
///
/// Discriminants are stable ABI (append-only, like [`KestrelStatus`]).
/// [`kestrel_editor_handle_command`] takes the discriminant as an `i32`
/// so an unknown code from a newer shell is reported as
/// [`KestrelStatus::InvalidArgument`] instead of being undefined
/// behaviour; use [`KestrelCommand::as_i32`] / [`KestrelCommand::from_i32`]
/// to convert.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelCommand {
    /// Replace every selection with the text argument (typing / IME commit).
    InsertText = 0,
    /// Paste the text argument at every selection.
    Paste = 1,
    /// Delete each selection, or the grapheme before the cursor.
    Backspace = 2,
    /// Delete each selection, or the grapheme after the cursor.
    DeleteForward = 3,
    /// Insert a newline plus current indentation at every selection.
    InsertNewline = 4,
    /// Undo one transaction (a typing burst counts as one).
    Undo = 5,
    /// Redo the most recently undone transaction.
    Redo = 6,
    /// Move one grapheme cluster left.
    MoveLeft = 7,
    /// Move one grapheme cluster right.
    MoveRight = 8,
    /// Move one line up, preserving the goal column.
    MoveUp = 9,
    /// Move one line down, preserving the goal column.
    MoveDown = 10,
    /// Move to the start of the next word.
    MoveWordForward = 11,
    /// Move to the start of the previous (or current) word.
    MoveWordBackward = 12,
    /// Move to column 0 of the current line.
    MoveLineStart = 13,
    /// Move to the end of the current line's content.
    MoveLineEnd = 14,
    /// Move to the start of the document.
    MoveDocumentStart = 15,
    /// Move to the end of the document.
    MoveDocumentEnd = 16,
}

impl KestrelCommand {
    /// All variants, in discriminant order.
    pub const ALL: [Self; 17] = [
        Self::InsertText,
        Self::Paste,
        Self::Backspace,
        Self::DeleteForward,
        Self::InsertNewline,
        Self::Undo,
        Self::Redo,
        Self::MoveLeft,
        Self::MoveRight,
        Self::MoveUp,
        Self::MoveDown,
        Self::MoveWordForward,
        Self::MoveWordBackward,
        Self::MoveLineStart,
        Self::MoveLineEnd,
        Self::MoveDocumentStart,
        Self::MoveDocumentEnd,
    ];

    /// The stable integer code crossing the C boundary.
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Maps an integer code back to a command, or `None` for unknown
    /// codes (e.g. from a newer shell than the core was built against).
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::InsertText,
            1 => Self::Paste,
            2 => Self::Backspace,
            3 => Self::DeleteForward,
            4 => Self::InsertNewline,
            5 => Self::Undo,
            6 => Self::Redo,
            7 => Self::MoveLeft,
            8 => Self::MoveRight,
            9 => Self::MoveUp,
            10 => Self::MoveDown,
            11 => Self::MoveWordForward,
            12 => Self::MoveWordBackward,
            13 => Self::MoveLineStart,
            14 => Self::MoveLineEnd,
            15 => Self::MoveDocumentStart,
            16 => Self::MoveDocumentEnd,
            _ => return None,
        })
    }

    /// Whether this command consumes the text argument of
    /// [`kestrel_editor_handle_command`].
    fn needs_text(self) -> bool {
        match self {
            Self::InsertText | Self::Paste => true,
            Self::Backspace
            | Self::DeleteForward
            | Self::InsertNewline
            | Self::Undo
            | Self::Redo
            | Self::MoveLeft
            | Self::MoveRight
            | Self::MoveUp
            | Self::MoveDown
            | Self::MoveWordForward
            | Self::MoveWordBackward
            | Self::MoveLineStart
            | Self::MoveLineEnd
            | Self::MoveDocumentStart
            | Self::MoveDocumentEnd => false,
        }
    }

    fn to_editor_command(self, text: String) -> EditorCommand {
        match self {
            Self::InsertText => EditorCommand::InsertText(text),
            Self::Paste => EditorCommand::Paste(text),
            Self::Backspace => EditorCommand::Backspace,
            Self::DeleteForward => EditorCommand::DeleteForward,
            Self::InsertNewline => EditorCommand::InsertNewline,
            Self::Undo => EditorCommand::Undo,
            Self::Redo => EditorCommand::Redo,
            Self::MoveLeft => EditorCommand::Move(Motion::GraphemeLeft),
            Self::MoveRight => EditorCommand::Move(Motion::GraphemeRight),
            Self::MoveUp => EditorCommand::Move(Motion::Up),
            Self::MoveDown => EditorCommand::Move(Motion::Down),
            Self::MoveWordForward => EditorCommand::Move(Motion::WordForward(WordKind::Word)),
            Self::MoveWordBackward => EditorCommand::Move(Motion::WordBackward(WordKind::Word)),
            Self::MoveLineStart => EditorCommand::Move(Motion::LineStart),
            Self::MoveLineEnd => EditorCommand::Move(Motion::LineEnd),
            Self::MoveDocumentStart => EditorCommand::Move(Motion::DocumentStart),
            Self::MoveDocumentEnd => EditorCommand::Move(Motion::DocumentEnd),
        }
    }
}

/// How the file on disk relates to the editor's saved state and live
/// buffer (issue #450), written by [`kestrel_editor_check_external`].
/// Discriminants are stable ABI (append-only, like [`KestrelStatus`]).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelExternalChange {
    /// Disk bytes and buffer agree with the saved state (or both
    /// changed independently to identical content): nothing to do.
    Unchanged = 0,
    /// Only the disk changed since the save: reloading is safe.
    ExternalOnly = 1,
    /// Only the buffer changed since the save: a plain save suffices.
    LocalOnly = 2,
    /// Both sides changed to different contents: prompt the user.
    Conflict = 3,
    /// The file no longer exists on disk.
    Deleted = 4,
}

impl KestrelExternalChange {
    /// All variants, in discriminant order.
    pub const ALL: [Self; 5] = [
        Self::Unchanged,
        Self::ExternalOnly,
        Self::LocalOnly,
        Self::Conflict,
        Self::Deleted,
    ];

    /// The stable integer code crossing the C boundary.
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Maps an integer code back to a change kind, or `None` for
    /// unknown codes (e.g. from a newer shell than the core).
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::Unchanged,
            1 => Self::ExternalOnly,
            2 => Self::LocalOnly,
            3 => Self::Conflict,
            4 => Self::Deleted,
            _ => return None,
        })
    }

    /// The core classification this ABI code mirrors.
    fn from_core(change: ExternalChange) -> Self {
        match change {
            ExternalChange::Unchanged => Self::Unchanged,
            ExternalChange::ExternalOnly => Self::ExternalOnly,
            ExternalChange::LocalOnly => Self::LocalOnly,
            ExternalChange::Conflict => Self::Conflict,
            ExternalChange::Deleted => Self::Deleted,
        }
    }
}

/// Kinds of [`KestrelEvent`]. Discriminants are stable ABI (append-only).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KestrelEventKind {
    /// The command just applied changed the buffer text. `line` /
    /// `column_utf16` locate the primary cursor after the change;
    /// `message` is empty.
    BufferChanged = 0,
    /// A diagnostic (`value` = severity: 1 error, 2 warning, 3 info,
    /// 4 hint). `line` is zero-based, `column_utf16` a UTF-16 column,
    /// `message` the diagnostic text, `path` the resolved
    /// workspace-relative file (empty when location-less).
    Diagnostic = 1,
    /// Streamed task output. `value` = stream (0 stdout, 1 stderr,
    /// 2 exit notification); `code` carries the exit code when
    /// `value == 2`, else 0. `message` is the output chunk (or empty
    /// for an exit notification).
    TaskOutput = 2,
    /// Git working-tree status for one path. `value` = status
    /// (0 unchanged, 1 added, 2 modified, 3 deleted); `message` is the
    /// path.
    GitStatus = 3,
}

impl KestrelEventKind {
    /// All variants, in discriminant order.
    pub const ALL: [Self; 4] = [
        Self::BufferChanged,
        Self::Diagnostic,
        Self::TaskOutput,
        Self::GitStatus,
    ];

    /// The stable integer code crossing the C boundary.
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Maps an integer code back to a kind, or `None` for unknown codes.
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::BufferChanged,
            1 => Self::Diagnostic,
            2 => Self::TaskOutput,
            3 => Self::GitStatus,
            _ => return None,
        })
    }
}

/// One queued event, handed out by [`kestrel_editor_next_event`].
///
/// Ownership of `message`'s and `path`'s bytes passes to the caller,
/// who must release each exactly once with [`kestrel_string_free`]
/// (an empty string is a freeable no-op). All other fields are plain
/// values. After any error return from `kestrel_editor_next_event`
/// the out-struct holds the zeroed event and owns nothing.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KestrelEvent {
    /// What happened; see [`KestrelEventKind`] for per-kind fields.
    pub kind: KestrelEventKind,
    /// Per-kind small integer (diagnostic severity, task stream, or
    /// git status code); see [`KestrelEventKind`].
    pub value: u32,
    /// Per-kind signed integer (task exit code); 0 when unused.
    pub code: i32,
    /// Zero-based buffer line for diagnostics and buffer changes.
    pub line: usize,
    /// UTF-16 column within `line`.
    pub column_utf16: usize,
    /// Core-owned message bytes (not NUL-terminated); release with
    /// [`kestrel_string_free`] exactly once.
    pub message: KestrelString,
    /// Core-owned workspace-relative file path for located
    /// diagnostics (`/`-separated, resolved by
    /// [`EditorState::push_problems`]); empty for every other kind
    /// and for location-less problems. Release exactly like
    /// `message`. Appended in issue #206 (pre-release ABI).
    pub path: KestrelString,
}

impl KestrelEvent {
    /// The zeroed event: `BufferChanged` kind, all fields 0, empty
    /// message/path. Safe to pass to [`kestrel_string_free`] via its
    /// message/path. Private on purpose: a public const makes
    /// cbindgen emit a broken `KestrelEvent_EMPTY` macro in the header.
    const EMPTY: Self = Self {
        kind: KestrelEventKind::BufferChanged,
        value: 0,
        code: 0,
        line: 0,
        column_utf16: 0,
        message: KestrelString::EMPTY,
        path: KestrelString::EMPTY,
    };
}

/// One manual highlight span for [`kestrel_editor_set_highlights`]
/// (issue #329): a byte range in the buffer text plus a packed
/// `0xRRGGBBAA` colour. Byte ranges are converted to buffer char
/// offsets in core (mirroring `Editor::set_syntax_highlights`);
/// empty, reversed, and stale (past-end) spans are dropped.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KestrelHighlightSpan {
    /// Inclusive start byte offset in the buffer text.
    pub start_byte: usize,
    /// Exclusive end byte offset in the buffer text.
    pub end_byte: usize,
    /// Fill colour packed `0xRRGGBBAA`.
    pub rgba: u32,
}

/// Options for the in-file find/replace exports (issue #468),
/// mirroring `kestrel_editor::FindOptions`. Every flag is an `i32`
/// where nonzero means true and zero means false (the C `bool`
/// convention would also work; `i32` matches the other flag
/// parameters in this ABI, e.g. `kestrel_editor_set_vim_enabled`).
/// Zero-initialising the struct therefore gives case-insensitive,
/// substring, literal search — set `case_sensitive` explicitly for
/// the usual exact-case Cmd-F default.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KestrelFindOptions {
    /// Match letter case exactly when nonzero.
    pub case_sensitive: i32,
    /// Only accept matches whose neighbouring chars are not word
    /// chars (alphanumeric or `_`), or that touch a buffer edge.
    pub whole_word: i32,
    /// Treat the pattern as a regular expression when nonzero, as a
    /// literal string when zero. For regexes, replacement text
    /// expands captures (`$1`, `${name}`, `$$`).
    pub regex: i32,
}

// ---------------------------------------------------------------------------
// Inner state helpers (crate-side producers + command application).
// ---------------------------------------------------------------------------

// Producer methods below are the crate-side wiring surface for the
// LSP/task layers in this crate (issue #206); in the rlib build they
// have no production caller yet, so dead_code is allowed — tests
// exercise them through the C ABI event queue.
#[allow(dead_code)]
impl EditorState {
    fn push_event(&mut self, event: KestrelEvent) {
        if self.events.len() >= MAX_PENDING_EVENTS {
            let dropped = self.events.pop_front().expect("full queue is non-empty");
            let _ = string_free_impl(&dropped.message);
            let _ = string_free_impl(&dropped.path);
        }
        self.events.push_back(event);
    }

    fn push_buffer_changed(&mut self) {
        let head = self
            .editor
            .selections()
            .as_slice()
            .first()
            .map_or(0, |s| s.head);
        let point = self.editor.buffer().char_to_point(head);
        self.push_event(KestrelEvent {
            kind: KestrelEventKind::BufferChanged,
            value: 0,
            code: 0,
            line: point.line,
            column_utf16: point.col,
            message: owned_string(b""),
            path: owned_string(b""),
        });
    }

    /// Queues a diagnostic. Producer entry point for the LSP layer
    /// in this crate; `severity` uses the
    /// [`KestrelEventKind::Diagnostic`] numbering (1 error, 2
    /// warning, 3 info, 4 hint) and `line`/`column_utf16` are
    /// already 0-based UTF-16 coordinates. Task problems should use
    /// [`push_problems`](Self::push_problems), which converts
    /// 1-based toolchain positions and fills `path`.
    pub(crate) fn push_diagnostic(
        &mut self,
        severity: u32,
        line: usize,
        column_utf16: usize,
        message: &str,
    ) {
        self.push_diagnostic_path(severity, line, column_utf16, message, "");
    }

    fn push_diagnostic_path(
        &mut self,
        severity: u32,
        line: usize,
        column_utf16: usize,
        message: &str,
        path: &str,
    ) {
        self.push_event(KestrelEvent {
            kind: KestrelEventKind::Diagnostic,
            value: severity,
            code: 0,
            line,
            column_utf16,
            message: owned_string(message.as_bytes()),
            path: owned_string(path.as_bytes()),
        });
    }

    /// Queues every problem as a [`KestrelEventKind::Diagnostic`]
    /// event (issue #206) and returns how many were queued.
    ///
    /// Conversion per problem:
    ///
    /// * severity: [`ProblemSeverity::Error`] → 1, `Warning` → 2,
    ///   `Note` → 3 (see [`problem_severity_code`]);
    /// * line: 1-based `Problem::line` → 0-based event line
    ///   (location-less problems queue at line 0). When
    ///   `buffer_for` yields the resolved file's buffer, the line
    ///   clamps into `[1, line_count]` (#722: stale problems after
    ///   the file shrank must not queue phantom lines past EOF);
    /// * column: 1-based char column → UTF-16 column. When
    ///   `buffer_for` yields the resolved file's buffer, the column
    ///   is measured against that buffer's actual line text and
    ///   clamps into `[1, line_char_len + 1]` before conversion
    ///   (#722: a column past EOL resolves to the line's UTF-16
    ///   length, never past it); otherwise it falls back to
    ///   `col - 1` (exact for ASCII, which covers the
    ///   javac/rustc/tsc shapes);
    /// * path: [`resolve_problem_path`] against `root` (workspace
    ///   root on the daemon host, `/`-separated) and `known_files`
    ///   (workspace files for bare stack-frame filenames such as
    ///   `Day01Test.java`). Unresolved files queue with an empty
    ///   path — the event is still located by line/column.
    ///
    /// `buffer_for` receives the resolved workspace-relative path
    /// and returns that file's buffer when the caller has it open.
    pub(crate) fn push_problems(
        &mut self,
        problems: &[Problem],
        root: &str,
        known_files: &[PathBuf],
        buffer_for: &dyn Fn(&str) -> Option<Buffer>,
    ) -> usize {
        let mut queued = 0;
        for problem in problems {
            let path = problem
                .file
                .as_deref()
                .and_then(|f| resolve_problem_path(f, root, known_files));
            let buffer = path.as_deref().and_then(buffer_for);
            let (line, column_utf16) = match (problem.line, buffer.as_ref()) {
                (Some(line1), Some(buffer)) => {
                    // #722: measuring against this buffer, clamp the
                    // 1-based line into `[1, line_count]` and the
                    // char column into `[1, line_char_len + 1]`
                    // before converting, so stale coordinates (line
                    // 999, a column past EOL) queue at the document
                    // end instead of past EOF/EOL.
                    let line_count = buffer.line_count().max(1);
                    let line1 = usize::try_from(line1)
                        .unwrap_or(usize::MAX)
                        .clamp(1, line_count);
                    let line0 = line1 - 1;
                    let column_utf16 = match problem.col {
                        Some(col) => {
                            let max_col = line_char_len(buffer, line0).saturating_add(1);
                            let col = u32::try_from(
                                usize::try_from(col).unwrap_or(usize::MAX).clamp(1, max_col),
                            )
                            .unwrap_or(u32::MAX);
                            char_col_to_utf16(buffer, line0, col)
                        }
                        None => 0,
                    };
                    (line0, column_utf16)
                }
                _ => {
                    let line = problem
                        .line
                        .map_or(0, |l| usize::try_from(l.saturating_sub(1)).unwrap_or(0));
                    let column_utf16 = match (problem.line, problem.col) {
                        (Some(_), Some(col)) => usize::try_from(col.saturating_sub(1)).unwrap_or(0),
                        _ => 0,
                    };
                    (line, column_utf16)
                }
            };
            self.push_diagnostic_path(
                problem_severity_code(problem.severity),
                line,
                column_utf16,
                &problem.message,
                path.as_deref().unwrap_or(""),
            );
            queued += 1;
        }
        queued
    }

    /// Queues one chunk of task output (`stream`: 0 stdout, 1 stderr,
    /// 2 exit — with the exit code in `code`).
    pub(crate) fn push_task_output(&mut self, stream: u32, code: i32, message: &str) {
        self.push_event(KestrelEvent {
            kind: KestrelEventKind::TaskOutput,
            value: stream,
            code,
            line: 0,
            column_utf16: 0,
            message: owned_string(message.as_bytes()),
            path: owned_string(b""),
        });
    }

    /// Streams one daemon [`Response`] from a task run into the
    /// event queue (issue #206): `Output` becomes a stdout (0) or
    /// stderr (1) [`KestrelEventKind::TaskOutput`] chunk, `Exit`
    /// becomes the exit notification (2, code, empty message), and
    /// `Error` becomes (2, -1, message) — -1 is the no-exit-code
    /// sentinel for runs that never started or were cancelled.
    /// Every other variant queues nothing. Returns whether an event
    /// was queued. Pair with `TaskRunner::apply` on the same frame:
    /// the runner owns capture/parsing, this queue owns surfacing.
    pub(crate) fn push_response(&mut self, resp: &Response) -> bool {
        match resp {
            Response::Output { stream, data, .. } => {
                let code = match stream {
                    Stream::Stdout => 0,
                    Stream::Stderr => 1,
                };
                self.push_task_output(code, 0, data);
                true
            }
            Response::Exit { code, .. } => {
                self.push_task_output(2, *code, "");
                true
            }
            Response::Error { message, .. } => {
                self.push_task_output(2, -1, message);
                true
            }
            _ => false,
        }
    }

    /// Queues a finished run's outcome (issue #206): first every
    /// problem in `summary` via [`push_problems`](Self::push_problems),
    /// then the terminal `TaskOutput` exit notification (2, exit
    /// code or -1 for failed runs, failure message when failed).
    /// Returns how many diagnostic events were queued.
    pub(crate) fn push_run_summary(
        &mut self,
        summary: &RunSummary,
        root: &str,
        known_files: &[PathBuf],
        buffer_for: &dyn Fn(&str) -> Option<Buffer>,
    ) -> usize {
        let queued = self.push_problems(&summary.problems, root, known_files, buffer_for);
        match &summary.outcome {
            kestrel_tasks::RunOutcome::Exited(code) => {
                self.push_task_output(2, *code, "");
            }
            kestrel_tasks::RunOutcome::Failed(_, message) => {
                self.push_task_output(2, -1, message);
            }
        }
        queued
    }

    /// Queues one path's git status (`status` uses the
    /// [`KestrelEventKind::GitStatus`] numbering).
    #[allow(dead_code)] // producer wiring lands with the git capi layer
    pub(crate) fn push_git_status(&mut self, status: u32, path: &str) {
        self.push_event(KestrelEvent {
            kind: KestrelEventKind::GitStatus,
            value: status,
            code: 0,
            line: 0,
            column_utf16: 0,
            message: owned_string(path.as_bytes()),
            path: owned_string(b""),
        });
    }
}

/// Maps a task [`ProblemSeverity`] onto the
/// [`KestrelEventKind::Diagnostic`] numbering (issue #206).
pub fn problem_severity_code(severity: ProblemSeverity) -> u32 {
    match severity {
        ProblemSeverity::Error => 1,
        ProblemSeverity::Warning => 2,
        ProblemSeverity::Note => 3,
    }
}

/// Resolves a problem's as-written `file` to a workspace-relative,
/// `/`-separated path (issue #206), mirroring the AoC shell wiring:
///
/// * absolute paths under `root` strip the prefix; absolute paths
///   elsewhere pass through unchanged;
/// * relative paths containing `/` are root-relative as written
///   (a leading `./` is dropped);
/// * bare filenames (`Day01Test.java` from a stack frame) are found
///   in `known_files` by file-name match (first match wins),
///   returned in the candidate's own form.
///
/// Returns `None` for empty input or a bare filename no known file
/// matches. `\\` separators normalize to `/` (daemon hosts are
/// Unix, but Gradle/javac output on some setups uses both).
pub fn resolve_problem_path(file: &str, root: &str, known_files: &[PathBuf]) -> Option<String> {
    let file = file.replace('\\', "/");
    if file.is_empty() {
        return None;
    }
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    if file.starts_with('/') {
        return Some(strip_root(&file, root));
    }
    if file.contains('/') {
        return Some(file.trim_start_matches("./").to_string());
    }
    known_files
        .iter()
        .find(|candidate| {
            candidate
                .file_name()
                .is_some_and(|name| name == file.as_str())
        })
        .map(|candidate| {
            let text = candidate.to_string_lossy().replace('\\', "/");
            if text.starts_with('/') {
                strip_root(&text, root)
            } else {
                text
            }
        })
}

fn strip_root(file: &str, root: &str) -> String {
    if !root.is_empty() {
        if let Some(rest) = file.strip_prefix(root) {
            if let Some(rel) = rest.strip_prefix('/') {
                return rel.to_string();
            }
        }
    }
    file.to_string()
}

/// The text of 0-based `line` of `buffer`, including its line
/// terminator when it has one. Callers guarantee
/// `line < buffer.line_count()`.
fn line_text(buffer: &Buffer, line: usize) -> String {
    let start = buffer.point_to_char(Point { line, col: 0 });
    let end = if line + 1 < buffer.line_count() {
        buffer.point_to_char(Point {
            line: line + 1,
            col: 0,
        })
    } else {
        buffer.len_chars()
    };
    buffer.slice(start..end)
}

/// Char count of `text`'s content, excluding a trailing line
/// terminator (`\n`, `\r`, or `\r\n`). A trailing terminator here
/// can only be the line's own (the slice stops at the next line's
/// start), matching `cr_lines` breaks.
fn content_char_len(text: &str) -> usize {
    text.chars()
        .count()
        .saturating_sub(usize::from(
            text.ends_with("\r\n") || text.ends_with('\n') || text.ends_with('\r'),
        ))
        .saturating_sub(usize::from(text.ends_with("\r\n")))
}

/// Char length of 0-based `line` of `buffer`, excluding its line
/// terminator; 0 for an out-of-range line.
fn line_char_len(buffer: &Buffer, line: usize) -> usize {
    if line >= buffer.line_count() {
        return 0;
    }
    content_char_len(&line_text(buffer, line))
}

/// Converts a 1-based char column on 0-based `line` of `buffer` to
/// a UTF-16 column, measuring the buffer's own line text (clamped
/// to the line). The clamp stops at the line's content end — the
/// `len + 1` caret position just before the terminator — never
/// counting the terminator itself, so an overshooting column
/// (#771: stale problems after the file shrank) resolves to this
/// line's end instead of the next line's start. Out-of-range lines
/// fall back to `col - 1` (callers that know the document, like
/// `push_problems` per #722, clamp the line before calling).
#[allow(dead_code)] // only called from the producer API above (see impl note)
fn char_col_to_utf16(buffer: &Buffer, line: usize, col1: u32) -> usize {
    let by_chars = usize::try_from(col1.saturating_sub(1)).unwrap_or(0);
    if col1 <= 1 {
        return 0;
    }
    if line >= buffer.line_count() {
        return by_chars;
    }
    let text = line_text(buffer, line);
    let content_chars = content_char_len(&text);
    text.chars()
        .take(by_chars.min(content_chars))
        .map(|c| c.len_utf16())
        .sum()
}

/// Applies one explicit command: ends any IME composition (the composed
/// text stays), runs the command, and queues a buffer-changed event
/// when the text changed.
fn apply_command(state: &mut EditorState, command: EditorCommand) -> KestrelStatus {
    state.marked = None;
    match state.editor.handle(command) {
        Ok(outcome) => {
            if outcome.buffer_changed {
                state.highlights_dirty = true;
                state.push_buffer_changed();
            }
            KestrelStatus::Ok
        }
        Err(kestrel_editor::EditError::SelectionOutOfBounds { .. }) => KestrelStatus::OutOfRange,
    }
}

/// Reads a NUL-terminated C string as bytes, or reports the null-input
/// status the exports promise.
///
/// # Safety
/// `text` must be a valid NUL-terminated string or null.
unsafe fn c_str_bytes<'a>(text: *const c_char) -> Result<&'a [u8], KestrelStatus> {
    if text.is_null() {
        return Err(KestrelStatus::NullString);
    }
    Ok(unsafe { CStr::from_ptr(text) }.to_bytes())
}

/// Validates UTF-8 text input; on error the editor is untouched.
fn utf8_text(bytes: &[u8]) -> Result<&str, KestrelStatus> {
    std::str::from_utf8(bytes).map_err(|_| KestrelStatus::InvalidUtf8)
}

// ---------------------------------------------------------------------------
// Inner implementations. Exports below are thin catch_unwind wrappers.
// ---------------------------------------------------------------------------

/// Resolves a shell-supplied language designator to a [`Language`]:
/// a path (`src/Day01.java`), a bare extension with or without the
/// leading dot (`java`, `.java`, `rs`), or a display name in any case
/// (`Java`, `C++`, `TypeScript`). Returns `None` for anything else
/// (including empty input); grammar availability is checked
/// separately by [`supported_highlight_language`].
pub(crate) fn language_from_name_or_extension(input: &str) -> Option<Language> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(language) = Language::from_path(Path::new(trimmed)) {
        return Some(language);
    }
    let key = trimmed.strip_prefix('.').unwrap_or(trimmed);
    if let Some(language) = Language::from_extension(key) {
        return Some(language);
    }
    Language::ALL
        .iter()
        .copied()
        .find(|language| language.name().eq_ignore_ascii_case(key))
}

/// The [`Language`] `input` designates when the builtin registry has a
/// grammar for it (issue #329). Languages without a grammar — Blood
/// (awaiting upstream), JSON and Markdown (no `Language` entry or
/// grammar yet) — return `None`.
pub(crate) fn supported_highlight_language(input: &str) -> Option<Language> {
    let language = language_from_name_or_extension(input)?;
    LanguageRegistry::builtin().get(language).copied()?;
    Some(language)
}

/// Whether `input` explicitly designates no language (issue #469):
/// empty/whitespace-only, or a plain-text token (`none`, `text`,
/// `plain-text` and its `plaintext`/`plain_text` spellings, `txt`),
/// case-insensitive after trimming surrounding whitespace.
fn is_no_language_designator(input: &str) -> bool {
    let trimmed = input.trim();
    trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "none" | "text" | "plain-text" | "plaintext" | "plain_text" | "txt"
        )
}

/// Whether `input` purports to name a file rather than a language:
/// it contains a path separator or a dot (`inputs/day15.txt`,
/// `data.json`, `.txt`). Such designators with no grammar clear to
/// plain text (issue #469), while bare unknown names (`bogus`,
/// `json`) stay [`KestrelStatus::InvalidArgument`].
fn is_path_or_dotted_designator(input: &str) -> bool {
    let trimmed = input.trim();
    trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('.')
}

/// Logical lines highlighted beyond each side of the viewport so
/// short scrolls do not re-highlight on every frame (issue #407).
const HIGHLIGHT_MARGIN_LINES: usize = 100;

/// Drops the cached syntax session (reseed / manual-span install):
/// the next refresh with a language installed recreates it and does
/// a clean initial parse, so no edit ever chains onto a stale tree.
fn drop_syntax_session(state: &mut EditorState) {
    // Dropping the in-flight job cancels its token (see
    // `SyntaxInflight`), so its worker aborts and exits.
    state.syntax_inflight = None;
    state.syntax_stashed = None;
    state.syntax_head_source = None;
    state.syntax_head_version = None;
    state.syntax_cache_version = None;
    state.syntax_session = None;
    state.syntax_parser = None;
    state.syntax_source = None;
    state.syntax_version = None;
    state.syntax_covered_lines = 0..0;
}

/// Outcome of polling the background reparse at the top of a frame
/// (issue #411).
enum SyntaxPoll {
    /// No job was running (or none finished yet).
    Idle,
    /// A finished job committed; the session is synced to its
    /// target version (more edits may already be issued ahead).
    Committed,
    /// The job failed or committed stale: the session was dropped
    /// and the next frame does a clean initial parse. Previous
    /// spans stay installed meanwhile.
    Failed,
}

/// Dispatches one reparse job on a fresh worker thread (its own
/// parser/highlighter, via [`ReparseJob::spawn`]). Returns `false`
/// when no definition exists for the installed language.
fn dispatch_syntax_job(state: &mut EditorState, job: ReparseJob) -> bool {
    let Some(language) = state.syntax_language else {
        return false;
    };
    let Some(definition) = LanguageRegistry::builtin().get(language).copied() else {
        return false;
    };
    let token = CancellationToken::new();
    let handle = job.spawn(definition, token.clone());
    state.syntax_inflight = Some(SyntaxInflight {
        handle: Some(handle),
        token,
    });
    true
}

/// Polls the in-flight background job without blocking (issue
/// #411): a finished result is committed (stale results drop the
/// session, exactly like a synchronous failure), and a stashed
/// coalesced job is dispatched once the worker slot frees.
fn poll_syntax_job(state: &mut EditorState) -> SyntaxPoll {
    let mut committed = false;
    let finished = state
        .syntax_inflight
        .as_ref()
        .is_some_and(|job| job.handle.as_ref().is_some_and(|h| h.is_finished()));
    if finished {
        let mut inflight = state.syntax_inflight.take().expect("checked above");
        let result = inflight
            .handle
            .take()
            .expect("handle taken once")
            .join()
            .ok()
            .flatten();
        drop(inflight);
        let Some(result) = result else {
            drop_syntax_session(state);
            return SyntaxPoll::Failed;
        };
        let target_version = result.target_version();
        let source: Arc<[u8]> = Arc::from(result.source());
        let Some(session) = state.syntax_session.as_mut() else {
            drop_syntax_session(state);
            return SyntaxPoll::Failed;
        };
        if session.commit(result) != CommitOutcome::Applied {
            drop_syntax_session(state);
            return SyntaxPoll::Failed;
        }
        state.syntax_source = Some(source);
        state.syntax_version = Some(target_version);
        // The commit rewrote the cache in committed-source
        // coordinates; while newer edits are already issued the
        // cache must not be served against the buffer, and the
        // synced path must re-highlight this frame.
        state.syntax_cache_version = None;
        state.syntax_covered_lines = 0..0;
        committed = true;
    }
    if state.syntax_inflight.is_none() && state.syntax_stashed.is_some() {
        let job = state.syntax_stashed.take().expect("checked above");
        if !dispatch_syntax_job(state, job) {
            drop_syntax_session(state);
            return SyntaxPoll::Failed;
        }
    }
    if committed {
        state.highlights_dirty = state.syntax_version != Some(state.editor.buffer().version())
            || state.syntax_stashed.is_some();
        SyntaxPoll::Committed
    } else {
        SyntaxPoll::Idle
    }
}

/// Refreshes installed syntax highlights for `viewport_lines` when
/// the buffer changed since the last sync or the viewport scrolled
/// outside the highlighted coverage (issues #329/#407/#411).
///
/// The session tree is kept current incrementally: the first refresh
/// after install (or after a reseed dropped the session) parses the
/// whole document once, synchronously, so that frame is coloured;
/// later edits byte-diff the newest issued source against the
/// buffer, chain the edit into the session, and reparse on a
/// background job — the frame polls for the result at the top of
/// the next calls and meanwhile serves the spans installed when
/// the edit was issued (cache invalidated/shifted around the
/// edit), so a keystroke never waits for the ~35 ms incremental
/// reparse at 3.3 MB, let alone the whole-document parse +
/// highlight it replaced (~820 ms). Rapid typing coalesces into
/// one stashed cumulative job behind the in-flight one. Only the
/// viewport ± [`HIGHLIGHT_MARGIN_LINES`] is highlighted and
/// installed. A failed/stale job drops the session, keeps the
/// previous spans and the dirty flag, and the next frame retries
/// with a clean initial parse; with no language installed this is
/// a no-op and manual highlights survive edits untouched.
fn refresh_syntax_highlights(state: &mut EditorState, viewport_lines: Range<usize>) {
    let Some(language) = state.syntax_language else {
        return;
    };
    // Commit a finished background reparse before deciding
    // anything else (issue #411); a failure already dropped the
    // session, so the next frame retries the initial parse.
    if matches!(poll_syntax_job(state), SyntaxPoll::Failed) {
        return;
    }
    if state.syntax_session.is_none() {
        let registry = LanguageRegistry::builtin();
        let Some(definition) = registry.get(language).copied() else {
            return;
        };
        let (Ok(session), Ok(parser)) =
            (IncrementalSession::new(definition), Parser::new(definition))
        else {
            return;
        };
        state.syntax_session = Some(session);
        state.syntax_parser = Some(parser);
    }
    let line_count = state.editor.buffer().line_count();
    let vp_start = viewport_lines.start.min(line_count);
    let vp_end = viewport_lines.end.min(line_count).max(vp_start);
    let covered_start = vp_start.saturating_sub(HIGHLIGHT_MARGIN_LINES);
    let covered_end = vp_end
        .saturating_add(HIGHLIGHT_MARGIN_LINES)
        .min(line_count)
        .max(vp_end);
    let version = state.editor.buffer().version();
    let viewport_covered = state.syntax_version == Some(version)
        && state.syntax_covered_lines.start <= vp_start
        && vp_end <= state.syntax_covered_lines.end;
    if !state.highlights_dirty && viewport_covered {
        return;
    }
    if state.syntax_version == Some(version) {
        // Committed tree is current (initially synced, scrolled
        // only, or committed by the poll above): highlight below
        // from the committed tree.
    } else if state.syntax_source.is_none() {
        // First refresh after install/reseed: one synchronous full
        // parse so this frame is coloured (issue #407). Edits
        // against a committed tree take the background path below.
        let text = state.editor.buffer().text();
        let source: Arc<[u8]> = Arc::from(text.as_bytes());
        let synced = {
            let session = state
                .syntax_session
                .as_mut()
                .expect("session recreated above");
            let parser = state
                .syntax_parser
                .as_mut()
                .expect("parser recreated with the session");
            session
                .parse_initial(parser, Arc::clone(&source), version)
                .is_ok()
        };
        if !synced {
            drop_syntax_session(state);
            return;
        }
        state.syntax_source = Some(Arc::clone(&source));
        state.syntax_version = Some(version);
        state.syntax_head_source = Some(source);
        state.syntax_head_version = Some(version);
    } else {
        // The committed tree lags the buffer versions behind it:
        // issue the edit into the session and reparse in the
        // background (#411), serving the just-invalidated cache
        // spans meanwhile. Net-zero edits (buffer text identical
        // to the committed source, nothing in flight) skip the
        // reparse entirely and fall through to the highlight.
        let text = state.editor.buffer().text();
        let source: Arc<[u8]> = Arc::from(text.as_bytes());
        let byte_range = {
            let buffer = state.editor.buffer();
            let start_char = buffer.line_start_char(covered_start);
            let end_char = if covered_end >= line_count {
                buffer.len_chars()
            } else {
                buffer.line_start_char(covered_end)
            };
            buffer.char_to_byte(start_char)..buffer.char_to_byte(end_char)
        };
        let has_pending = state.syntax_inflight.is_some() || state.syntax_stashed.is_some();
        if has_pending && state.syntax_head_version == Some(version) {
            // This exact buffer state was already issued: keep the
            // spans installed when it was issued. The cache may
            // only be re-served (for a scrolled viewport) while no
            // commit has rewritten it into committed coordinates.
            let viewport_outside = !(state.syntax_covered_lines.start <= vp_start
                && vp_end <= state.syntax_covered_lines.end);
            if viewport_outside && state.syntax_cache_version == Some(version) {
                let spans = state
                    .syntax_session
                    .as_ref()
                    .expect("session present")
                    .cache()
                    .spans_in(byte_range);
                state
                    .editor
                    .set_syntax_highlights(&spans, &Theme::kestrel_night());
                state.syntax_covered_lines = covered_start..covered_end;
            }
            return;
        }
        let committed_matches = state
            .syntax_source
            .as_ref()
            .is_some_and(|committed| committed[..] == source[..]);
        if !has_pending && committed_matches {
            state.syntax_version = Some(version);
            state.syntax_head_source = Some(Arc::clone(&source));
            state.syntax_head_version = Some(version);
            state.syntax_cache_version = None;
        } else {
            let head_source = state
                .syntax_head_source
                .clone()
                .or_else(|| state.syntax_source.clone())
                .expect("committed source checked above");
            let Some(old_text) = std::str::from_utf8(&head_source).ok() else {
                drop_syntax_session(state);
                return;
            };
            let edit = byte_edit_between(old_text, &text);
            let job = {
                let session = state
                    .syntax_session
                    .as_mut()
                    .expect("session recreated above");
                session.apply_edit(edit, Arc::clone(&source), version, Some(byte_range.clone()))
            };
            state.syntax_head_source = Some(Arc::clone(&source));
            state.syntax_head_version = Some(version);
            if state.syntax_inflight.is_none() {
                let dispatched = dispatch_syntax_job(state, job);
                if !dispatched {
                    drop_syntax_session(state);
                    return;
                }
            } else {
                // One job at a time: the cumulative chained job
                // replaces any earlier stash.
                state.syntax_stashed = Some(job);
            }
            // `apply_edit` invalidated the cache around the edit
            // and shifted later spans into new coordinates, so
            // these spans are sound against the current buffer —
            // the edited token itself stays plain until the
            // background reparse lands and commits.
            let spans = state
                .syntax_session
                .as_ref()
                .expect("session present")
                .cache()
                .spans_in(byte_range);
            state
                .editor
                .set_syntax_highlights(&spans, &Theme::kestrel_night());
            state.syntax_covered_lines = covered_start..covered_end;
            state.syntax_cache_version = Some(version);
            state.highlights_dirty = true;
            return;
        }
    }
    // Highlight only the covered range from the committed tree.
    // Go through the session cache (head == committed here) so
    // the spans survive into the next edit's issuance serve —
    // highlighting directly left the cache empty and the first
    // edit after open/reseed served no colours at all (#604).
    let spans = {
        let session = state
            .syntax_session
            .as_mut()
            .expect("session present after sync");
        if session.committed_tree().is_none() || session.committed_source().is_none() {
            return;
        }
        let buffer = state.editor.buffer();
        let start_char = buffer.line_start_char(covered_start);
        let end_char = if covered_end >= buffer.line_count() {
            buffer.len_chars()
        } else {
            buffer.line_start_char(covered_end)
        };
        let byte_range = buffer.char_to_byte(start_char)..buffer.char_to_byte(end_char);
        session.highlight_viewport(byte_range)
    };
    state
        .editor
        .set_syntax_highlights(&spans, &Theme::kestrel_night());
    state.editor.set_indent_language(Some(language));
    state.syntax_covered_lines = covered_start..covered_end;
    state.syntax_cache_version = None;
    state.highlights_dirty = false;
}

/// Refreshes installed syntax fold ranges from the committed syntax
/// tree (docs/vim-folds.md §2.2).
///
/// Runs immediately after [`refresh_syntax_highlights`] so the highlight
/// path's `poll_syntax_job` commit is visible here. Folds are
/// whole-document state (no viewport margin or coverage bookkeeping) and
/// are recomputed only from a committed tree at the live buffer version:
/// a stale commit (its target version behind the buffer) keeps the
/// previously installed, edit-remapped ranges and leaves `folds_dirty`
/// set so a later current commit installs. Manual ranges take precedence
/// (refresh is a no-op while `manual_folds` is set); Blood lexical folds
/// are deliberately out of v1.
fn refresh_syntax_folds(state: &mut EditorState) {
    if state.manual_folds {
        return;
    }
    let Some(language) = state.syntax_language else {
        return;
    };
    let version = state.editor.buffer().version();
    // Never install ranges from a committed tree that lags the live
    // buffer: its byte coordinates predate edits the editor's remap has
    // already applied, and installing them would corrupt fold anchors.
    if state.syntax_version != Some(version) {
        state.folds_dirty = true;
        return;
    }
    if !state.folds_dirty && state.folds_version == Some(version) {
        return;
    }
    if state.syntax_folder.is_none() {
        let registry = LanguageRegistry::builtin();
        match registry.folder(language) {
            Ok(folder) => state.syntax_folder = Some(folder),
            Err(_) => {
                // A fold-query compile failure degrades to no syntax
                // folds (never a frame error); remember the version so
                // it is not retried every frame until language reset.
                state.editor.clear_fold_ranges();
                state.folds_version = Some(version);
                state.folds_dirty = false;
                return;
            }
        }
    }
    let ranges = match state.syntax_session.as_ref() {
        Some(session) => match (session.committed_tree(), session.committed_source()) {
            (Some(tree), Some(source)) => {
                let folder = state.syntax_folder.as_ref().expect("folder cached above");
                Some(folder.fold_ranges(tree, source))
            }
            _ => None,
        },
        None => None,
    };
    let Some(ranges) = ranges else {
        // Keep the last remapped ranges until a committed tree is
        // available; leave the fold dirty so the next frame retries.
        state.folds_dirty = true;
        return;
    };
    state.editor.set_fold_ranges(&ranges);
    state.folds_version = Some(version);
    state.folds_dirty = false;
}

/// The single byte edit that turns `old` into `new`: common
/// prefix/suffix trimmed, both ends rounded down to char boundaries
/// valid in both texts (a shared lead byte of differing multi-byte
/// chars must not split either side).
fn byte_edit_between(old: &str, new: &str) -> ByteEdit {
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let mut prefix = common_prefix_len(old_bytes, new_bytes);
    while prefix > 0 && !(old.is_char_boundary(prefix) && new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let max_suffix = (old_bytes.len() - prefix).min(new_bytes.len() - prefix);
    let mut suffix = common_suffix_len(
        &old_bytes[old_bytes.len() - max_suffix..],
        &new_bytes[new_bytes.len() - max_suffix..],
    );
    while suffix > 0
        && !(old.is_char_boundary(old_bytes.len() - suffix)
            && new.is_char_boundary(new_bytes.len() - suffix))
    {
        suffix -= 1;
    }
    ByteEdit::new(
        prefix..old_bytes.len() - suffix,
        new_bytes[prefix..new_bytes.len() - suffix].to_vec(),
    )
}

/// Common-prefix length in bytes, comparing 8 bytes at a time.
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let x = u64::from_le_bytes(a[i..i + 8].try_into().expect("8-byte window"));
        let y = u64::from_le_bytes(b[i..i + 8].try_into().expect("8-byte window"));
        if x != y {
            return i + ((x ^ y).trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// Common-suffix length in bytes (from the ends), 8 bytes at a time.
fn common_suffix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut k = 0usize;
    while k + 8 <= n {
        let x = u64::from_le_bytes(
            a[a.len() - 8 - k..a.len() - k]
                .try_into()
                .expect("8-byte window"),
        );
        let y = u64::from_le_bytes(
            b[b.len() - 8 - k..b.len() - k]
                .try_into()
                .expect("8-byte window"),
        );
        if x != y {
            return k + ((x ^ y).leading_zeros() / 8) as usize;
        }
        k += 8;
    }
    while k < n && a[a.len() - 1 - k] == b[b.len() - 1 - k] {
        k += 1;
    }
    k
}

/// Drops syntax-driven fold bookkeeping and clears installed ranges
/// unless programmatic manual ranges are active (`docs/vim-folds.md`
/// §2.2): manual ranges survive language clears and manual highlights.
fn clear_syntax_folds(state: &mut EditorState) {
    if !state.manual_folds {
        state.editor.clear_fold_ranges();
    }
    state.syntax_folder = None;
    state.folds_version = None;
    state.folds_dirty = false;
}

/// Clears any installed language to plain text (issue #469): the
/// syntax session (and any background reparse) is dropped, installed
/// highlights — language or manual — are removed, syntax-driven folds
/// are cleared (manual ranges are left alone), and language-aware
/// newline indent is disabled, mirroring
/// [`kestrel_editor_set_indent_language`] with `-1`.
fn clear_syntax_language(state: &mut EditorState) {
    state.syntax_language = None;
    drop_syntax_session(state);
    state.highlights_dirty = false;
    clear_syntax_folds(state);
    state.editor.clear_highlights();
    state.editor.set_indent_language(None);
}

fn set_language_impl(ed: *mut KestrelEditor, language: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `language` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(language) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let Some(resolved) = supported_highlight_language(valid) else {
        // Issue #469: an explicit no-language designator (`""`,
        // `"none"`, `"text"`, …) or a path/dotted file designator
        // with no grammar (`inputs/day15.txt`) clears to plain text,
        // so the shell can call this unconditionally on open-file.
        // Bare unknown names stay errors and leave state untouched.
        if is_no_language_designator(valid) || is_path_or_dotted_designator(valid) {
            clear_syntax_language(state);
            return KestrelStatus::Ok;
        }
        return KestrelStatus::InvalidArgument;
    };
    let registry = LanguageRegistry::builtin();
    let Some(definition) = registry.get(resolved).copied() else {
        return KestrelStatus::InvalidArgument;
    };
    // Compiling the session validates the highlight query exactly as
    // building a standalone highlighter did; the document itself is
    // parsed lazily on the first frame (issue #407), so installing a
    // language never blocks the caller on a whole-document parse.
    let Ok(session) = IncrementalSession::new(definition) else {
        return KestrelStatus::InvalidArgument;
    };
    let Ok(parser) = Parser::new(definition) else {
        return KestrelStatus::InvalidArgument;
    };
    state.syntax_language = Some(resolved);
    state.syntax_session = Some(session);
    state.syntax_parser = Some(parser);
    state.syntax_source = None;
    state.syntax_version = None;
    state.syntax_covered_lines = 0..0;
    // Replacing the in-flight job drops (and cancels) the old one.
    state.syntax_inflight = None;
    state.syntax_stashed = None;
    state.syntax_head_source = None;
    state.syntax_head_version = None;
    state.syntax_cache_version = None;
    state.highlights_dirty = true;
    // A grammar install resets manual fold precedence, clears the
    // previous language's ranges (manual or syntax), and marks folds
    // dirty so the next frame installs the new language's folds.
    state.manual_folds = false;
    state.syntax_folder = None;
    state.folds_version = None;
    state.folds_dirty = true;
    state.editor.clear_fold_ranges();
    state.editor.set_indent_language(Some(resolved));
    KestrelStatus::Ok
}

fn set_highlights_impl(
    ed: *mut KestrelEditor,
    spans: *const KestrelHighlightSpan,
    count: usize,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    if count == 0 {
        // Clearing: a null array is fine here (nothing to read).
        state.syntax_language = None;
        drop_syntax_session(state);
        state.highlights_dirty = false;
        clear_syntax_folds(state);
        state.editor.clear_highlights();
        return KestrelStatus::Ok;
    }
    if spans.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `count` readable spans at `spans`.
    let spans = unsafe { std::slice::from_raw_parts(spans, count) };
    let buffer = state.editor.buffer();
    let converted: Vec<EditorHighlightSpan> = spans
        .iter()
        .filter(|span| span.end_byte > span.start_byte)
        .map(|span| {
            EditorHighlightSpan::new(
                buffer.byte_to_char(span.start_byte)..buffer.byte_to_char(span.end_byte),
                span.rgba,
            )
        })
        .filter(|span| !span.range.is_empty())
        .collect();
    // Manual spans replace language highlighting (documented on the
    // export): edits must not silently overwrite them on refresh.
    state.syntax_language = None;
    drop_syntax_session(state);
    state.highlights_dirty = false;
    clear_syntax_folds(state);
    state.editor.set_highlights(converted);
    KestrelStatus::Ok
}

/// Converts the C options struct to the engine's: nonzero flags.
fn find_options_from(options: KestrelFindOptions) -> FindOptions {
    FindOptions {
        case_sensitive: options.case_sensitive != 0,
        whole_word: options.whole_word != 0,
        regex: options.regex != 0,
    }
}

/// Maps a find-engine rejection to its C status: a bad pattern is
/// [`KestrelStatus::InvalidPattern`] (the shell's "invalid regex"
/// UI case); the edit layer's only failure is an out-of-bounds
/// selection, unreachable for engine-scanned matches.
fn find_status(error: FindError) -> KestrelStatus {
    match error {
        FindError::EmptyQuery | FindError::InvalidRegex(_) => KestrelStatus::InvalidPattern,
        FindError::Edit(_) => KestrelStatus::OutOfRange,
    }
}

/// Reads a required NUL-terminated UTF-8 find argument (pattern or
/// replacement) into owned text.
///
/// # Safety
/// `text` must be a valid NUL-terminated string or null.
unsafe fn required_find_text(text: *const c_char) -> Result<String, KestrelStatus> {
    // SAFETY: caller guarantees `text` is NUL-terminated or null.
    let bytes = unsafe { c_str_bytes(text) }?;
    Ok(utf8_text(bytes)?.to_owned())
}

/// Shared body of find-next / find-prev (issue #468): steps the
/// selection to the match in `previous`'s direction and reports it
/// as UTF-16 offsets. All non-null outs are zeroed first, so every
/// error (and the no-match case) leaves `found == 0` and a zeroed
/// range; a null out-pointer is [`KestrelStatus::InvalidArgument`].
#[allow(clippy::too_many_arguments)]
fn find_step_impl(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    wrap: i32,
    previous: bool,
    found_out: *mut i32,
    start_utf16_out: *mut usize,
    end_utf16_out: *mut usize,
) -> KestrelStatus {
    if !found_out.is_null() {
        // SAFETY: caller guarantees each non-null out is writable.
        unsafe { *found_out = 0 };
    }
    if !start_utf16_out.is_null() {
        // SAFETY: caller guarantees each non-null out is writable.
        unsafe { *start_utf16_out = 0 };
    }
    if !end_utf16_out.is_null() {
        // SAFETY: caller guarantees each non-null out is writable.
        unsafe { *end_utf16_out = 0 };
    }
    if found_out.is_null() || start_utf16_out.is_null() || end_utf16_out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `pattern` is NUL-terminated or null.
    let pattern = match unsafe { required_find_text(pattern) } {
        Ok(pattern) => pattern,
        Err(status) => return status,
    };
    let options = find_options_from(options);
    let found = if previous {
        state.editor.find_prev_match(&pattern, &options, wrap != 0)
    } else {
        state.editor.find_next_match(&pattern, &options, wrap != 0)
    };
    match found {
        Ok(Some(found)) => {
            // An explicit find command ends any IME composition,
            // like every other explicit command (text stays).
            state.marked = None;
            let buffer = state.editor.buffer();
            // SAFETY: checked non-null above and writable.
            unsafe {
                *found_out = 1;
                *start_utf16_out = buffer.char_to_utf16(found.start());
                *end_utf16_out = buffer.char_to_utf16(found.end());
            }
            KestrelStatus::Ok
        }
        Ok(None) => {
            state.marked = None;
            KestrelStatus::Ok
        }
        Err(error) => find_status(error),
    }
}

fn find_count_impl(
    ed: *const KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    count_out: *mut usize,
) -> KestrelStatus {
    if !count_out.is_null() {
        // SAFETY: caller guarantees `count_out` is writable if non-null.
        unsafe { *count_out = 0 };
    }
    if count_out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `pattern` is NUL-terminated or null.
    let pattern = match unsafe { required_find_text(pattern) } {
        Ok(pattern) => pattern,
        Err(status) => return status,
    };
    let options = find_options_from(options);
    match state.editor.find_match_count(&pattern, &options) {
        Ok(count) => {
            // SAFETY: checked non-null above and writable.
            unsafe { *count_out = count };
            KestrelStatus::Ok
        }
        Err(error) => find_status(error),
    }
}

/// Bookkeeping shared by the two replace exports after a successful
/// engine call: ends any IME composition (its range belongs to the
/// pre-replace text), queues the buffer-changed event and marks
/// highlights dirty exactly when the buffer version moved (the
/// engine counts a zero-length match replaced with empty text as a
/// replacement but changes no text — no event, no undo step; see
/// `Editor::replace_next_match`), and writes the replacement count.
fn finish_find_replace(
    state: &mut EditorState,
    version_before: u64,
    replacements: usize,
    replaced_out: *mut usize,
) -> KestrelStatus {
    state.marked = None;
    if state.editor.buffer().version() != version_before {
        state.highlights_dirty = true;
        state.push_buffer_changed();
    }
    // SAFETY: checked non-null by the caller before any work.
    unsafe { *replaced_out = replacements };
    KestrelStatus::Ok
}

fn replace_next_impl(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    replacement: *const c_char,
    wrap: i32,
    replaced_out: *mut usize,
) -> KestrelStatus {
    if !replaced_out.is_null() {
        // SAFETY: caller guarantees `replaced_out` is writable if non-null.
        unsafe { *replaced_out = 0 };
    }
    if replaced_out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees both strings are NUL-terminated or null.
    let pattern = match unsafe { required_find_text(pattern) } {
        Ok(pattern) => pattern,
        Err(status) => return status,
    };
    // SAFETY: caller guarantees `replacement` is NUL-terminated or null.
    let replacement = match unsafe { required_find_text(replacement) } {
        Ok(replacement) => replacement,
        Err(status) => return status,
    };
    let options = find_options_from(options);
    let version_before = state.editor.buffer().version();
    match state
        .editor
        .replace_next_match(&pattern, &options, &replacement, wrap != 0)
    {
        Ok(replacements) => finish_find_replace(state, version_before, replacements, replaced_out),
        Err(error) => find_status(error),
    }
}

fn replace_all_impl(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    replacement: *const c_char,
    replaced_out: *mut usize,
) -> KestrelStatus {
    if !replaced_out.is_null() {
        // SAFETY: caller guarantees `replaced_out` is writable if non-null.
        unsafe { *replaced_out = 0 };
    }
    if replaced_out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees both strings are NUL-terminated or null.
    let pattern = match unsafe { required_find_text(pattern) } {
        Ok(pattern) => pattern,
        Err(status) => return status,
    };
    // SAFETY: caller guarantees `replacement` is NUL-terminated or null.
    let replacement = match unsafe { required_find_text(replacement) } {
        Ok(replacement) => replacement,
        Err(status) => return status,
    };
    let options = find_options_from(options);
    let version_before = state.editor.buffer().version();
    match state
        .editor
        .replace_all_matches(&pattern, &options, &replacement)
    {
        Ok(replacements) => finish_find_replace(state, version_before, replacements, replaced_out),
        Err(error) => find_status(error),
    }
}

fn open_impl(text: *const c_char) -> *mut KestrelEditor {
    let editor = if text.is_null() {
        // A null initial text opens a new, empty document.
        Editor::from_text("")
    } else {
        // SAFETY: caller guarantees `text` is a valid NUL-terminated string.
        let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
        let Ok(text) = std::str::from_utf8(bytes) else {
            return std::ptr::null_mut();
        };
        Editor::from_text(text)
    };
    editor_handle(editor)
}

fn editor_handle(editor: Editor) -> *mut KestrelEditor {
    Box::into_raw(Box::new(KestrelEditor {
        inner: EditorState {
            editor,
            events: VecDeque::new(),
            vim: None,
            filename: None,
            vim_effects: Vec::new(),
            marked: None,
            frame_blob: Vec::new(),
            syntax_language: None,
            syntax_session: None,
            syntax_parser: None,
            syntax_source: None,
            syntax_version: None,
            syntax_covered_lines: 0..0,
            syntax_inflight: None,
            syntax_stashed: None,
            syntax_head_source: None,
            syntax_head_version: None,
            syntax_cache_version: None,
            highlights_dirty: false,
            manual_folds: false,
            syntax_folder: None,
            folds_dirty: false,
            folds_version: None,
            pending_save: None,
        },
    }))
}

/// Reads a `(ptr, len)` byte slice: null is the empty slice when
/// `len == 0`, an `InvalidArgument` otherwise.
///
/// # Safety
/// `data` must point at `len` readable bytes when non-null.
unsafe fn bytes_slice<'a>(data: *const u8, len: usize) -> Result<&'a [u8], KestrelStatus> {
    if data.is_null() {
        return if len == 0 {
            Ok(&[])
        } else {
            Err(KestrelStatus::InvalidArgument)
        };
    }
    // SAFETY: caller guarantees `len` readable bytes at `data`.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

fn open_bytes_impl(data: *const u8, len: usize) -> *mut KestrelEditor {
    // SAFETY: caller guarantees `len` readable bytes at `data` (or the
    // null/zero-len empty case bytes_slice reports).
    let Ok(bytes) = (unsafe { bytes_slice(data, len) }) else {
        return std::ptr::null_mut();
    };
    // Buffer::load over an in-memory slice cannot fail on I/O; invalid
    // content is replaced lossily by design, never an error.
    let Ok(buffer) = Buffer::load(Cursor::new(bytes)) else {
        return std::ptr::null_mut();
    };
    editor_handle(Editor::new(buffer))
}

fn close_impl(ed: *mut KestrelEditor) -> KestrelStatus {
    if ed.is_null() {
        return KestrelStatus::Ok;
    }
    // SAFETY: caller guarantees `ed` came from kestrel_editor_open and is
    // not used afterwards. EditorState::drop frees queued messages.
    drop(unsafe { Box::from_raw(ed) });
    KestrelStatus::Ok
}

/// SAFETY: `ed` must be a live handle or null (reported, not dereferenced).
unsafe fn state_mut<'a>(ed: *mut KestrelEditor) -> Result<&'a mut EditorState, KestrelStatus> {
    if ed.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &mut (*ed).inner })
}

/// SAFETY: `ed` must be a live handle or null (reported, not dereferenced).
unsafe fn state_ref<'a>(ed: *const KestrelEditor) -> Result<&'a EditorState, KestrelStatus> {
    if ed.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    Ok(unsafe { &(*ed).inner })
}

fn handle_command_impl(
    ed: *mut KestrelEditor,
    command_code: i32,
    text: *const c_char,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(command) = KestrelCommand::from_i32(command_code) else {
        return KestrelStatus::InvalidArgument;
    };
    let owned_text = if command.needs_text() {
        // SAFETY: caller guarantees `text` is NUL-terminated or null.
        let Ok(bytes) = (unsafe { c_str_bytes(text) }) else {
            return KestrelStatus::NullString;
        };
        let Ok(valid) = utf8_text(bytes) else {
            return KestrelStatus::InvalidUtf8;
        };
        valid.to_owned()
    } else {
        // Movement/edit commands ignore the text argument entirely.
        String::new()
    };
    // While Vim is enabled, undo/redo belong to the Vim engine
    // (issue #467): bridge-applied transactions also land in the
    // editor undo tree, so an editor-tree Undo would restore the
    // text but the next Vim feed would reseed the bridge snapshot
    // and silently discard Vim's undo/redo stacks. Route through
    // the bridge like `kestrel_editor_vim_feed` instead — but only
    // in Normal mode: the notation is literal (`u` types a character
    // in Insert/Replace/Select modes and lowercases in Visual
    // modes; issue #501). In other modes the editor undo tree below
    // applies, matching pre-#467 behavior.
    if state
        .vim
        .as_ref()
        .is_some_and(|bridge| bridge.mode() == Mode::Normal)
    {
        let notation = match command {
            KestrelCommand::Undo => Some("u"),
            KestrelCommand::Redo => Some("<C-r>"),
            _ => None,
        };
        if let Some(notation) = notation {
            let _ = vim_feed_state(state, notation);
            return KestrelStatus::Ok;
        }
    }
    apply_command(state, command.to_editor_command(owned_text))
}

fn insert_text_impl(ed: *mut KestrelEditor, text: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `text` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(text) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    apply_command(state, EditorCommand::InsertText(valid.to_owned()))
}

/// Length-prefixed insert/paste (issue #347): like
/// [`insert_text_impl`] but the bytes may contain interior NULs the
/// C-string entry points would truncate at. `data` null with
/// non-zero `len` is `InvalidArgument`; null with `len == 0` is the
/// empty text (inserting it replaces selections with nothing, like
/// `InsertText("")`).
fn insert_bytes_impl(
    ed: *mut KestrelEditor,
    data: *const u8,
    len: usize,
    paste: bool,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    if data.is_null() && len > 0 {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `len` readable bytes at `data` (or the
    // null/zero-len empty case handled above).
    let bytes = if len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let owned = valid.to_owned();
    apply_command(
        state,
        if paste {
            EditorCommand::Paste(owned)
        } else {
            EditorCommand::InsertText(owned)
        },
    )
}

fn set_marked_impl(
    ed: *mut KestrelEditor,
    text: *const c_char,
    location_utf16: usize,
    length_utf16: usize,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `text` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(text) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    set_marked_text(state, valid, location_utf16, length_utf16)
}

/// Replaces the current composition (or the UTF-16 range at
/// `location_utf16..+length_utf16` when there is none) with `text` and
/// marks the inserted range as the new composition. Empty `text`
/// deletes the range and clears the composition.
fn set_marked_text(
    state: &mut EditorState,
    text: &str,
    location_utf16: usize,
    length_utf16: usize,
) -> KestrelStatus {
    let len_chars = state.editor.buffer().len_chars();
    let range = match &state.marked {
        Some(marked) => marked.start.min(len_chars)..marked.end.min(len_chars),
        None => {
            let buffer = state.editor.buffer();
            let start = buffer.utf16_to_char(location_utf16);
            let end = buffer
                .utf16_to_char(location_utf16.saturating_add(length_utf16))
                .max(start)
                .min(len_chars);
            start..end
        }
    };
    let mut set = SelectionSet::default();
    set.add(Selection {
        anchor: range.start,
        head: range.end,
    });
    if state
        .editor
        .handle(EditorCommand::SetSelections(set))
        .is_err()
    {
        return KestrelStatus::OutOfRange;
    }
    let outcome = match state
        .editor
        .handle(EditorCommand::InsertText(text.to_owned()))
    {
        Ok(outcome) => outcome,
        Err(kestrel_editor::EditError::SelectionOutOfBounds { .. }) => {
            return KestrelStatus::OutOfRange;
        }
    };
    if outcome.buffer_changed {
        state.highlights_dirty = true;
        state.push_buffer_changed();
    }
    state.marked = if text.is_empty() {
        None
    } else {
        Some(range.start..range.start + text.chars().count())
    };
    KestrelStatus::Ok
}

/// Number of distinct visible logical lines represented by a frame's
/// rows: wrapped continuation rows repeat their logical line, and hidden
/// gaps never appear in `rows` (docs/vim-folds.md §1.6).
fn visible_logical_line_count(info: &FrameInfo) -> usize {
    let mut count = 0usize;
    let mut previous = None;
    for row in &info.rows {
        if previous != Some(row.logical_line) {
            count += 1;
            previous = Some(row.logical_line);
        }
    }
    count
}

/// Serializes a `FrameInfo` as the additive JSON object of
/// docs/vim-folds.md §1.4; `None` (pre-frame) yields the specified
/// all-zero/null/empty default shape.
fn frame_info_json(info: Option<&FrameInfo>) -> String {
    use std::fmt::Write as _;
    let default = FrameInfo::default();
    let info = info.unwrap_or(&default);
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"first_row\":{},\"row_count\":{},\"total_display_rows\":{},\"total_logical_lines\":{},\"first_logical_line\":{},\"last_logical_line\":{},\"anchored_first_row\":{},\"rows\":[",
        info.first_row,
        info.row_count,
        info.total_display_rows,
        info.total_logical_lines,
        info.first_logical_line
            .map_or_else(|| "null".to_string(), |line| line.to_string()),
        info.last_logical_line
            .map_or_else(|| "null".to_string(), |line| line.to_string()),
        info.anchored_first_row,
    );
    for (index, row) in info.rows.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"display_row\":{},\"logical_line\":{},\"fold\":",
            row.display_row, row.logical_line
        );
        match row.fold {
            Some(fold) => {
                let _ = write!(
                    out,
                    "{{\"hidden_lines\":{},\"level\":{},\"end_line\":{}}}",
                    fold.hidden_lines, fold.level, fold.end_line
                );
            }
            None => out.push_str("null"),
        }
        out.push('}');
    }
    out.push_str("]}");
    out
}

/// Parses the `FoldAction` spelling shared with the fold-effect JSON
/// (`FoldAction::as_str`); unknown spellings are rejected.
fn parse_fold_action(action: &str) -> Option<FoldAction> {
    Some(match action {
        "close" => FoldAction::Close,
        "open" => FoldAction::Open,
        "toggle" => FoldAction::Toggle,
        "close_recursive" => FoldAction::CloseRecursive,
        "open_recursive" => FoldAction::OpenRecursive,
        "toggle_recursive" => FoldAction::ToggleRecursive,
        "open_at_cursor" => FoldAction::OpenAtCursor,
        "update" => FoldAction::Update,
        "reset" => FoldAction::Reset,
        "fold_more" => FoldAction::FoldMore,
        "fold_less" => FoldAction::FoldLess,
        "close_all" => FoldAction::CloseAll,
        "open_all" => FoldAction::OpenAll,
        _ => return None,
    })
}

fn frame_impl(
    ed: *mut KestrelEditor,
    first_row: usize,
    row_count: usize,
    width_points: f32,
    out: *mut KestrelString,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let viewport = Viewport::new(first_row, row_count, width_points);
    // Highlight refresh runs against the logical lines covered by this
    // display-row viewport (issues #407/#741): with folds closed above
    // the viewport, `first_row` is a display row, not a logical line.
    let logical_viewport = state.editor.viewport_logical_lines(&viewport);
    refresh_syntax_highlights(state, logical_viewport.clone());
    // Folds read the committed tree the highlight path just polled and
    // may install closed folds, changing the display-row mapping in the
    // same frame (docs/vim-folds.md §2.2).
    refresh_syntax_folds(state);
    let mapped_viewport = state.editor.viewport_logical_lines(&viewport);
    if mapped_viewport != logical_viewport {
        // Fold installation changed which logical lines this frame
        // draws; re-run the (idempotent) highlight refresh so the first
        // folded frame highlights the lines it actually paints.
        refresh_syntax_highlights(state, mapped_viewport);
    }
    if state
        .editor
        .encode_frame(&viewport, &mut state.frame_blob)
        .is_err()
    {
        return KestrelStatus::InvalidArgument;
    }
    if let Some(bridge) = state.vim.as_mut() {
        // Syntax fold installs/clears and editor lifecycle changes do not
        // pass through a Vim feed, so the bridge's fold snapshot can lag
        // the editor here. Sync it before `set_viewport_top` normalizes
        // against hidden lines, or a now-visible first logical line could
        // be snapped back to a stale fold header.
        if bridge.vim().fold_state() != state.editor.fold_state() {
            let fold_state = state.editor.fold_state().clone();
            bridge.vim_mut().set_fold_state(fold_state);
        }
        // Sync `H`/`M`/`L` from the frame actually produced (docs §1.6):
        // `viewport_top` is the first produced logical line, and
        // `page_lines` is the distinct visible logical-line count, not
        // `row_count` or a span that hidden gaps would inflate. Before
        // the first frame this falls back to the shell viewport.
        let (viewport_top, page_lines) = match state.editor.last_frame_info() {
            Some(info) => (
                info.first_logical_line.unwrap_or(0),
                visible_logical_line_count(info),
            ),
            None => (viewport.first_row, viewport.row_count),
        };
        bridge.vim_mut().set_viewport_top(viewport_top);
        bridge.vim_mut().set_page_lines(page_lines);
    }
    let blob = owned_string(&state.frame_blob);
    // SAFETY: `out` checked non-null above and writable per the contract.
    unsafe { *out = blob };
    KestrelStatus::Ok
}

fn next_event_impl(ed: *mut KestrelEditor, out: *mut KestrelEvent) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one KestrelEvent.
    unsafe { *out = KestrelEvent::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    match state.events.pop_front() {
        Some(event) => {
            // SAFETY: `out` checked non-null above and writable.
            unsafe { *out = event };
            KestrelStatus::Ok
        }
        None => KestrelStatus::NoEvent,
    }
}

fn text_impl(ed: *const KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let text = text_checked(state.editor.buffer());
    // SAFETY: `out` checked non-null above and writable per the contract.
    unsafe { *out = text };
    KestrelStatus::Ok
}

fn save_bytes_impl(ed: *const KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: the handle allocation is a `Box` created by
    // `editor_handle` and every export takes the same handle on the
    // creating thread, so a captured `*const` may mutate through
    // `cast_mut` exactly like the `*mut` exports do; a null handle is
    // reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed.cast_mut()) }) else {
        return KestrelStatus::NullHandle;
    };
    // Record exactly what is being captured (issue #642): the
    // matching `mark_saved` may only adopt this content, never an
    // edit that lands while the shell writes these bytes out.
    state.pending_save = Some(state.editor.current_fingerprint());
    let bytes = state.editor.buffer().to_bytes();
    // SAFETY: `out` checked non-null above and writable per the contract.
    unsafe { *out = owned_string(&bytes) };
    KestrelStatus::Ok
}

fn replace_bytes_impl(ed: *mut KestrelEditor, data: *const u8, len: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `len` readable bytes at `data`.
    let Ok(bytes) = (unsafe { bytes_slice(data, len) }) else {
        return KestrelStatus::InvalidArgument;
    };
    let Ok(buffer) = Buffer::load(Cursor::new(bytes)) else {
        return KestrelStatus::InvalidArgument;
    };
    // A reseed ends any IME composition (its range belongs to the old
    // text); the Vim bridge, if enabled, reseeds its snapshot from
    // the editor on the next feed. The pending save capture is
    // deliberately retained across the reseed (issue #723): adoption
    // in `mark_saved` is content-keyed, so the shell's stale mark
    // for the captured bytes either matches them (correct — those
    // are what it wrote) or mismatches a post-reseed edit and stays
    // dirty. Clearing it here would reopen the #642 false-clean race.
    state.marked = None;
    if state.editor.reseed(buffer) {
        state.push_buffer_changed();
        // reseed adopts the saved fingerprint, so the editor reads
        // clean — keep the bridge's `modified` flag in step (#729)
        // instead of waiting for its next-feed resync.
        if let Some(bridge) = state.vim.as_mut() {
            bridge.sync_modified_from_editor(&state.editor);
        }
    }
    // Folds are per-buffer state (docs/vim-folds.md §2.2): reseed clears
    // installed ranges and manual overrides and resets the syntax-fold
    // bookkeeping regardless of which language was installed.
    state.editor.clear_fold_ranges();
    state.manual_folds = false;
    state.syntax_folder = None;
    state.folds_version = None;
    state.folds_dirty = false;
    if state.syntax_language.is_some() {
        // #407: the cached tree/source describe the pre-reseed text;
        // drop them so the next frame re-parses the reseeded buffer
        // instead of chaining an edit onto the old document.
        drop_syntax_session(state);
        state.highlights_dirty = true;
        state.folds_dirty = true;
    }
    KestrelStatus::Ok
}

fn is_dirty_impl(ed: *const KestrelEditor, out: *mut i32) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one i32.
    unsafe { *out = 0 };
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { *out = i32::from(state.editor.is_dirty()) };
    KestrelStatus::Ok
}

fn mark_saved_impl(ed: *mut KestrelEditor) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // Issue #642: when save_bytes captured a pending save, the mark
    // adopts only if the live buffer still matches that capture.
    // A mismatch means an edit landed while the shell wrote the
    // captured bytes — they are NOT what is on disk for the live
    // buffer, so stay dirty (and keep the capture) until the shell
    // recaptures. With no capture, keep the unconditional form.
    if let Some(pending) = state.pending_save {
        if !state.editor.current_fingerprint().matches_content(&pending) {
            return KestrelStatus::Ok;
        }
        state.pending_save = None;
    }
    state.editor.mark_saved();
    // Keep the bridge's `modified` flag in step with the editor
    // fingerprint (#729): without this, Cmd-S then `:q` false-E37s
    // until some later reseed happens to reconcile it.
    if let Some(bridge) = state.vim.as_mut() {
        bridge.sync_modified_from_editor(&state.editor);
    }
    KestrelStatus::Ok
}

fn check_external_impl(
    ed: *const KestrelEditor,
    disk_bytes: *const u8,
    len: usize,
    out: *mut KestrelExternalChange,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one enum value.
    unsafe { *out = KestrelExternalChange::Unchanged };
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // A null `disk_bytes` signals "the file is gone" (Deleted) — this
    // is how an empty-but-present file (valid pointer, len 0) stays
    // distinguishable from a missing one (issue #450). Any other
    // pointer must be readable for `len` bytes per the contract.
    let disk: Option<&[u8]> = if disk_bytes.is_null() {
        None
    } else {
        // SAFETY: caller guarantees `len` readable bytes at `disk_bytes`.
        Some(unsafe { std::slice::from_raw_parts(disk_bytes, len) })
    };
    let change = KestrelExternalChange::from_core(state.editor.check_external_change(disk));
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { *out = change };
    KestrelStatus::Ok
}

fn save_to_path_impl(ed: *mut KestrelEditor, path: *const c_char, guarded: bool) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `path` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(path) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let text = valid.to_owned();
    if text.is_empty() {
        return KestrelStatus::InvalidArgument;
    }
    if text.ends_with(std::path::MAIN_SEPARATOR) {
        // Trailing separator (issue #606): `Path::file_name` ignores
        // it (`"/dir/newfile/"` yields `Some("newfile")`), so without
        // this check the save would silently create a regular file
        // at the slashless path and report `Ok` — or `IoError` for an
        // existing directory — instead of the documented
        // `InvalidArgument` for a path with no file to write.
        return KestrelStatus::InvalidArgument;
    }
    let path = Path::new(&text);
    let Some(file_name) = path.file_name() else {
        // "/" or "..": no file to write.
        return KestrelStatus::InvalidArgument;
    };
    // Root the atomic writer at the parent directory (#452): a bare
    // filename's parent is "" (the process cwd); otherwise the parent
    // as given (absolute, or relative to the process cwd).
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let mut root = if parent.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parent.to_path_buf()
    };
    let mut target_name: OsString = file_name.to_os_string();
    // Live symlink final component (issue #652): root at the
    // *target's* parent and write by the target's name, so a link to
    // a file in another directory saves through the link instead of
    // failing `OutsideRoot` against the destination's parent.
    // Dangling links and loops keep the parent-rooted behaviour
    // (refused by `LocalFs`, issues #507/#590-family); non-symlink
    // destinations are untouched.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        if let Ok(canonical) = std::fs::canonicalize(path) {
            if let (Some(tparent), Some(tname)) = (canonical.parent(), canonical.file_name()) {
                root = tparent.to_path_buf();
                target_name = tname.to_os_string();
            }
        }
    }
    let Ok(fs) = LocalFs::new(&root) else {
        // Missing parent, parent is a file, or not canonicalizable:
        // nothing was written and the editor stays dirty.
        return KestrelStatus::IoError;
    };
    if guarded {
        // External-change guard (issue #510): re-read the target and
        // refuse when the disk moved to content that is neither the
        // saved state nor the current buffer — writing then would
        // silently clobber a raced external edit (a build tool, a
        // `git checkout`, iCloud sync) because the shell's earlier
        // check_external poll cannot close that window. The plain
        // variant keeps unconditional Save-As semantics.
        match block_on(fs.read(Path::new(&target_name))) {
            Ok(disk) => match state.editor.check_external_change(Some(&disk)) {
                ExternalChange::Unchanged | ExternalChange::LocalOnly => {}
                ExternalChange::ExternalOnly | ExternalChange::Conflict => {
                    return KestrelStatus::IoError;
                }
                // Unreachable for Some(disk); refuse rather than guess.
                ExternalChange::Deleted => return KestrelStatus::IoError,
            },
            // Missing target (new file, or deleted since open): an
            // explicit save recreates it — that is the user's intent.
            Err(e) if e.kind() == FsErrorKind::NotFound => {}
            Err(_) => return KestrelStatus::IoError,
        }
    }
    let bytes = state.editor.buffer().to_bytes();
    if block_on(fs.write_atomic(Path::new(&target_name), &bytes)).is_err() {
        return KestrelStatus::IoError;
    }
    state.editor.mark_saved();
    // The bytes just written are the live buffer's, synchronously:
    // any earlier save_bytes capture is superseded (issue #642).
    state.pending_save = None;
    // Same bridge-flag sync as `mark_saved_impl` (#729).
    if let Some(bridge) = state.vim.as_mut() {
        bridge.sync_modified_from_editor(&state.editor);
    }
    KestrelStatus::Ok
}

/// Stable JSON spelling of a detected [`Encoding`] for
/// [`kestrel_editor_load_info`].
fn encoding_name(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Utf8 => "utf8",
        Encoding::Utf16Le => "utf16le",
        Encoding::Utf16Be => "utf16be",
        Encoding::Utf32Le => "utf32le",
        Encoding::Utf32Be => "utf32be",
    }
}

/// Stable JSON spelling of the live [`LineEnding`] classification.
fn line_ending_name(ending: LineEnding) -> &'static str {
    match ending {
        LineEnding::Lf => "lf",
        LineEnding::Crlf => "crlf",
        LineEnding::Cr => "cr",
        LineEnding::Mixed => "mixed",
        LineEnding::None => "none",
    }
}

fn load_info_impl(ed: *const KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let meta = state.editor.buffer().load_metadata();
    // Issue #452: surface what loading decoded so the shell can warn
    // that saving will bake in U+FFFD replacements, or that a BOM-less
    // UTF-16 heuristic guess was low-confidence. `line_ending`
    // describes the *current* text (load metadata tracks edits);
    // everything else is a load-time fact about the source bytes.
    let value = serde_json::json!({
        "encoding": encoding_name(meta.encoding),
        "had_bom": meta.had_bom,
        "replacement_count": meta.replacement_count,
        "encoding_low_confidence": meta.encoding_low_confidence,
        "line_ending": line_ending_name(meta.line_ending()),
        "source_bytes": meta.source_bytes,
        "is_large_file": meta.is_large_file,
        "binary": meta.is_binary,
    });
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_set_enabled_impl(ed: *mut KestrelEditor, enabled: i32) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    if enabled != 0 {
        if state.vim.is_none() {
            let mut bridge = VimBridge::new(&state.editor);
            // #304: the app drives Vim through this path, so it must
            // start from Will's shipped ideavimrc (leader mappings,
            // jj, smartcase, plugin gates), not Vim defaults. The
            // shell can replace it via `kestrel_editor_vim_load_ideavimrc`.
            bridge.vim_mut().load_shipped_ideavimrc();
            // A filename named while Vim was off (issue #662) seeds
            // the fresh bridge: commentstring/shiftwidth derivation
            // and `%` must not depend on the shell's enable order.
            if let Some(filename) = state.filename.clone() {
                bridge.vim_mut().set_filename(filename);
            }
            bridge.sync_display_options(&mut state.editor);
            state.vim = Some(bridge);
        }
    } else {
        state.vim = None;
        state.vim_effects.clear();
    }
    KestrelStatus::Ok
}

/// Which display option a `kestrel_editor_set_*` export toggles
/// (issue #519): soft wrap, gutter presence, or the gutter
/// numbering mode.
enum DisplayOption {
    Wrap,
    ShowGutter,
    AbsoluteLineNumbers,
    RelativeLineNumbers,
}

fn set_display_option_impl(
    ed: *mut KestrelEditor,
    enabled: i32,
    option: DisplayOption,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let on = enabled != 0;
    match option {
        DisplayOption::Wrap => state.editor.set_wrap_enabled(on),
        DisplayOption::ShowGutter => state.editor.set_show_gutter(on),
        DisplayOption::AbsoluteLineNumbers => state.editor.set_absolute_line_numbers(on),
        DisplayOption::RelativeLineNumbers => state.editor.set_relative_line_numbers(on),
    }
    KestrelStatus::Ok
}

fn vim_feed_impl(ed: *mut KestrelEditor, notation: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `notation` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(notation) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let notation = valid.to_owned();
    if state.vim.is_none() {
        return KestrelStatus::InvalidArgument;
    }
    vim_feed_state(state, &notation)
}

/// Runs one notation feed through the attached bridge: ends any IME
/// composition (the composed text stays), retains the effects for
/// `kestrel_editor_vim_effects`, and queues `BufferChanged` iff the
/// editor buffer version moved. Shared by `kestrel_editor_vim_feed`
/// and the Undo/Redo command routing (issue #467). Caller guarantees
/// a bridge is attached. Returns `Unconsumed` when the feed's last
/// key was not consumed by the engine (#352).
fn vim_feed_state(state: &mut EditorState, notation: &str) -> KestrelStatus {
    // A Vim feed is an explicit command: it ends any IME composition
    // the same way apply_command does (the composed text stays).
    state.marked = None;
    // Change detection via the editor buffer version (#326): it
    // bumps on every mutation, so a delta across the feed means
    // the text changed — no whole-document snapshots. This keeps
    // the editor-text semantics the snapshot comparison got wrong
    // (missed changes where feed restores snapshot text, spurious
    // events for motion-only feeds after an external edit).
    let version_before = state.editor.buffer().version();
    // Disjoint field borrows: the bridge and the editor it drives.
    // The effects are retained for `kestrel_editor_vim_effects`
    // (#306) instead of being dropped: they carry the command ids
    // (`finder.show`, `editor.saveAll`, …), stub messages and ex
    // file effects the shell must act on.
    let (effects, unconsumed) = {
        // Caller checked a bridge is attached; this cannot be None.
        let bridge = state.vim.as_mut().unwrap();
        let effects = bridge.feed(&mut state.editor, notation);
        let unconsumed = bridge.last_unconsumed_key();
        (effects, unconsumed)
    };
    // Append, never replace (#730): effects are drained with
    // `kestrel_editor_vim_effects` take() semantics, so an
    // undrained Write from an earlier feed must survive later
    // feeds — exactly like `vim_poll_at` expiry effects.
    state.vim_effects.extend(effects);
    if state.editor.buffer().version() != version_before {
        state.highlights_dirty = true;
        state.push_buffer_changed();
    }
    // Unconsumed-key signal (#352): the feed applied, but its last
    // key was not consumed by the engine (unmapped Insert Ctrl).
    // The key also rides the retained effects as `unconsumed_key`
    // for shells that drain them per feed.
    match unconsumed {
        Some(_) => KestrelStatus::Unconsumed,
        None => KestrelStatus::Ok,
    }
}

fn vim_mode_impl(ed: *const KestrelEditor, out: *mut i32) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` is writable for one i32.
    unsafe { *out = 0 };
    // SAFETY: null handle is reported by state_ref, not dereferenced.
    let Ok(state) = (unsafe { state_ref(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_ref() else {
        return KestrelStatus::InvalidArgument;
    };
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { *out = bridge.mode().as_i32() };
    KestrelStatus::Ok
}

/// Maps an indent-language code to a language: `-1` clears the
/// language (`Some(None)`), `0..=8` select by the stable ABI table
/// below, anything else is `None` (unknown code). The discriminants
/// are frozen like [`KestrelCommand`]'s — append never, reorder never;
/// they mirror `Language::ALL`'s order at the time of writing.
fn indent_language_from_code(code: i32) -> Option<Option<Language>> {
    Some(match code {
        -1 => None,
        0 => Some(Language::Swift),
        1 => Some(Language::Blood),
        2 => Some(Language::Rust),
        3 => Some(Language::Cpp),
        4 => Some(Language::C),
        5 => Some(Language::Python),
        6 => Some(Language::TypeScript),
        7 => Some(Language::Tsx),
        8 => Some(Language::Java),
        _ => return None,
    })
}

fn set_indent_language_impl(ed: *mut KestrelEditor, language_code: i32) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    match indent_language_from_code(language_code) {
        Some(language) => {
            state.editor.set_indent_language(language);
            KestrelStatus::Ok
        }
        None => KestrelStatus::InvalidArgument,
    }
}

fn set_indent_options_impl(
    ed: *mut KestrelEditor,
    language_code: i32,
    use_tabs: i32,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    match indent_language_from_code(language_code) {
        Some(Some(language)) => {
            let options = if use_tabs != 0 {
                IndentOptions::tabs()
            } else {
                IndentOptions::for_language(language)
            };
            state.editor.set_indent_options(language, options);
            KestrelStatus::Ok
        }
        // `-1` clears, exactly like the language setter; `use_tabs`
        // is then ignored.
        Some(None) => {
            state.editor.set_indent_language(None);
            KestrelStatus::Ok
        }
        None => KestrelStatus::InvalidArgument,
    }
}

/// Pushes fold options loaded by an ideavimrc into the editor
/// (`docs/vim-folds.md` §2.2/§5.2): a `foldlevel=0` in the config must
/// close syntax folds installed on the first frame. Ranges stay
/// editor-authoritative; `adopt_fold_closed_state` intersects incoming
/// manual keys with the installed ranges.
fn adopt_vim_fold_state(state: &mut EditorState) {
    let Some(bridge) = state.vim.as_ref() else {
        return;
    };
    let vim_fold = bridge.vim().fold_state();
    let manual = vim_fold.manual().clone();
    let foldlevel = vim_fold.foldlevel();
    let enabled = vim_fold.enabled();
    let differs = {
        let editor_fold = state.editor.fold_state();
        &manual != editor_fold.manual()
            || foldlevel != editor_fold.foldlevel()
            || enabled != editor_fold.enabled()
    };
    if differs {
        state
            .editor
            .adopt_fold_closed_state(manual, foldlevel, enabled);
    }
}

fn vim_load_ideavimrc_impl(
    ed: *mut KestrelEditor,
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `text` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(text) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let text = valid.to_owned();
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    let diagnostics = bridge.vim_mut().load_ideavimrc(&text);
    bridge.sync_display_options(&mut state.editor);
    adopt_vim_fold_state(state);
    let value = crate::vim::diagnostics_value(&diagnostics);
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_load_shipped_ideavimrc_impl(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    let diagnostics = bridge.vim_mut().load_shipped_ideavimrc();
    bridge.sync_display_options(&mut state.editor);
    adopt_vim_fold_state(state);
    let value = crate::vim::diagnostics_value(&diagnostics);
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_effects_impl(ed: *mut KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    if state.vim.is_none() {
        return KestrelStatus::InvalidArgument;
    }
    let effects = std::mem::take(&mut state.vim_effects);
    let value = crate::vim::effects_value(&effects);
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_status_impl(ed: *mut KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_ref() else {
        return KestrelStatus::InvalidArgument;
    };
    let value = crate::vim::status_value(bridge.vim());
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_which_key_hints_impl(ed: *mut KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_ref() else {
        return KestrelStatus::InvalidArgument;
    };
    let value = crate::vim::which_key_hints_value(bridge.vim());
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_easymotion_labels_impl(ed: *mut KestrelEditor, out: *mut KestrelString) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_ref() else {
        return KestrelStatus::InvalidArgument;
    };
    let value = crate::vim::easymotion_labels_value(bridge.vim());
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_easymotion_begin_impl(
    ed: *mut KestrelEditor,
    kind: i32,
    target: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one KestrelString.
    unsafe { *out = KestrelString::EMPTY };
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(kind) = EasymotionKind::from_code(kind) else {
        return KestrelStatus::InvalidArgument;
    };
    // SAFETY: caller guarantees `target` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(target) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let target = valid.to_owned();
    if !valid_target(kind, &target) {
        return KestrelStatus::InvalidArgument;
    }
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().begin_easymotion(kind, &target);
    let value = crate::vim::easymotion_labels_value(bridge.vim());
    // SAFETY: checked non-null above and writable per the contract.
    unsafe { json_out(out, &value) }
}

fn vim_set_easymotion_overlay_impl(ed: *mut KestrelEditor, enabled: i32) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_easymotion_overlay(enabled != 0);
    KestrelStatus::Ok
}

fn vim_set_clipboard_callbacks_impl(
    ed: *mut KestrelEditor,
    get: crate::vim::KestrelVimClipboardGetCallback,
    get_user_data: *mut c_void,
    set: crate::vim::KestrelVimClipboardSetCallback,
    set_user_data: *mut c_void,
) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    if get.is_none() && set.is_none() {
        bridge
            .vim_mut()
            .registers_mut()
            .set_clipboard(Box::new(kestrel_vim::register::InMemoryClipboard::new()));
    } else {
        bridge
            .vim_mut()
            .registers_mut()
            .set_clipboard(Box::new(crate::vim::ClipboardBridge {
                get,
                get_data: get_user_data,
                set,
                set_data: set_user_data,
            }));
    }
    KestrelStatus::Ok
}

fn vim_feed_at_impl(ed: *mut KestrelEditor, notation: *const c_char, at_ms: u64) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `notation` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(notation) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let notation = valid.to_owned();
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    // A Vim feed is an explicit command: it ends any IME composition
    // the same way apply_command does (the composed text stays).
    state.marked = None;
    // Change detection via the editor buffer version, exactly as in
    // `vim_feed_impl` (#326/#410): no whole-document snapshots.
    let version_before = state.editor.buffer().version();
    // Disjoint field borrows: the bridge and the editor it drives.
    // Retained for kestrel_editor_vim_effects (#306), like vim_feed.
    let effects = bridge.feed_at(&mut state.editor, &notation, at_ms);
    // Unconsumed-key signal (#352), as in `vim_feed_impl`.
    let unconsumed = bridge.last_unconsumed_key();
    // Append like `vim_feed_state` (#730): never destroy effects
    // an earlier feed retained but the shell has not drained yet.
    state.vim_effects.extend(effects);
    if state.editor.buffer().version() != version_before {
        state.highlights_dirty = true;
        state.push_buffer_changed();
    }
    match unconsumed {
        Some(_) => KestrelStatus::Unconsumed,
        None => KestrelStatus::Ok,
    }
}

fn vim_poll_at_impl(ed: *mut KestrelEditor, at_ms: u64) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    // Change detection via the editor buffer version, exactly as in
    // `vim_feed_impl` (#326/#410): no whole-document snapshots.
    let version_before = state.editor.buffer().version();
    // Disjoint field borrows: the bridge and the editor it drives.
    // Expiry effects append to any undrained feed effects (#306).
    let effects = bridge.poll_at(&mut state.editor, at_ms);
    state.vim_effects.extend(effects);
    if state.editor.buffer().version() != version_before {
        state.highlights_dirty = true;
        state.push_buffer_changed();
    }
    KestrelStatus::Ok
}

fn editor_set_filename_impl(ed: *mut KestrelEditor, name: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `name` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(name) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let name = valid.to_owned();
    state.filename = Some(name.clone());
    if let Some(bridge) = state.vim.as_mut() {
        bridge.vim_mut().set_filename(name);
    }
    KestrelStatus::Ok
}

fn vim_set_filename_impl(ed: *mut KestrelEditor, name: *const c_char) -> KestrelStatus {
    // The filename lives on the editor (issue #662), not only on
    // the Vim bridge, so the Vim export shares the plain setter:
    // it also succeeds with Vim disabled, and the stored name is
    // applied to the bridge when Vim is later enabled.
    editor_set_filename_impl(ed, name)
}

fn vim_set_workspace_root_impl(ed: *mut KestrelEditor, root: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `root` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(root) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let root = valid.to_owned();
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_workspace_root(root);
    KestrelStatus::Ok
}

fn vim_set_page_lines_impl(ed: *mut KestrelEditor, lines: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_page_lines(lines);
    KestrelStatus::Ok
}

fn vim_set_viewport_top_impl(ed: *mut KestrelEditor, line: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_viewport_top(line);
    KestrelStatus::Ok
}

fn vim_set_wrap_width_impl(ed: *mut KestrelEditor, columns: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_wrap_width(columns);
    KestrelStatus::Ok
}

fn vim_set_shiftwidth_impl(ed: *mut KestrelEditor, columns: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_shiftwidth(columns);
    KestrelStatus::Ok
}

fn vim_set_commentstring_impl(ed: *mut KestrelEditor, value: *const c_char) -> KestrelStatus {
    // SAFETY: null handle is reported by state_mut, not dereferenced.
    let Ok(state) = (unsafe { state_mut(ed) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `value` is NUL-terminated or null.
    let Ok(bytes) = (unsafe { c_str_bytes(value) }) else {
        return KestrelStatus::NullString;
    };
    let Ok(valid) = utf8_text(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let value = valid.to_owned();
    let Some(bridge) = state.vim.as_mut() else {
        return KestrelStatus::InvalidArgument;
    };
    bridge.vim_mut().set_commentstring(value);
    KestrelStatus::Ok
}

// ---------------------------------------------------------------------------
// Exports. Signatures are the stable C ABI generated into kestrel.h.
// ---------------------------------------------------------------------------

/// Opens an editor over NUL-terminated UTF-8 `text` (cursor at offset 0).
///
/// A null `text` opens a new, empty document. Returns null for invalid
/// UTF-8 or on panic. Free the handle with [`kestrel_editor_close`] on
/// the same thread that created it.
///
/// # Safety
/// `text` must be a valid NUL-terminated string, or null (empty document).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_open(text: *const c_char) -> *mut KestrelEditor {
    guard(|| open_impl(text)).unwrap_or(std::ptr::null_mut())
}

/// Frees an editor created by [`kestrel_editor_open`], including any
/// unconsumed queued event messages. Null is a no-op returning
/// [`KestrelStatus::Ok`].
///
/// # Safety
/// `ed` must come from `kestrel_editor_open` and must not be used (or
/// freed again) afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_close(ed: *mut KestrelEditor) -> KestrelStatus {
    guard_status(|| close_impl(ed))
}

/// Applies the [`KestrelCommand`] with discriminant `command_code`.
///
/// `text` is consumed only by InsertText/Paste (null →
/// [`KestrelStatus::NullString`], non-UTF-8 →
/// [`KestrelStatus::InvalidUtf8`]); other commands ignore it entirely.
/// An unknown `command_code` reports [`KestrelStatus::InvalidArgument`]
/// and changes nothing. On success a [`KestrelEventKind::BufferChanged`]
/// event is queued iff the command changed the text. Any explicit
/// command ends an IME composition (the composed text stays).
/// While Vim is enabled and in Normal mode, Undo/Redo route through
/// the Vim bridge (`u` / `<C-r>`, issue #467) instead of the editor
/// undo tree; in Insert/Replace/Visual/Select modes the editor undo
/// tree applies (issue #501).
///
/// # Safety
/// `ed` must be a live handle (or null, reported); `text` must be a
/// valid NUL-terminated string when the command needs it (or null,
/// likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_handle_command(
    ed: *mut KestrelEditor,
    command_code: i32,
    text: *const c_char,
) -> KestrelStatus {
    guard_status(|| handle_command_impl(ed, command_code, text))
}

/// Replaces every selection with NUL-terminated UTF-8 `text` (typing /
/// IME commit at the cursor). Convenience for the InsertText command;
/// queueing and composition rules match [`kestrel_editor_handle_command`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `text` a valid
/// NUL-terminated string (or null, likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_insert_text(
    ed: *mut KestrelEditor,
    text: *const c_char,
) -> KestrelStatus {
    guard_status(|| insert_text_impl(ed, text))
}

/// Replaces every selection with the `len` UTF-8 bytes at `data`
/// (issue #347): the length-prefixed counterpart of
/// [`kestrel_editor_insert_text`], for text that may contain
/// interior NULs (a C string would truncate at the first one).
/// Queueing and composition rules match `kestrel_editor_insert_text`.
/// A null `data` with non-zero `len` reports
/// [`KestrelStatus::InvalidArgument`]; null with `len == 0` inserts
/// the empty text. Invalid UTF-8 reports
/// [`KestrelStatus::InvalidUtf8`]; on any error the editor is
/// untouched.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `data` must
/// point at `len` readable bytes (or be null with `len == 0`).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_insert_text_bytes(
    ed: *mut KestrelEditor,
    data: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| insert_bytes_impl(ed, data, len, false))
}

/// Pastes the `len` UTF-8 bytes at `data` (issue #347): the
/// length-prefixed counterpart of the `Paste` command, for
/// clipboard text that may contain interior NULs. Semantics match
/// `Paste` through [`kestrel_editor_handle_command`] (line
/// distribution across matching multi-cursors, own undo step);
/// error rules match [`kestrel_editor_insert_text_bytes`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `data` must
/// point at `len` readable bytes (or be null with `len == 0`).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_paste_bytes(
    ed: *mut KestrelEditor,
    data: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| insert_bytes_impl(ed, data, len, true))
}

/// Sets or replaces IME marked (composing) text, mirroring
/// `UITextInput.setMarkedText` at this layer.
///
/// With no active composition, `text` replaces the UTF-16 range
/// `location_utf16..location_utf16 + length_utf16` (clamped/snapped per
/// the module docs); with an active composition the range arguments
/// are ignored and the composition is replaced. The inserted range
/// becomes the new composition; empty `text` deletes the range and
/// clears the composition. Use [`kestrel_editor_commit_marked_text`]
/// to end the composition keeping its text. Marked edits are ordinary
/// undoable editor transactions and queue a buffer-changed event when
/// the text changed.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `text` a valid
/// NUL-terminated string (or null, reported as
/// [`KestrelStatus::NullString`] — pass `""` to clear a composition).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_marked_text(
    ed: *mut KestrelEditor,
    text: *const c_char,
    location_utf16: usize,
    length_utf16: usize,
) -> KestrelStatus {
    guard_status(|| set_marked_impl(ed, text, location_utf16, length_utf16))
}

/// Ends any IME composition, keeping the composed text (the selection
/// already sits after it). No-op when nothing is marked.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_commit_marked_text(
    ed: *mut KestrelEditor,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        match unsafe { state_mut(ed) } {
            Ok(state) => {
                state.marked = None;
                KestrelStatus::Ok
            }
            Err(status) => status,
        }
    })
}

/// Produces the encoded display list (`KDL1` blob) for a viewport of
/// `row_count` rows starting at `first_row`, `width_points` wide
/// (gutter included, in points), written as a core-owned byte string
/// to `out` — release it with [`kestrel_string_free`].
///
/// Row/width sanitisation matches `Editor::frame`: absurd rows clamp
/// to the document and a non-finite or non-positive width yields an
/// empty but valid frame. Returns [`KestrelStatus::InvalidArgument`]
/// for a null `out` or an unencodable frame (unreachable for the
/// built-in shaper), [`KestrelStatus::NullHandle`] for a null editor.
/// On error `*out` holds [`KestrelString::EMPTY`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_frame(
    ed: *mut KestrelEditor,
    first_row: usize,
    row_count: usize,
    width_points: f32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| frame_impl(ed, first_row, row_count, width_points, out))
}

/// Returns the additive `FrameInfo` metadata for the last
/// [`kestrel_frame`] call as one core-owned JSON object (issue #741,
/// docs/vim-folds.md §1.4/§10): `first_row`, `row_count`,
/// `total_display_rows`, `total_logical_lines`, `first_logical_line`,
/// `last_logical_line`, `anchored_first_row`, and one `rows` entry per
/// produced display row (`display_row`, `logical_line`, and `fold` =
/// null or `{hidden_lines, level, end_line}`). Before the first frame
/// it returns [`KestrelStatus::Ok`] with zeros, null logical lines and
/// an empty row list. Fields are additive only: existing keys keep
/// their names, order and meaning. On success the caller owns `*out`
/// and releases it with [`kestrel_string_free`]; a null `out` reports
/// [`KestrelStatus::InvalidArgument`], a null handle
/// [`KestrelStatus::NullHandle`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_frame_info(
    ed: *const KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable for one KestrelString.
        unsafe { *out = KestrelString::EMPTY };
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        let Ok(state) = (unsafe { state_ref(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let json = frame_info_json(state.editor.last_frame_info());
        let blob = owned_string(json.as_bytes());
        // SAFETY: `out` checked non-null above and writable per the contract.
        unsafe { *out = blob };
        KestrelStatus::Ok
    })
}

/// Whole-buffer composed display-row count at `width_points` (full
/// viewport width, gutter included; sanitised like [`kestrel_frame`]'s
/// argument), written to `out` (issue #741, docs/vim-folds.md §1.4).
/// Null `out` reports [`KestrelStatus::InvalidArgument`] and a null
/// handle [`KestrelStatus::NullHandle`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_display_row_count(
    ed: *mut KestrelEditor,
    width_points: f32,
    out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable for one usize.
        unsafe { *out = 0 };
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let count = state.editor.display_row_count(width_points);
        // SAFETY: checked non-null above and writable per the contract.
        unsafe { *out = count };
        KestrelStatus::Ok
    })
}

/// Maps composed display row `row` to its logical buffer line at
/// `width_points` (full viewport width, gutter included; sanitised like
/// [`kestrel_frame`]'s argument), written to `out` (issue #741,
/// docs/vim-folds.md §1.4). Out-of-bounds rows report
/// [`KestrelStatus::OutOfRange`] with `*out` zeroed; null `out`
/// reports [`KestrelStatus::InvalidArgument`] and a null handle
/// [`KestrelStatus::NullHandle`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_logical_line_for_display_row(
    ed: *mut KestrelEditor,
    width_points: f32,
    row: usize,
    out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable for one usize.
        unsafe { *out = 0 };
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        match state.editor.logical_line_for_display_row(row, width_points) {
            Some(line) => {
                // SAFETY: checked non-null above and writable per the contract.
                unsafe { *out = line };
                KestrelStatus::Ok
            }
            None => KestrelStatus::OutOfRange,
        }
    })
}

/// Maps logical buffer line `line` to its composed display row at
/// `width_points` (full viewport width, gutter included; sanitised like
/// [`kestrel_frame`]'s argument), written to `out` (issue #741,
/// docs/vim-folds.md §1.4). A hidden line maps to its enclosing closed
/// fold's header row. Out-of-bounds lines report
/// [`KestrelStatus::OutOfRange`] with `*out` zeroed; null `out`
/// reports [`KestrelStatus::InvalidArgument`] and a null handle
/// [`KestrelStatus::NullHandle`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_display_row_for_logical_line(
    ed: *mut KestrelEditor,
    width_points: f32,
    line: usize,
    out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable for one usize.
        unsafe { *out = 0 };
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        match state
            .editor
            .display_row_for_logical_line(line, width_points)
        {
            Some(row) => {
                // SAFETY: checked non-null above and writable per the contract.
                unsafe { *out = row };
                KestrelStatus::Ok
            }
            None => KestrelStatus::OutOfRange,
        }
    })
}

/// Applies one editor-owned fold action at 0-based logical buffer line
/// `line` (clamped to the buffer; a hidden line targets its enclosing
/// closed fold's header, docs/vim-folds.md §1.4/§3.4). `action` is the
/// [`FoldAction::as_str`] spelling shared with the `fold` effect JSON:
/// `close`, `open`, `toggle`, `close_recursive`, `open_recursive`,
/// `toggle_recursive`, `open_at_cursor`, `update`, `reset`, `fold_more`,
/// `fold_less`, `close_all`, `open_all`; an unknown spelling reports
/// [`KestrelStatus::InvalidArgument`]. `count < 0` means no count;
/// non-negative counts are clamped into a nonzero count (`0` becomes
/// `1`). This is the non-Vim command path for menus, gutter clicks and
/// keymap commands. A null `action` reports
/// [`KestrelStatus::NullString`], invalid UTF-8
/// [`KestrelStatus::InvalidUtf8`], and a null handle
/// [`KestrelStatus::NullHandle`]; on error the editor is unchanged.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `action` a valid
/// NUL-terminated UTF-8 string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_fold_action(
    ed: *mut KestrelEditor,
    action: *const c_char,
    line: usize,
    count: i64,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `action` is NUL-terminated or null.
        let Ok(bytes) = (unsafe { c_str_bytes(action) }) else {
            return KestrelStatus::NullString;
        };
        let Ok(text) = utf8_text(bytes) else {
            return KestrelStatus::InvalidUtf8;
        };
        let Some(action) = parse_fold_action(text) else {
            return KestrelStatus::InvalidArgument;
        };
        let count = if count < 0 {
            None
        } else {
            let n = usize::try_from(count).unwrap_or(1).max(1);
            NonZeroUsize::new(n)
        };
        state.editor.apply_fold_action(action, line, count);
        KestrelStatus::Ok
    })
}

/// Installs programmatic manual fold ranges from 0-based inclusive line
/// pairs `start_rows[i]..=end_rows[i]` (issue #741, docs/vim-folds.md
/// §1.4/§2.2). Byte anchors are derived from the buffer's line starts
/// and passed through `Editor::set_fold_ranges`, which normalises,
/// laminarises and drops single-line/empty ranges. While manual ranges
/// are installed, syntax fold refreshes are a no-op (manual precedence)
/// until the next grammar `kestrel_editor_set_language`, a `count == 0`
/// clear, or reseed; this export does not clear `syntax_language`,
/// highlighting or the syntax session. `count == 0` clears the manual
/// ranges (null arrays are fine) and returns the editor to
/// syntax-driven folds on the next refresh. Null `start_rows` or
/// `end_rows` with `count > 0` reports
/// [`KestrelStatus::InvalidArgument`] and changes nothing; a null
/// handle reports [`KestrelStatus::NullHandle`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and when `count > 0`
/// both arrays must point at `count` readable `usize` rows.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_fold_ranges(
    ed: *mut KestrelEditor,
    start_rows: *const usize,
    end_rows: *const usize,
    count: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        if count == 0 {
            state.manual_folds = false;
            state.editor.clear_fold_ranges();
            state.folds_dirty = true;
            return KestrelStatus::Ok;
        }
        if start_rows.is_null() || end_rows.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `count` readable rows in each array.
        let starts = unsafe { std::slice::from_raw_parts(start_rows, count) };
        // SAFETY: caller guarantees `count` readable rows in each array.
        let ends = unsafe { std::slice::from_raw_parts(end_rows, count) };
        let mut ranges = Vec::with_capacity(count);
        {
            let buffer = state.editor.buffer();
            let line_count = buffer.line_count();
            for (&start_row, &end_row) in starts.iter().zip(ends.iter()) {
                let start_line = start_row.min(line_count.saturating_sub(1));
                let end_line = end_row.min(line_count.saturating_sub(1));
                let start_byte = buffer.char_to_byte(buffer.line_start_char(start_line));
                let end_char = buffer.line_range_char(end_line).end;
                // The byte anchor ends before the final line terminator
                // of a non-final line (matching kestrel-syntax ranges);
                // the buffer's last line ends at len_chars.
                let end_char = if end_line + 1 < line_count {
                    end_char.saturating_sub(1)
                } else {
                    end_char
                };
                ranges.push(kestrel_syntax::FoldRange {
                    start_byte,
                    end_byte: buffer.char_to_byte(end_char),
                    start_row: start_line,
                    end_row: end_line,
                });
            }
        }
        state.manual_folds = true;
        state.editor.set_fold_ranges(&ranges);
        KestrelStatus::Ok
    })
}

/// Pops the oldest queued [`KestrelEvent`] into `out`, or returns
/// [`KestrelStatus::NoEvent`] when the queue is empty. The shell polls
/// this once per frame until `NoEvent`. On success the caller owns
/// `(*out).message` and must release it exactly once with
/// [`kestrel_string_free`]; on error `*out` holds
/// the zeroed event and owns nothing. Null `out` reports
/// [`KestrelStatus::InvalidArgument`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelEvent` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_next_event(
    ed: *mut KestrelEditor,
    out: *mut KestrelEvent,
) -> KestrelStatus {
    guard_status(|| next_event_impl(ed, out))
}

/// Number of events currently queued, or 0 for a null handle / on panic.
///
/// # Safety
/// `ed` must be a live handle from `kestrel_editor_open`, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_pending_events(ed: *const KestrelEditor) -> usize {
    guard(|| {
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        unsafe { state_ref(ed) }.map_or(0, |s| s.events.len())
    })
    .unwrap_or(0)
}

/// Replaces the selection with the single UTF-16 range
/// `anchor_utf16..head_utf16` (offsets clamp and snap per the module
/// docs, so stale UIKit coordinates are safe). Ends any IME
/// composition, keeping its text.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_selection_utf16(
    ed: *mut KestrelEditor,
    anchor_utf16: usize,
    head_utf16: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let buffer = state.editor.buffer();
        let anchor = buffer.utf16_to_char(anchor_utf16);
        let head = buffer.utf16_to_char(head_utf16);
        state.marked = None;
        let mut set = SelectionSet::default();
        set.add(Selection { anchor, head });
        match state.editor.handle(EditorCommand::SetSelections(set)) {
            Ok(_) => KestrelStatus::Ok,
            Err(kestrel_editor::EditError::SelectionOutOfBounds { .. }) => {
                KestrelStatus::OutOfRange
            }
        }
    })
}

/// Writes the primary (first) selection as UTF-16 offsets to
/// `anchor_out` / `head_out`. Non-null outs are zeroed first, so on
/// error they hold 0. A null out-pointer reports
/// [`KestrelStatus::InvalidArgument`]; an editor with no selections
/// likewise.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and each out-pointer
/// writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_selection_utf16(
    ed: *const KestrelEditor,
    anchor_out: *mut usize,
    head_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if !anchor_out.is_null() {
            // SAFETY: caller guarantees each non-null out is writable.
            unsafe { *anchor_out = 0 };
        }
        if !head_out.is_null() {
            // SAFETY: caller guarantees each non-null out is writable.
            unsafe { *head_out = 0 };
        }
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        let Ok(state) = (unsafe { state_ref(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        if anchor_out.is_null() || head_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        let Some(selection) = state.editor.selections().as_slice().first() else {
            return KestrelStatus::InvalidArgument;
        };
        let buffer = state.editor.buffer();
        // SAFETY: checked non-null above and writable per the contract.
        unsafe { *anchor_out = buffer.char_to_utf16(selection.anchor) };
        // SAFETY: checked non-null above and writable per the contract.
        unsafe { *head_out = buffer.char_to_utf16(selection.head) };
        KestrelStatus::Ok
    })
}

/// UTF-16 offset of a 1-based `line`/`col` in `buffer`, or `None`
/// when `line` is not ≥ 1. `col` counts Unicode scalar chars (the
/// units task [`Problem`](kestrel_tasks::Problem) columns carry —
/// see the tasks module docs), not UTF-16 units or bytes; `col <= 1`
/// is the line start. Line and column clamp to the document (and to
/// the line's end) exactly like the buffer index, so stale problem
/// coordinates after further edits are safe to jump with.
fn caret_offset_utf16_for_line_col(buffer: &Buffer, line: i32, col: i32) -> Option<usize> {
    if line < 1 {
        return None;
    }
    let line0 = (line as usize - 1).min(buffer.line_count().saturating_sub(1));
    let col1 = u32::try_from(col.max(1)).unwrap_or(1);
    Some(buffer.line_start_utf16(line0) + char_col_to_utf16(buffer, line0, col1))
}

/// Writes the UTF-16 offset of the 1-based problem-style `line`/`col`
/// (issue #512: jump-to-error after a task run) to `out`: `col`
/// counts Unicode scalar chars from the line start (`col <= 1` is
/// the line start, so a problem with no reported column jumps to
/// its line start when the shell passes 1 or -1). Out-of-range
/// lines/columns clamp to the document per the buffer index.
/// `line < 1` reports [`KestrelStatus::InvalidArgument`] with `*out`
/// zeroed; a null `out` likewise reports `InvalidArgument`.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out`
/// writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_offset_utf16_for_line_col(
    ed: *const KestrelEditor,
    line: i32,
    col: i32,
    out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if !out.is_null() {
            // SAFETY: caller guarantees a non-null out is writable.
            unsafe { *out = 0 };
        }
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        let Ok(state) = (unsafe { state_ref(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        let Some(offset) = caret_offset_utf16_for_line_col(state.editor.buffer(), line, col) else {
            return KestrelStatus::InvalidArgument;
        };
        // SAFETY: checked non-null above and writable per the contract.
        unsafe { *out = offset };
        KestrelStatus::Ok
    })
}

/// Places a caret at the 1-based problem-style `line`/`col` (issue
/// #512): the jump-to-error twin of
/// [`kestrel_editor_offset_utf16_for_line_col`] — same coordinate
/// units and clamping, replacing the selection with a single caret
/// there. Ends any IME composition, keeping its text, like
/// [`kestrel_editor_set_selection_utf16`]. Keeps logical-line
/// semantics and reveals that line first (opening any closed folds
/// covering it, docs/vim-folds.md §3.4/§4.6), so a programmatic jump
/// always lands on a visible line; `line < 1` reports
/// [`KestrelStatus::InvalidArgument`] and changes nothing.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_selection_line_col(
    ed: *mut KestrelEditor,
    line: i32,
    col: i32,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let buffer = state.editor.buffer();
        let Some(offset) = caret_offset_utf16_for_line_col(buffer, line, col) else {
            return KestrelStatus::InvalidArgument;
        };
        let caret = buffer.utf16_to_char(offset);
        let line0 = (line as usize - 1).min(buffer.line_count().saturating_sub(1));
        state.editor.reveal_line(line0);
        state.marked = None;
        let mut set = SelectionSet::default();
        set.add(Selection {
            anchor: caret,
            head: caret,
        });
        match state.editor.handle(EditorCommand::SetSelections(set)) {
            Ok(_) => KestrelStatus::Ok,
            Err(kestrel_editor::EditError::SelectionOutOfBounds { .. }) => {
                KestrelStatus::OutOfRange
            }
        }
    })
}

/// The reverse of [`caret_offset_utf16_for_line_col`] (issue #663):
/// the 1-based line and 1-based char column of a UTF-16 offset
/// (clamped/snapped like the buffer index, so an offset past the
/// end reports the document end and a mid-surrogate-pair offset
/// snaps down to its owning char). An offset exactly at a line
/// start reports that line at column 1.
fn caret_line_col_for_offset_utf16(buffer: &Buffer, offset_utf16: usize) -> (usize, usize) {
    let char_offset = buffer.utf16_to_char(offset_utf16);
    let point = buffer.char_to_point(char_offset);
    let col = char_offset - buffer.line_start_char(point.line) + 1;
    (point.line + 1, col)
}

/// Writes the 1-based line and 1-based char column of the UTF-16
/// offset `offset_utf16` to `out_line` / `out_col` (issue #663):
/// the reverse of [`kestrel_editor_offset_utf16_for_line_col`] /
/// [`kestrel_editor_set_selection_line_col`], in the same units
/// task [`Problem`](kestrel_tasks::Problem) coordinates and the
/// forward jump use, so the two directions round-trip. This is
/// what the shell needs for a status-bar `Ln N, Col M` readout
/// and for the caret line [`kestrel_tasks_run_plan_json`] takes,
/// without fetching the whole document to count lines itself.
/// Out-of-range offsets clamp to the document per the buffer
/// index. Both outs are zeroed on entry; a null out reports
/// [`KestrelStatus::InvalidArgument`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and both outs
/// writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_line_col_for_offset_utf16(
    ed: *const KestrelEditor,
    offset_utf16: usize,
    out_line: *mut usize,
    out_col: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        if !out_line.is_null() {
            // SAFETY: caller guarantees a non-null out is writable.
            unsafe { *out_line = 0 };
        }
        if !out_col.is_null() {
            // SAFETY: caller guarantees a non-null out is writable.
            unsafe { *out_col = 0 };
        }
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        let Ok(state) = (unsafe { state_ref(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        if out_line.is_null() || out_col.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        let (line, col) = caret_line_col_for_offset_utf16(state.editor.buffer(), offset_utf16);
        // SAFETY: checked non-null above and writable per the contract.
        unsafe {
            *out_line = line;
            *out_col = col;
        }
        KestrelStatus::Ok
    })
}

/// Parses one runner-shaped problem object back into a [`Problem`]
/// for [`EditorState::push_problems`]. Returns `None` on any
/// malformed field (the whole push then refuses). `kind`/`code`/
/// `context` are carried for completeness but `push_problems`
/// does not consume them; an absent or unrecognized `kind` maps
/// to `MatcherKind::Clang` rather than failing shell-built JSON.
fn problem_from_value(value: &serde_json::Value) -> Option<Problem> {
    let severity = match value["severity"].as_str()? {
        "error" => ProblemSeverity::Error,
        "warning" => ProblemSeverity::Warning,
        "note" => ProblemSeverity::Note,
        _ => return None,
    };
    let file = match &value["file"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    let coord = |field: &str| -> Option<Option<u32>> {
        match &value[field] {
            serde_json::Value::Null => Some(None),
            serde_json::Value::Number(n) => {
                n.as_u64().and_then(|n| u32::try_from(n).ok()).map(Some)
            }
            _ => None,
        }
    };
    let kind = match value["kind"].as_str() {
        Some("rust") => MatcherKind::Rust,
        Some("swift") => MatcherKind::Swift,
        Some("tsc") => MatcherKind::Tsc,
        Some("python") => MatcherKind::Python,
        Some("java") => MatcherKind::Java,
        _ => MatcherKind::Clang,
    };
    Some(Problem {
        severity,
        message: value["message"].as_str().unwrap_or_default().to_string(),
        file,
        line: coord("line")?,
        col: coord("col")?,
        code: value["code"].as_str().map(str::to_string),
        kind,
        context: Vec::new(),
    })
}

/// Queues runner problems as `Diagnostic` editor events (issue
/// #514): `problems_json` is the JSON array
/// [`kestrel_task_runner_problems`](crate::tasks::kestrel_task_runner_problems)
/// writes (or a finished summary's `problems`), `root` the
/// workspace root problem paths resolve against. Each problem
/// becomes one `Diagnostic` event (see
/// [`EditorState::push_problems`]): path resolved root-relative,
/// 1-based line/char-column converted to 0-based line + UTF-16
/// column — measured against this editor's buffer when the
/// resolved path matches the editor's filename
/// ([`kestrel_editor_set_filename`]), else the char-column
/// fallback. Drain with
/// [`kestrel_editor_next_event`]. Malformed JSON (not an array, a
/// bad severity/coordinate) is `InvalidArgument` and queues
/// nothing.
///
/// Bare stack-frame filenames (`Day15.java` from a JVM trace or a
/// Gradle JUnit line, issue #594) resolve against this editor's
/// own filename when it matches by file name — the runtime-error
/// in the file being edited needs no shell-supplied file list.
/// Frames naming *other* files need
/// [`kestrel_editor_push_problems_json_known`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported); the strings
/// must be valid NUL-terminated UTF-8 (or null, likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_push_problems_json(
    ed: *mut KestrelEditor,
    problems_json: *const c_char,
    root: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let (Some(text), Some(root)) = (
            (unsafe { required_string(problems_json) }).ok(),
            (unsafe { required_string(root) }).ok(),
        ) else {
            return if problems_json.is_null() || root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        queue_problems_json(state, &text, &root, &[])
    })
}

/// [`kestrel_editor_push_problems_json`] plus shell-supplied known
/// files for resolving bare filenames (issue #594):
/// `known_paths_json` is a JSON array of workspace path strings —
/// the same list the shell passes to
/// [`kestrel_tasks_run_plan_json`](crate::tasks::kestrel_tasks_run_plan_json)
/// (absolute entries strip `root`; relative entries are
/// root-relative as written). A bare problem file such as
/// `Day15Test.java` (Gradle JUnit console form) matches the first
/// known path with that file name. This editor's own filename is
/// consulted first, so a runtime frame in the file being edited
/// resolves even with an empty/null list. Null `known_paths_json`
/// means no shell-known files. Malformed JSON (either argument)
/// is `InvalidArgument` and queues nothing.
///
/// # Safety
/// Same contract as [`kestrel_editor_push_problems_json`], plus
/// `known_paths_json` valid NUL-terminated UTF-8 or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_push_problems_json_known(
    ed: *mut KestrelEditor,
    problems_json: *const c_char,
    root: *const c_char,
    known_paths_json: *const c_char,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle is reported by state_mut, not dereferenced.
        let Ok(state) = (unsafe { state_mut(ed) }) else {
            return KestrelStatus::NullHandle;
        };
        let (Some(text), Some(root)) = (
            (unsafe { required_string(problems_json) }).ok(),
            (unsafe { required_string(root) }).ok(),
        ) else {
            return if problems_json.is_null() || root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let known: Vec<PathBuf> = if known_paths_json.is_null() {
            Vec::new()
        } else {
            // SAFETY: caller guarantees the string contract.
            let Ok(known_text) = (unsafe { required_string(known_paths_json) }) else {
                return KestrelStatus::InvalidUtf8;
            };
            let parsed: Result<Vec<serde_json::Value>, _> = serde_json::from_str(&known_text);
            let Ok(entries) = parsed else {
                return KestrelStatus::InvalidArgument;
            };
            let mut paths = Vec::with_capacity(entries.len());
            for entry in &entries {
                let Some(path) = entry.as_str() else {
                    return KestrelStatus::InvalidArgument;
                };
                paths.push(PathBuf::from(path));
            }
            paths
        };
        queue_problems_json(state, &text, &root, &known)
    })
}

/// Parses `problems_json` and queues its `Diagnostic` events
/// (shared by the old and known-paths exports). `known_files` are
/// the shell-supplied candidates for bare-filename resolution;
/// this editor's own filename is prepended so the file being
/// edited wins a basename collision (#594).
fn queue_problems_json(
    state: &mut EditorState,
    text: &str,
    root: &str,
    known_files: &[PathBuf],
) -> KestrelStatus {
    let parsed: Result<Vec<serde_json::Value>, _> = serde_json::from_str(text);
    let Ok(entries) = parsed else {
        return KestrelStatus::InvalidArgument;
    };
    let mut problems = Vec::with_capacity(entries.len());
    for entry in &entries {
        match problem_from_value(entry) {
            Some(problem) => problems.push(problem),
            None => return KestrelStatus::InvalidArgument,
        }
    }
    // Measure columns against this editor's buffer only when the
    // resolved path names this editor's file. The stored editor
    // filename (issue #662) is authoritative so measurement
    // works with Vim off too; the bridge's name is the fallback
    // for a name set some other way.
    let buffer = state.editor.snapshot();
    let filename = state.filename.clone().or_else(|| {
        state
            .vim
            .as_ref()
            .and_then(|bridge| bridge.vim().filename())
            .map(str::to_string)
    });
    let buffer_for = |path: &str| -> Option<Buffer> {
        let name = filename.as_deref()?;
        // Symmetric suffix match (#773): the editor filename
        // may be the longer form (absolute path vs the
        // root-relative resolved problem path) or the shorter
        // one (bare basename from `:e Day15.java` vs a
        // dir-carrying problem path). Either way the basename
        // agreement means "this editor's file" for column
        // measurement purposes.
        let by_path_suffix = format!("/{path}");
        let by_name_suffix = format!("/{name}");
        (name == path || name.ends_with(&by_path_suffix) || path.ends_with(&by_name_suffix))
            .then(|| buffer.clone())
    };
    // The editor's own file is the first bare-name candidate
    // (#594): a stack frame naming the file being edited resolves
    // with no shell file list at all.
    let mut known: Vec<PathBuf> = Vec::with_capacity(known_files.len() + 1);
    if let Some(name) = &filename {
        known.push(PathBuf::from(name));
    }
    known.extend(known_files.iter().cloned());
    state.push_problems(&problems, root, &known, &buffer_for);
    KestrelStatus::Ok
}

/// Writes the editor's full text as a core-owned [`KestrelString`] to
/// `out` (save/export path). Same ownership and error rules as
/// `kestrel_buffer_text`: on entry `*out` is zeroed, and on success the
/// caller owns the bytes and must free them once with
/// [`kestrel_string_free`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_text(
    ed: *const KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| text_impl(ed, out))
}

/// Opens an editor over raw file `bytes` (issue #342), decoding
/// through `Buffer::load`: a BOM is stripped from the text and
/// remembered, UTF-16 LE/BE (BOM or heuristic) is detected, line
/// endings are preserved verbatim and classified, and invalid bytes
/// become U+FFFD — content is never an error. `len == 0` (including
/// a null `data`) opens an empty document. Returns null for a null
/// `data` with non-zero `len`, or on panic. Free with
/// [`kestrel_editor_close`].
///
/// Prefer this over [`kestrel_editor_open`] for file contents: the
/// C-string open truncates at the first interior NUL and folds a BOM
/// into the editable text.
///
/// # Safety
/// `data` must point at `len` readable bytes, or be null with
/// `len == 0`.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_open_bytes(
    data: *const u8,
    len: usize,
) -> *mut KestrelEditor {
    guard(|| open_bytes_impl(data, len)).unwrap_or(std::ptr::null_mut())
}

/// Writes the editor's contents as encoded file bytes to `out`
/// (issue #342, the save/save-as path): the encoding and BOM the
/// buffer was loaded (or last reseeded) with, and line endings
/// verbatim. Same ownership and error rules as
/// [`kestrel_editor_text`]: on entry `*out` is zeroed; on success the
/// caller owns the bytes and frees them once with
/// [`kestrel_string_free`]. The bytes are binary (UTF-16 included),
/// not valid UTF-8 in general.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_save_bytes(
    ed: *const KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| save_bytes_impl(ed, out))
}

/// Reseeds the editor from raw file `bytes` after the file changed
/// on disk while open (issue #342; external edit, formatter,
/// `git checkout`). Decoding matches [`kestrel_editor_open_bytes`].
/// Selections carry over clamped into the new text, any IME
/// composition ends, undo history resets, and a
/// [`KestrelEventKind::BufferChanged`] event is queued iff the text
/// changed (an encoding-only change with identical text still swaps
/// the load metadata, so a later save uses the new encoding, but
/// queues nothing). The indent language and Vim enablement survive;
/// an enabled Vim bridge reseeds its snapshot on its next feed.
///
/// Reports [`KestrelStatus::InvalidArgument`] for a null `data` with
/// non-zero `len` (editor unchanged), [`KestrelStatus::NullHandle`]
/// for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `data` must
/// point at `len` readable bytes (or be null with `len == 0`, which
/// reseeds to an empty document).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_replace_bytes(
    ed: *mut KestrelEditor,
    data: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| replace_bytes_impl(ed, data, len))
}

/// Writes whether the buffer content differs from the saved state
/// (1 dirty, 0 clean) to `out` (issue #450): edits — typed, pasted,
/// undone/redone, or applied through the Vim bridge — dirty the
/// editor; [`kestrel_editor_mark_saved`], a successful
/// `kestrel_editor_save_to_path`, and undoing back to the exact saved
/// content clean it again. `*out` is zeroed first, so on error it
/// holds 0. Reports [`KestrelStatus::InvalidArgument`] for a null
/// `out`, [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out`
/// writable for one `i32` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_is_dirty(
    ed: *const KestrelEditor,
    out: *mut i32,
) -> KestrelStatus {
    guard_status(|| is_dirty_impl(ed, out))
}

/// Records the current buffer content as the saved state
/// (issue #450): call after durably writing [`kestrel_editor_save_bytes`]
/// output yourself. (Save-to-path does this for you.) Afterwards
/// [`kestrel_editor_is_dirty`] reports clean until the content
/// diverges again. When a save capture is pending (issue #642), the
/// mark only adopts while the live buffer still matches the captured
/// content — an edit that landed while the shell wrote the captured
/// bytes keeps the editor dirty instead of reading falsely clean.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_mark_saved(ed: *mut KestrelEditor) -> KestrelStatus {
    guard_status(|| mark_saved_impl(ed))
}

/// Classifies the file on disk against the saved state and the live
/// buffer (issue #450), writing the verdict to `out`: pass the
/// file's current on-disk bytes (any encoding — comparison is over
/// serialized bytes), or a **null** `disk_bytes` when the file is
/// missing/deleted ([`KestrelExternalChange::Deleted`]). An
/// empty-but-present file passes a valid pointer with `len == 0`.
/// `*out` resets to `Unchanged` first, so on error it holds 0.
/// Reports [`KestrelStatus::InvalidArgument`] for a null `out`,
/// [`KestrelStatus::NullHandle`] for a null editor. On error the
/// editor is untouched; classification never mutates either side.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `disk_bytes`
/// must point at `len` readable bytes when non-null, and `out`
/// writable for one [`KestrelExternalChange`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_check_external(
    ed: *const KestrelEditor,
    disk_bytes: *const u8,
    len: usize,
    out: *mut KestrelExternalChange,
) -> KestrelStatus {
    guard_status(|| check_external_impl(ed, disk_bytes, len, out))
}

/// Atomically saves the editor to `path` (issue #452): serializes via
/// `Buffer::to_bytes` (original encoding/BOM/line endings), writes it
/// through `LocalFs::write_atomic` rooted at the path's parent
/// (sibling temp file + fsync + rename; existing permissions
/// preserved; a symlink at `path` is replaced itself, never written
/// through), then marks the editor saved
/// ([`kestrel_editor_is_dirty`] reads clean). Relative paths resolve
/// against the process's current directory. A failed save changes
/// nothing: no file is left torn and the dirty state is unchanged.
///
/// Reports [`KestrelStatus::IoError`] when the parent directory does
/// not exist, the target is a directory, or the write fails;
/// [`KestrelStatus::InvalidArgument`] for an empty path or one with
/// no file name (`"/"`, `".."`, trailing slash);
/// [`KestrelStatus::NullString`] / [`KestrelStatus::InvalidUtf8`] for a
/// null / non-UTF-8 `path`; [`KestrelStatus::NullHandle`] for a null
/// editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `path` a
/// valid NUL-terminated UTF-8 string (or null, likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_save_to_path(
    ed: *mut KestrelEditor,
    path: *const c_char,
) -> KestrelStatus {
    guard_status(|| save_to_path_impl(ed, path, false))
}

/// Like [`kestrel_editor_save_to_path`], but refuses to overwrite
/// raced external changes (issue #510): before writing, the target
/// is re-read and classified against the editor's saved fingerprint
/// and live buffer; when the disk moved to content that is neither
/// (external-only change or conflict), the save reports
/// [`KestrelStatus::IoError`] and writes nothing — the shell should
/// prompt (reload / keep mine / merge) via
/// [`kestrel_editor_check_external`] instead of clobbering. A
/// missing target still saves (new file, or recreating a deleted
/// one). Use this for regular saves to the editor's own path; use
/// the plain variant for a shell-confirmed Save-As overwrite.
///
/// The guard shrinks the check-then-save window from a shell
/// round-trip to one local read+write; it cannot eliminate the
/// theoretical race with a writer landing between the re-read and
/// the rename.
///
/// All other behaviour and error reporting match
/// [`kestrel_editor_save_to_path`].
///
/// # Safety
/// Same contract as [`kestrel_editor_save_to_path`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_save_to_path_guarded(
    ed: *mut KestrelEditor,
    path: *const c_char,
) -> KestrelStatus {
    guard_status(|| save_to_path_impl(ed, path, true))
}

/// Writes the buffer's load metadata as a JSON object to `out`
/// (issue #452; caller frees with [`kestrel_string_free`], errors
/// zero `*out`): `encoding` (`"utf8"` / `"utf16le"` / `"utf16be"` /
/// `"utf32le"` / `"utf32be"`),
/// `had_bom`, `replacement_count` (U+FFFD substitutions made while
/// loading — warn before saving bakes them in),
/// `encoding_low_confidence` (BOM-less UTF-16 heuristic on weak
/// evidence), `line_ending` of the *current* text (`"lf"` / `"crlf"`
/// / `"cr"` / `"mixed"` / `"none"`), `source_bytes`, `is_large_file`,
/// and `binary` (source looked like binary data — NUL bytes in a
/// UTF-8 stream, issue #508; warn or refuse rather than saving
/// lossy replacements over it). Reports [`KestrelStatus::InvalidArgument`] for a
/// null `out`, [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` writable
/// for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_load_info(
    ed: *const KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| load_info_impl(ed, out))
}

/// Total UTF-16 code units in the document (`UITextInput` document
/// length), or 0 for a null handle / on panic.
///
/// # Safety
/// `ed` must be a live handle from `kestrel_editor_open`, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_len_utf16(ed: *const KestrelEditor) -> usize {
    guard(|| {
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        unsafe { state_ref(ed) }.map_or(0, |s| s.editor.buffer().len_utf16())
    })
    .unwrap_or(0)
}

/// Enables (`enabled != 0`) or disables Vim mode on an editor
/// (issue #205). Enabling seeds the Vim engine from the editor's
/// current text + primary cursor; enabling an already-enabled
/// editor is a no-op (engine state is kept). Disabling drops the
/// engine; the editor text/selections already reflect every feed.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_vim_enabled(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| vim_set_enabled_impl(ed, enabled))
}

/// Whether Vim mode is currently enabled on the editor (1/0); 0 for
/// a null handle or on panic.
///
/// # Safety
/// `ed` must be a live handle from `kestrel_editor_open`, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_enabled(ed: *const KestrelEditor) -> i32 {
    guard(|| {
        // SAFETY: null handle is reported by state_ref, not dereferenced.
        unsafe { state_ref(ed) }.map_or(0, |s| i32::from(s.vim.is_some()))
    })
    .unwrap_or(0)
}

/// Enables (`enabled != 0`) or disables soft wrapping on the editor
/// (issue #519). Enabling takes effect on the next
/// [`kestrel_frame`] (the wrap map builds at that viewport's width);
/// disabling drops it immediately. The Vim path needs no shell
/// call: `<leader>uw` / `:set wrap` sync through the bridge.
/// Reports [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_wrap_enabled(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| set_display_option_impl(ed, enabled, DisplayOption::Wrap))
}

/// Shows (`enabled != 0`) or hides the line-number gutter on the
/// editor (issue #519); takes effect on the next frame (the text
/// origin shifts by the gutter width). Reports
/// [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_show_gutter(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| set_display_option_impl(ed, enabled, DisplayOption::ShowGutter))
}

/// Sets absolute gutter numbers (Vim `number`, issue #519): with
/// relative numbers on, the cursor line shows its absolute number
/// when this is set and `0` when it is clear. Reports
/// [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_absolute_line_numbers(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| set_display_option_impl(ed, enabled, DisplayOption::AbsoluteLineNumbers))
}

/// Sets relative gutter numbers (Vim `relativenumber`, issue
/// #519): lines other than the cursor line show their distance
/// from it. Takes effect on the next frame. Reports
/// [`KestrelStatus::NullHandle`] for a null editor.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_relative_line_numbers(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| set_display_option_impl(ed, enabled, DisplayOption::RelativeLineNumbers))
}

/// Feeds one Vim notation sequence (`"dw"`, `"ciwbye<Esc>"`, `"."`)
/// through the bridge onto the editor (issue #205): the resulting
/// text change is applied as one undo transaction per feed
/// (insert-mode typing fed key by key groups like typed input),
/// selections follow the Vim cursor/visual segments, and a
/// [`KestrelEventKind::BufferChanged`] event is queued iff the
/// editor buffer text changed during the feed. Feeding ends any
/// IME composition (its text stays).
///
/// Engine effects (`:w`, messages, shell commands, unconsumed
/// keys) are retained for [`kestrel_editor_vim_effects`]; the shell
/// reads mode/cursor through [`kestrel_editor_vim_mode`] and the
/// selection exports.
///
/// Returns [`KestrelStatus::Unconsumed`] (issue #352) when the
/// feed applied but its last key was not consumed by the engine —
/// an unmapped Ctrl key in Insert/Replace mode, which the shell
/// may handle itself (it also rides the retained effects as an
/// `unconsumed_key` item). Returns
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled,
/// [`KestrelStatus::NullString`] for a null `notation`, and
/// [`KestrelStatus::InvalidUtf8`] for non-UTF-8 bytes; on any
/// error the editor is untouched.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `notation` a
/// valid NUL-terminated string (or null, likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_feed(
    ed: *mut KestrelEditor,
    notation: *const c_char,
) -> KestrelStatus {
    guard_status(|| vim_feed_impl(ed, notation))
}

/// Writes the current Vim mode code (see `kestrel_vim::Mode::as_i32`:
/// 0 normal, 1 insert, 2 visual, 3 visual-line, 4 visual-block,
/// 5 select, 6 select-line, 7 select-block, 8 replace) to `out`.
/// `*out` is zeroed first, so on error it holds 0. Reports
/// [`KestrelStatus::InvalidArgument`] for a null `out` or when Vim
/// mode is disabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out`
/// writable for one `i32` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_mode(
    ed: *const KestrelEditor,
    out: *mut i32,
) -> KestrelStatus {
    guard_status(|| vim_mode_impl(ed, out))
}

/// Sets the language whose auto-indent [`KestrelCommand::InsertNewline`]
/// follows (issue #343): newline then indents one level after an
/// opener-ended line and dedents before a closer, using the
/// language's default indent unit (see
/// `kestrel_syntax::indent::IndentOptions::for_language`).
///
/// `language_code` is a stable ABI discriminant: `-1` clears the
/// language (plain copy-the-line's-indent behaviour, the default);
/// otherwise `0` Swift, `1` Blood, `2` Rust, `3` C++, `4` C,
/// `5` Python, `6` TypeScript, `7` TSX, `8` Java. Any other code
/// reports [`KestrelStatus::InvalidArgument`] and changes nothing.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_indent_language(
    ed: *mut KestrelEditor,
    language_code: i32,
) -> KestrelStatus {
    guard_status(|| set_indent_language_impl(ed, language_code))
}

/// Like [`kestrel_editor_set_indent_language`], with explicit indent
/// units from the shell's tab settings: `use_tabs != 0` indents with
/// one tab per level, `use_tabs == 0` uses the language default.
/// `language_code == -1` clears the language (`use_tabs` ignored);
/// unknown codes report [`KestrelStatus::InvalidArgument`] and change
/// nothing. When the file's own indent style disagrees with the unit,
/// the file's style wins for the added/removed level (issue #344).
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_indent_options(
    ed: *mut KestrelEditor,
    language_code: i32,
    use_tabs: i32,
) -> KestrelStatus {
    guard_status(|| set_indent_options_impl(ed, language_code, use_tabs))
}

/// Installs syntax highlighting for the editor's document (issue
/// #329), so subsequent [`kestrel_frame`] glyph runs carry highlight
/// colours instead of the plain foreground.
///
/// `language` designates the grammar in any of these forms
/// (case-insensitive): a path (`"src/Day01.java"`), a bare file
/// extension with or without the leading dot (`"java"`, `".rs"`), or
/// a display name (`"Java"`, `"C++"`, `"TypeScript"`). Every language
/// in the builtin registry is supported (Java, Rust, Swift, C, C++,
/// Python, TypeScript, TSX).
///
/// Clearing to plain text (issue #469): an explicit no-language
/// designator — `""` (empty or whitespace-only), `"none"`, `"text"`,
/// `"plain-text"` (also `"plaintext"` / `"plain_text"` / `"txt"`),
/// case-insensitive — or a path/dotted file designator with no
/// grammar (`"inputs/day15.txt"`, `"data.json"`, `".txt"`) clears
/// any installed language and highlights (manual spans included)
/// and disables language-aware indent, reporting
/// [`KestrelStatus::Ok`], so the shell can call this unconditionally
/// on open-file. Bare designators with no grammar — unknown names,
/// `"blood"`, `"json"`, `"markdown"` — report
/// [`KestrelStatus::InvalidArgument`] and leave any previously
/// installed highlights untouched. Null `language` reports
/// [`KestrelStatus::NullString`], non-UTF-8 bytes
/// [`KestrelStatus::InvalidUtf8`].
///
/// Highlighting installs lazily with the Kestrel Night theme
/// (issue #407): the first [`kestrel_frame`] after this call parses
/// the document, and colours the frame's viewport (plus a margin);
/// buffer-changing edits are then applied as incremental reparses
/// on the next frame, and scrolling outside the coloured range
/// re-highlights from the cached tree — a frame never re-highlights
/// the whole document. It also enables language-aware newline
/// indent. Installing a language replaces any manual spans from
/// [`kestrel_editor_set_highlights`]; installing manual spans
/// replaces the language (see that export).
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `language` a
/// valid NUL-terminated string (or null, likewise reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_language(
    ed: *mut KestrelEditor,
    language: *const c_char,
) -> KestrelStatus {
    guard_status(|| set_language_impl(ed, language))
}

/// Installs manual highlight spans, replacing any language
/// highlighting (issue #329): subsequent [`kestrel_frame`] glyph
/// runs are coloured by `spans`, mirroring `Editor::set_highlights`
/// semantics with byte ranges converted to buffer chars in core.
///
/// `spans` points at `count` [`KestrelHighlightSpan`]s (byte range +
/// packed `0xRRGGBBAA` colour). Empty, reversed, and stale
/// (past-end) spans are dropped; overlapping spans resolve
/// last-wins per glyph, exactly as installed Rust-side spans do.
/// `count == 0` clears highlighting (a null `spans` is accepted
/// then); a null `spans` with `count > 0` reports
/// [`KestrelStatus::InvalidArgument`] and leaves prior highlights
/// untouched. Manual spans are *not* refreshed after edits — they
/// colour whatever glyphs now sit under their ranges until replaced
/// or a [`kestrel_editor_set_language`] call reinstalls automatic
/// highlighting.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `spans` must
/// point at `count` readable [`KestrelHighlightSpan`]s (or be null
/// with `count == 0`, which clears).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_highlights(
    ed: *mut KestrelEditor,
    spans: *const KestrelHighlightSpan,
    count: usize,
) -> KestrelStatus {
    guard_status(|| set_highlights_impl(ed, spans, count))
}

/// Finds the next match of `pattern` at or after the primary
/// selection's head and moves the selection onto it (issue #468).
///
/// On return `found_out` is 1 and `start_utf16_out` /
/// `end_utf16_out` hold the match's UTF-16 range; when there is no
/// match (and `wrap` is zero) `found_out` is 0, the outs are zero,
/// the selection is unchanged, and the status is still
/// [`KestrelStatus::Ok`] — "no match" is a result, not an error.
/// With `wrap` nonzero the search continues from the top of the
/// buffer. Searching from the selection head means repeating the
/// call steps through successive matches. All outs are zeroed
/// first, so every error leaves them 0. An empty `pattern`, or a
/// `pattern` that does not compile with `options.regex` set,
/// reports [`KestrelStatus::InvalidPattern`] and changes nothing.
/// Ends any IME composition, like an explicit command.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `pattern` a
/// valid NUL-terminated string (or null, reported), and each out
/// writable for one `i32` / `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_find_next(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    wrap: i32,
    found_out: *mut i32,
    start_utf16_out: *mut usize,
    end_utf16_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        find_step_impl(
            ed,
            pattern,
            options,
            wrap,
            false,
            found_out,
            start_utf16_out,
            end_utf16_out,
        )
    })
}

/// Finds the previous match of `pattern` — the last match starting
/// before the primary selection's start — and moves the selection
/// onto it (issue #468). The mirror of
/// [`kestrel_editor_find_next`]: same outs (match UTF-16 range,
/// `found_out` 1/0), same wrap and error rules; with `wrap` nonzero
/// the search continues from the end of the buffer.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `pattern` a
/// valid NUL-terminated string (or null, reported), and each out
/// writable for one `i32` / `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_find_prev(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    wrap: i32,
    found_out: *mut i32,
    start_utf16_out: *mut usize,
    end_utf16_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| {
        find_step_impl(
            ed,
            pattern,
            options,
            wrap,
            true,
            found_out,
            start_utf16_out,
            end_utf16_out,
        )
    })
}

/// Writes the number of matches of `pattern` in the editor under
/// `options` to `count_out` (issue #468): 0 is a valid count, not an
/// error. The selection and buffer are untouched and no event is
/// queued — this is the Cmd-F "3 of 12" counter's data source,
/// together with the current match index the shell derives from
/// [`kestrel_editor_find_next`] / [`kestrel_editor_find_prev`].
/// `count_out` is zeroed first, so every error leaves it 0. An
/// empty `pattern`, or a `pattern` that does not compile with
/// `options.regex` set, reports [`KestrelStatus::InvalidPattern`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `pattern` a
/// valid NUL-terminated string (or null, reported), and `count_out`
/// writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_find_count(
    ed: *const KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    count_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| find_count_impl(ed, pattern, options, count_out))
}

/// Replaces the next occurrence of `pattern` at or after the primary
/// selection's start with `replacement` (issue #468), wrapping to the
/// first occurrence when `wrap` is nonzero, and writes 1 (replaced)
/// or 0 (no match) to `replaced_out`. The replacement is one undo
/// step in the editor's undo tree — undo restores the text and the
/// selections from before the call — searching from the start
/// means a selection left on a match by
/// [`kestrel_editor_find_next`] is itself replaced — the cursor
/// lands just past the inserted text (read it back with
/// [`kestrel_editor_selection_utf16`]), and a buffer-changed event
/// is queued exactly when the text changed. For regex patterns the
/// replacement expands captures (`$1`, `${name}`, `$$`); for
/// literal patterns it is inserted verbatim (an empty replacement
/// deletes the match). `replaced_out` is zeroed first, so every
/// error leaves it 0. An empty `pattern`, or a `pattern` that does
/// not compile with `options.regex` set, reports
/// [`KestrelStatus::InvalidPattern`] and changes nothing. Ends any
/// IME composition on success, like an explicit command.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `pattern` and
/// `replacement` valid NUL-terminated strings (or null, reported),
/// and `replaced_out` writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_replace_next(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    replacement: *const c_char,
    wrap: i32,
    replaced_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| replace_next_impl(ed, pattern, options, replacement, wrap, replaced_out))
}

/// Replaces every occurrence of `pattern` with `replacement`
/// (issue #468) and writes how many matches were replaced to
/// `replaced_out` (0 when there were none — still
/// [`KestrelStatus::Ok`], with buffer and selections untouched and
/// no undo step recorded). The whole replace-all is one undo step
/// in the editor's undo tree — a single undo restores the original
/// text and the pre-replace selections — and queues a
/// buffer-changed event exactly when the text changed. One
/// collapsed cursor is left just past each inserted text (the
/// multi-cursor edit path's usual aftermath; the shell can collapse
/// it with [`kestrel_editor_set_selection_utf16`] if it wants a
/// single caret). Expansion, error, and composition rules match
/// [`kestrel_editor_replace_next`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `pattern` and
/// `replacement` valid NUL-terminated strings (or null, reported),
/// and `replaced_out` writable for one `usize` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_replace_all(
    ed: *mut KestrelEditor,
    pattern: *const c_char,
    options: KestrelFindOptions,
    replacement: *const c_char,
    replaced_out: *mut usize,
) -> KestrelStatus {
    guard_status(|| replace_all_impl(ed, pattern, options, replacement, replaced_out))
}

/// Loads an `.ideavimrc` text into the editor's Vim engine (options,
/// mappings, plugin gates), replacing the shipped default loaded by
/// [`kestrel_editor_set_vim_enabled`], and writes the loader
/// diagnostics as a JSON array (`[{"line", "message"}]`, empty for a
/// clean file) to `out`. `*out` is zeroed first, so on error it holds
/// [`KestrelString::EMPTY`]. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled or
/// `out` is null.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), `text` must be a
/// valid NUL-terminated string (or null, reported), and `out` must be
/// writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_load_ideavimrc(
    ed: *mut KestrelEditor,
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_load_ideavimrc_impl(ed, text, out))
}

/// Reloads the shipped `.ideavimrc` into the editor's Vim engine,
/// replacing whatever configuration is currently loaded, and writes
/// the loader diagnostics as a JSON array (`[{"line", "message"}]`,
/// empty for a clean file) to `out`. `*out` is zeroed first, so on
/// error it holds [`KestrelString::EMPTY`]. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled or
/// `out` is null. Mirrors
/// [`crate::vim::kestrel_vim_load_shipped_ideavimrc`] on the
/// standalone handle; enabling Vim already loads the shipped config
/// once, so this is the explicit reset-to-shipped after a
/// shell-supplied config was loaded via
/// [`kestrel_editor_vim_load_ideavimrc`].
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` must be
/// writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_load_shipped_ideavimrc(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_load_shipped_ideavimrc_impl(ed, out))
}

/// Drains the effects of the most recent [`kestrel_editor_vim_feed`]
/// as a JSON array (the same shape as `kestrel_vim_feed`'s out
/// parameter: `{"kind":"command","id":…}`, `{"kind":"message",…}`,
/// `{"kind":"write",…}`, `{"kind":"quit"}`, …) and clears them, so
/// a second call returns `[]`. This is how the shell learns the
/// command ids, stub messages and ex file effects a feed produced
/// (#306). `*out` is zeroed first, so on error it holds
/// [`KestrelString::EMPTY`]. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled or
/// `out` is null.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` must be
/// writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_effects(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_effects_impl(ed, out))
}

/// Writes the Vim status JSON for the status line — the same shape
/// as [`crate::vim::kestrel_vim_status`] (mode, cursor, modified,
/// pending operator/count, search input + incsearch preview, ex
/// input, visual selections, pending mapping, show-mode/cmd,
/// sneak/wrap/clock fields, which-key delay, and the additive
/// `options` object with number/relativenumber/wrap/scrolloff/
/// sidescrolloff/viewport_top/timeout/timeout_effective/timeoutlen/which_key;
/// `timeout_effective` is the InsertEnter-derived value, #461).
/// Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled
/// or `out` is null (#349).
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` must
/// be writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_status(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_status_impl(ed, out))
}

/// Writes which-key hints for the currently buffered mapping
/// prefix (leader-level hints when nothing is buffered) as a JSON
/// array — the same shape as
/// [`crate::vim::kestrel_vim_which_key_hints`]: `[{"name",
/// "keys_display", "description", "hidden": bool, "is_group":
/// bool, "next_key": string}]`. Empty when `which-key` is off or
/// no config declared hints. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled
/// or `out` is null (#349).
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` must
/// be writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_which_key_hints(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_which_key_hints_impl(ed, out))
}

/// Writes the pending easymotion labels (issue #473) as a JSON
/// array `[{"label": string, "offset": char offset}]` — the same
/// shape as [`crate::vim::kestrel_vim_easymotion_labels`] (and the
/// `easymotion_labels` field of [`kestrel_editor_vim_status`]).
/// Empty unless a label session is pending; the shell draws each
/// label at its offset and the next fed keypress resolves it.
/// Reports [`KestrelStatus::InvalidArgument`] when Vim mode is
/// disabled or `out` is null.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `out` must
/// be writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_easymotion_labels(
    ed: *mut KestrelEditor,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_easymotion_labels_impl(ed, out))
}

/// Begins an easymotion label session on the editor's Vim engine
/// (issue #473) and writes the offered labels JSON to `out`. Same
/// contracts as [`crate::vim::kestrel_vim_easymotion_begin`]:
/// `kind` 0 = two-char target, 1 = one-char; a pending operator
/// is captured; exactly one match jumps immediately, none leaves
/// the text untouched (both write `[]`). Reports
/// [`KestrelStatus::InvalidArgument`] for an unknown kind, a
/// wrong-length target, Vim disabled, or null `out`.
///
/// # Safety
/// `ed` must be a live handle (or null, reported); `target` must
/// be a valid NUL-terminated string (or null, reported); `out`
/// must be writable for one [`KestrelString`] (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_easymotion_begin(
    ed: *mut KestrelEditor,
    kind: i32,
    target: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| vim_easymotion_begin_impl(ed, kind, target, out))
}

/// Opts in/out of the easymotion label overlay on the editor's
/// Vim engine (issue #473): when enabled (nonzero), a typed
/// forward sneak gesture labels every match and waits for a label
/// keypress instead of landing on the first match (sneak must be
/// enabled for the typed gesture). The opt-in survives bridge
/// reseeds from external edits. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_easymotion_overlay(
    ed: *mut KestrelEditor,
    enabled: i32,
) -> KestrelStatus {
    guard_status(|| vim_set_easymotion_overlay_impl(ed, enabled))
}

/// Installs pasteboard callbacks for `clipboard=unnamedplus`
/// routing on the editor's Vim engine (null callbacks restore
/// the engine's in-memory clipboard). Same callback contracts
/// as [`crate::vim::kestrel_vim_set_clipboard_callbacks`]:
/// user-data pointers must stay valid while Vim mode is
/// enabled on this editor (disabling Vim drops the bridge and
/// its callbacks), callbacks run on the feeding thread, and
/// without `unnamedplus` in force they are dormant. The
/// installed backend survives bridge reseeds from external
/// edits (#350). Reports [`KestrelStatus::InvalidArgument`]
/// when Vim mode is disabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported); callbacks
/// must be valid C callbacks (or null) honouring the
/// [`crate::vim::KestrelVimClipboardGetCallback`] /
/// [`crate::vim::KestrelVimClipboardSetCallback`] contracts.
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_clipboard_callbacks(
    ed: *mut KestrelEditor,
    get: crate::vim::KestrelVimClipboardGetCallback,
    get_user_data: *mut c_void,
    set: crate::vim::KestrelVimClipboardSetCallback,
    set_user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| vim_set_clipboard_callbacks_impl(ed, get, get_user_data, set, set_user_data))
}

/// Like [`kestrel_editor_vim_feed`], but sets the Vim engine clock
/// to `at_ms` (the shell's monotonic input timestamp) first, so
/// mapping timeouts (`timeoutlen`) apply (#307). Pair with
/// [`kestrel_editor_vim_poll_at`] to expire pending sequences.
/// Reports [`KestrelStatus::Unconsumed`] exactly like
/// [`kestrel_editor_vim_feed`](#352).
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `notation`
/// must be a valid NUL-terminated string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_feed_at(
    ed: *mut KestrelEditor,
    notation: *const c_char,
    at_ms: u64,
) -> KestrelStatus {
    guard_status(|| vim_feed_at_impl(ed, notation, at_ms))
}

/// Advances the Vim engine clock to `at_ms`, expiring a pending
/// mapping whose `timeoutlen` elapsed, and queues a
/// buffer-changed event if the expiry changed the text (#307).
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_poll_at(
    ed: *mut KestrelEditor,
    at_ms: u64,
) -> KestrelStatus {
    guard_status(|| vim_poll_at_impl(ed, at_ms))
}

/// Names the editor's file (issue #662): the shell calls this on
/// open-file, with Vim on or off. The name is stored on the editor
/// independent of the Vim bridge, so it survives Vim off/on
/// toggles; when Vim is (or later becomes) enabled it seeds the
/// bridge's filename (commentstring/shiftwidth derivation,
/// commentary `gcc`/`gc`, `%`). Independently of Vim, it is what
/// [`kestrel_editor_push_problems_json`] matches resolved problem
/// paths against when measuring columns against this buffer.
/// Reports [`KestrelStatus::NullString`] for a null `name` and
/// [`KestrelStatus::InvalidUtf8`] for non-UTF-8 bytes; on any error
/// the previously stored name (if any) is kept.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `name` must
/// be a valid NUL-terminated string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_set_filename(
    ed: *mut KestrelEditor,
    name: *const c_char,
) -> KestrelStatus {
    guard_status(|| editor_set_filename_impl(ed, name))
}

/// Sets the buffer filename on the editor's Vim engine, deriving
/// its commentstring (used by commentary `gcc`/`gc`) from the
/// extension (#307). Since issue #662 this shares the editor-owned
/// store with [`kestrel_editor_set_filename`]: it succeeds with Vim
/// disabled too, and the stored name is applied to the bridge when
/// Vim is enabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `name` must
/// be a valid NUL-terminated string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_filename(
    ed: *mut KestrelEditor,
    name: *const c_char,
) -> KestrelStatus {
    guard_status(|| vim_set_filename_impl(ed, name))
}

/// Sets the workspace root on the editor's Vim engine, used to
/// resolve `gf` file names when the buffer filename has no
/// directory component (#531). An empty string clears it.
/// Reports [`KestrelStatus::InvalidArgument`] when Vim mode is
/// disabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `root` must
/// be a valid NUL-terminated string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_workspace_root(
    ed: *mut KestrelEditor,
    root: *const c_char,
) -> KestrelStatus {
    guard_status(|| vim_set_workspace_root_impl(ed, root))
}

/// Sets the full-page line count for `<C-f>`/`<C-b>` (half-page
/// `<C-d>`/`<C-u>` use half of it), from the shell's viewport
/// height. The engine clamps to at least 2. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled.
/// Call after enabling Vim (and after any ideavimrc load); the
/// value survives bridge reseeds (#348).
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_page_lines(
    ed: *mut KestrelEditor,
    lines: usize,
) -> KestrelStatus {
    guard_status(|| vim_set_page_lines_impl(ed, lines))
}

/// Sets the 0-based **logical** line at the top of the screen, which
/// `H`/`M`/`L` measure from (#528; issue #741, docs/vim-folds.md
/// §1.6/§10). Despite `kestrel_frame`'s display-row `first_row`, this
/// export keeps logical-line units: the shell must not pass a display
/// row here. A hidden line normalises to its enclosing closed fold's
/// header so `H`/`M`/`L` always start from a visible line.
/// `kestrel_frame` syncs this (and the page height) from the frame's
/// `FrameInfo` on every frame; call this to override between frames.
/// Reports [`KestrelStatus::InvalidArgument`] when Vim mode is
/// disabled.
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_viewport_top(
    ed: *mut KestrelEditor,
    line: usize,
) -> KestrelStatus {
    guard_status(|| vim_set_viewport_top_impl(ed, line))
}

/// Sets the soft-wrap width in columns used by `gj`/`gk` (and the
/// shipped `<expr>` `j`/`k` mappings when `wrap` is on), from the
/// shell's viewport width. 0 (the default) means lines are not
/// wrapped. Reports [`KestrelStatus::InvalidArgument`] when Vim
/// mode is disabled (#348).
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_wrap_width(
    ed: *mut KestrelEditor,
    columns: usize,
) -> KestrelStatus {
    guard_status(|| vim_set_wrap_width_impl(ed, columns))
}

/// Sets the `>`/`<` shift width in columns (the engine clamps to
/// 1..=1024), e.g. from the editor's indent settings. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled.
/// Note `load_ideavimrc` re-syncs shiftwidth from its `shiftwidth`
/// option (default 8), so call this after loading a config (#348).
///
/// # Safety
/// `ed` must be a live handle (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_shiftwidth(
    ed: *mut KestrelEditor,
    columns: usize,
) -> KestrelStatus {
    guard_status(|| vim_set_shiftwidth_impl(ed, columns))
}

/// Sets the commentstring used by commentary `gcc`/`gc{motion}`/
/// Visual `gc`, e.g. `"// %s"` or `"<!-- %s -->"`. An explicit value
/// wins over the filename-derived one from
/// [`kestrel_editor_vim_set_filename`]. Reports
/// [`KestrelStatus::InvalidArgument`] when Vim mode is disabled;
/// null `value` reports [`KestrelStatus::NullString`] (#348).
///
/// # Safety
/// `ed` must be a live handle (or null, reported), and `value`
/// must be a valid NUL-terminated string (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_editor_vim_set_commentstring(
    ed: *mut KestrelEditor,
    value: *const c_char,
) -> KestrelStatus {
    guard_status(|| vim_set_commentstring_impl(ed, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kestrel_string_free;
    use kestrel_render::encode::{decode, EncodedPrimitive};
    use std::ffi::CString;
    use tear_pbt::prelude::*;

    /// Reads the editor text through the C ABI out-string path.
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_editor_text(ed: *mut KestrelEditor) -> String {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_editor_text(ed, &mut out) },
            KestrelStatus::Ok
        );
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
        String::from_utf8(bytes).unwrap()
    }

    /// Reads the editor's encoded save bytes through the C ABI.
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_save_bytes(ed: *mut KestrelEditor) -> Vec<u8> {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_editor_save_bytes(ed, &mut out) },
            KestrelStatus::Ok
        );
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
        bytes
    }

    /// Encodes `text` as UTF-16 with an optional BOM, for fixtures.
    fn utf16_fixture(text: &str, big_endian: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(if big_endian {
            &[0xFE, 0xFF]
        } else {
            &[0xFF, 0xFE]
        });
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        out
    }

    /// Takes (reads + frees) a core-owned out-string.
    /// # Safety-caller: `out` must hold a live core string.
    unsafe fn take_ffi_string(out: &KestrelString) -> String {
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
        };
        assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
        String::from_utf8(bytes).unwrap()
    }

    /// Pops one event through the C ABI and frees both owned
    /// strings. Returns (kind, value, code, line, column_utf16,
    /// message, path).
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_next_event(
        ed: *mut KestrelEditor,
    ) -> Option<(KestrelEventKind, u32, i32, usize, usize, String, String)> {
        let mut ev = KestrelEvent::EMPTY;
        match unsafe { kestrel_editor_next_event(ed, &mut ev) } {
            KestrelStatus::Ok => {
                let read = |s: &KestrelString| {
                    if s.len == 0 {
                        Vec::new()
                    } else {
                        unsafe { std::slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) }.to_vec()
                    }
                };
                let message = String::from_utf8(read(&ev.message)).unwrap();
                let path = String::from_utf8(read(&ev.path)).unwrap();
                assert_eq!(
                    unsafe { kestrel_string_free(&ev.message) },
                    KestrelStatus::Ok
                );
                assert_eq!(unsafe { kestrel_string_free(&ev.path) }, KestrelStatus::Ok);
                Some((
                    ev.kind,
                    ev.value,
                    ev.code,
                    ev.line,
                    ev.column_utf16,
                    message,
                    path,
                ))
            }
            KestrelStatus::NoEvent => None,
            other => panic!("unexpected status {other:?}"),
        }
    }

    #[test]
    fn open_insert_frame_and_events_round_trip_through_c_abi() {
        let initial = CString::new("fn main").unwrap();
        let ed = unsafe { kestrel_editor_open(initial.as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Cursor starts at 0, so the insert prepends.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"// ".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "// fn main");
            assert_eq!(kestrel_editor_len_utf16(ed), 10);

            // Frame: KDL1 magic, decodes, and paints the inserted '/'.
            let mut blob = KestrelString::EMPTY;
            assert_eq!(kestrel_frame(ed, 0, 1, 400.0, &mut blob), KestrelStatus::Ok);
            let bytes = std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len);
            assert_eq!(&bytes[..4], b"KDL1");
            let frame = decode(bytes).expect("frame blob decodes");
            let slash_glyph = frame.primitives.iter().any(|p| matches!(p, EncodedPrimitive::GlyphRun { glyphs, .. } if glyphs.iter().any(|g| g.glyph_id == u32::from(b'/'))));
            assert!(slash_glyph, "inserted text is in the frame");
            assert_eq!(kestrel_string_free(&blob), KestrelStatus::Ok);

            // The edit queued exactly one BufferChanged, then empty.
            assert_eq!(kestrel_editor_pending_events(ed), 1);
            let ev = ffi_next_event(ed).expect("buffer-changed event");
            assert_eq!(ev.0, KestrelEventKind::BufferChanged);
            assert_eq!(ev.5, "");
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn open_null_is_empty_and_invalid_utf8_is_null() {
        let empty = unsafe { kestrel_editor_open(std::ptr::null()) };
        assert!(!empty.is_null());
        let invalid: [u8; 2] = [0xFF, 0x00];
        let bad = unsafe { kestrel_editor_open(invalid.as_ptr().cast()) };
        assert!(bad.is_null(), "invalid UTF-8 must not open");
        unsafe {
            assert_eq!(ffi_editor_text(empty), "");
            assert_eq!(kestrel_editor_close(empty), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_close(std::ptr::null_mut()),
                KestrelStatus::Ok
            );
        }
    }

    #[test]
    fn insert_and_paste_bytes_carry_interior_nuls() {
        // Regression (#347): the C-string entry points truncated at
        // the first NUL (probed: inserting "X\0Y" yielded "X").
        unsafe {
            let ed = kestrel_editor_open(c"seed".as_ptr());
            assert!(!ed.is_null());
            let with_nul: [u8; 3] = [b'X', 0, b'Y'];
            assert_eq!(
                kestrel_editor_insert_text_bytes(ed, with_nul.as_ptr(), with_nul.len()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "X\u{0}Yseed");

            // Paste bytes likewise, at the cursor (now after "X\0Y").
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 3, 3),
                KestrelStatus::Ok
            );
            let pasted: [u8; 5] = [b'p', 0, b'q', b'\r', b'\n'];
            assert_eq!(
                kestrel_editor_paste_bytes(ed, pasted.as_ptr(), pasted.len()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "X\u{0}Yp\u{0}q\r\nseed");
            while ffi_next_event(ed).is_some() {}

            // Errors leave the editor untouched.
            let invalid: [u8; 2] = [0xFF, b'a'];
            assert_eq!(
                kestrel_editor_insert_text_bytes(ed, invalid.as_ptr(), invalid.len()),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_paste_bytes(ed, invalid.as_ptr(), invalid.len()),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_insert_text_bytes(ed, std::ptr::null(), 3),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_insert_text_bytes(std::ptr::null_mut(), with_nul.as_ptr(), 3),
                KestrelStatus::NullHandle
            );
            assert_eq!(ffi_editor_text(ed), "X\u{0}Yp\u{0}q\r\nseed");

            // Null data with len 0 inserts the empty text: at a
            // cursor it is a no-op; over a selection it deletes the
            // selection (InsertText("") semantics).
            assert_eq!(
                kestrel_editor_insert_text_bytes(ed, std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "X\u{0}Yp\u{0}q\r\nseed");
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 0, 3),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_insert_text_bytes(ed, std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "p\u{0}q\r\nseed");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn open_bytes_round_trips_utf16_and_bom_through_save_bytes() {
        // Regression (#342): UTF-16/BOM files had no C-API path at
        // all (the C-string open folds the BOM into the text and
        // save always came back plain UTF-8).
        for big_endian in [false, true] {
            let text = "class Day01 {\r\n    int x;\r\n}\r\n";
            let bytes = utf16_fixture(text, big_endian);
            let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
            assert!(!ed.is_null(), "big_endian={big_endian}");
            unsafe {
                // Decoded text carries no BOM char; save bytes are the
                // original file bytes, encoding included.
                assert_eq!(ffi_editor_text(ed), text);
                assert_eq!(ffi_save_bytes(ed), bytes);
                // Edit at offset 0 (cursor starts there): the saved
                // bytes stay UTF-16 with BOM.
                assert_eq!(
                    kestrel_editor_insert_text(ed, c"!".as_ptr()),
                    KestrelStatus::Ok
                );
                let expected = utf16_fixture(&format!("!{text}"), big_endian);
                assert_eq!(ffi_save_bytes(ed), expected);
                assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            }
        }

        // UTF-8 BOM: stripped from the text (not an editable char —
        // backspace at offset 1 deletes 'h', not the BOM), restored
        // on save, and first-line UTF-16 columns don't count it.
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("héllo\n".as_bytes());
        let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(ffi_editor_text(ed), "héllo\n");
            assert_eq!(kestrel_editor_len_utf16(ed), 6);
            assert_eq!(ffi_save_bytes(ed), bytes);
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 1, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::Backspace.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "éllo\n");
            let mut expected = vec![0xEF, 0xBB, 0xBF];
            expected.extend_from_slice("éllo\n".as_bytes());
            assert_eq!(ffi_save_bytes(ed), expected);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Mixed endings survive open -> save byte-for-byte.
        let bytes = b"a\r\nb\nc\rd\r\n".to_vec();
        let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
        unsafe {
            assert_eq!(ffi_save_bytes(ed), bytes);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn open_bytes_round_trips_utf32_through_save_bytes_and_load_info() {
        // Regression (issue #679): UTF-32 BOM files decoded as
        // interleaved-NUL UTF-16 and silently transcoded on save.
        for big_endian in [false, true] {
            let text = "héllo😀\n";
            let mut bytes = Vec::new();
            bytes.extend_from_slice(if big_endian {
                &[0x00, 0x00, 0xFE, 0xFF]
            } else {
                &[0xFF, 0xFE, 0x00, 0x00]
            });
            for c in text.chars() {
                bytes.extend_from_slice(&if big_endian {
                    (c as u32).to_be_bytes()
                } else {
                    (c as u32).to_le_bytes()
                });
            }
            let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
            assert!(!ed.is_null(), "big_endian={big_endian}");
            unsafe {
                assert_eq!(ffi_editor_text(ed), text);
                assert_eq!(ffi_save_bytes(ed), bytes);
                let mut out = KestrelString::EMPTY;
                assert_eq!(kestrel_editor_load_info(ed, &mut out), KestrelStatus::Ok);
                let json_bytes = std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len).to_vec();
                assert_eq!(kestrel_string_free(&out), KestrelStatus::Ok);
                let json = String::from_utf8(json_bytes).unwrap();
                let value: serde_json::Value =
                    serde_json::from_str(&json).expect("load_info is JSON");
                assert_eq!(
                    value["encoding"],
                    if big_endian { "utf32be" } else { "utf32le" },
                    "load_info JSON: {json}"
                );
                assert_eq!(value["binary"], false);
                assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            }
        }
    }

    #[test]
    fn open_bytes_handles_nul_empty_invalid_and_large() {
        // Interior NULs open whole (the C-string open truncates at
        // the first NUL — probed: "a\0b\0c" became "a"). The pattern
        // must not look like BOM-less UTF-16LE, whose heuristic
        // reading (low-confidence, issue #113) Buffer::load keeps.
        let bytes = b"ab\0cd\0ef\0gh".to_vec();
        let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(ffi_editor_text(ed), "ab\0cd\0ef\0gh");
            assert_eq!(ffi_save_bytes(ed), bytes);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Empty: null and non-null pointers with len 0 both open an
        // empty document; null with a length is rejected (null).
        let ed = unsafe { kestrel_editor_open_bytes(std::ptr::null(), 0) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(ffi_editor_text(ed), "");
            assert_eq!(ffi_save_bytes(ed), Vec::<u8>::new());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let one = b"x".to_vec();
        let ed = unsafe { kestrel_editor_open_bytes(one.as_ptr(), 0) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(ffi_editor_text(ed), "");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let ed = unsafe { kestrel_editor_open_bytes(std::ptr::null(), 3) };
        assert!(ed.is_null());

        // Invalid UTF-8 bytes are replaced lossily (Buffer::load
        // semantics), never an open failure.
        let bytes = [0xFF, b'a'];
        let ed = unsafe { kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(ffi_editor_text(ed), "\u{FFFD}a");
            assert_eq!(ffi_save_bytes(ed), "\u{FFFD}a".as_bytes());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // A multi-megabyte file opens, frames, and saves whole.
        let big = "let x = 1;\n".repeat(200_000);
        let ed = unsafe { kestrel_editor_open_bytes(big.as_ptr(), big.len()) };
        assert!(!ed.is_null());
        unsafe {
            let mut blob = KestrelString::EMPTY;
            assert_eq!(
                kestrel_frame(ed, 0, 60, 800.0, &mut blob),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_string_free(&blob), KestrelStatus::Ok);
            assert_eq!(ffi_save_bytes(ed), big.as_bytes());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn replace_bytes_reseeds_external_edits() {
        // Regression (#342): a file changed on disk while open had
        // no reseed path short of close/reopen.
        let ed = unsafe { kestrel_editor_open_bytes(b"hello world\n".as_ptr(), 12) };
        assert!(!ed.is_null());
        unsafe {
            // Local edit makes undo available; a selection sits near EOF.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 12, 12),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}

            // External tool rewrites the file as UTF-16LE+BOM CRLF.
            let external = utf16_fixture("hi\r\n", false);
            assert_eq!(
                kestrel_editor_replace_bytes(ed, external.as_ptr(), external.len()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hi\r\n");
            // Encoding swapped with the text...
            assert_eq!(ffi_save_bytes(ed), external);
            // ...selection clamped to the new end (4 UTF-16 units)...
            let (mut anchor, mut head) = (usize::MAX, usize::MAX);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (4, 4));
            // ...exactly one BufferChanged queued...
            assert_eq!(
                ffi_next_event(ed).map(|ev| ev.0),
                Some(KestrelEventKind::BufferChanged)
            );
            assert!(ffi_next_event(ed).is_none());
            // ...and undo cannot cross the reseed boundary.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hi\r\n");
            while ffi_next_event(ed).is_some() {}

            // Identical text, different encoding: metadata swaps (the
            // save now comes back UTF-8) but no event is queued.
            assert_eq!(
                kestrel_editor_replace_bytes(ed, b"hi\r\n".as_ptr(), 4),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_save_bytes(ed), b"hi\r\n".to_vec());
            assert!(
                ffi_next_event(ed).is_none(),
                "encoding-only reseed queues nothing"
            );

            // Errors leave the editor untouched.
            assert_eq!(
                kestrel_editor_replace_bytes(std::ptr::null_mut(), b"x".as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_replace_bytes(ed, std::ptr::null(), 3),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(ffi_editor_text(ed), "hi\r\n");

            // Save-bytes error paths zero the out-param.
            let sentinel = KestrelString {
                ptr: b"stale!".as_ptr().cast(),
                len: 99,
            };
            let mut out = sentinel;
            assert_eq!(
                kestrel_editor_save_bytes(std::ptr::null(), &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(
                kestrel_editor_save_bytes(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn dirty_tracking_lifecycle_and_errors() {
        // Issue #450: fresh editor clean, edit dirty, mark_saved
        // clean, undo-to-saved clean, reseed clean.
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            let mut dirty: i32 = 99;
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0, "freshly opened editor is clean");

            fn paste(ed: *mut KestrelEditor, text: &std::ffi::CStr) {
                assert_eq!(
                    unsafe {
                        kestrel_editor_handle_command(
                            ed,
                            KestrelCommand::Paste.as_i32(),
                            text.as_ptr(),
                        )
                    },
                    KestrelStatus::Ok
                );
            }
            paste(ed, c"!");
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1, "edit dirties the editor");

            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0, "mark_saved cleans");

            paste(ed, c"?");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0, "undo back to the saved content is clean");

            // Reseed (external edit applied) is clean too.
            paste(ed, c"z");
            assert_eq!(
                kestrel_editor_replace_bytes(ed, b"disk".as_ptr(), 4),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0, "reseed cleans");

            // Error paths: null out, null handle (out zeroed).
            assert_eq!(
                kestrel_editor_is_dirty(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            dirty = 99;
            assert_eq!(
                kestrel_editor_is_dirty(std::ptr::null(), &mut dirty),
                KestrelStatus::NullHandle
            );
            assert_eq!(dirty, 0);
            assert_eq!(
                kestrel_editor_mark_saved(std::ptr::null_mut()),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn mark_saved_after_interleaved_edit_stays_dirty() {
        // Issue #642: save_bytes captures a snapshot with no
        // bookkeeping, and mark_saved used to re-fingerprint the
        // LIVE buffer unconditionally. When the shell writes
        // asynchronously (capture -> write -> mark) and a keystroke
        // lands in between, the interleaved edit was silently
        // marked saved although disk holds the older snapshot.
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            fn paste(ed: *mut KestrelEditor, text: &std::ffi::CStr) {
                assert_eq!(
                    unsafe {
                        kestrel_editor_handle_command(
                            ed,
                            KestrelCommand::Paste.as_i32(),
                            text.as_ptr(),
                        )
                    },
                    KestrelStatus::Ok
                );
            }
            fn dirty(ed: *mut KestrelEditor) -> i32 {
                let mut value: i32 = 99;
                assert_eq!(
                    unsafe { kestrel_editor_is_dirty(ed, &mut value) },
                    KestrelStatus::Ok
                );
                value
            }

            // Capture the bytes the shell is about to write...
            assert_eq!(ffi_save_bytes(ed), b"abc".to_vec());
            // ...a keystroke lands before the write/mark completes...
            paste(ed, c"!");
            assert_eq!(dirty(ed), 1, "interleaved edit dirties");
            // ...and mark_saved must not adopt the live buffer as
            // saved: disk (when the shell finishes) holds "abc",
            // but the buffer has moved on to "!abc".
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(
                dirty(ed),
                1,
                "mark_saved must refuse the stale capture (buffer moved since save_bytes)"
            );
            // A fresh capture of the live buffer then marks clean.
            assert_eq!(ffi_save_bytes(ed), b"!abc".to_vec());
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(dirty(ed), 0, "mark_saved after recapture cleans");

            // Content that returns to the capture (undo) still
            // adopts: the pending check is by content, not version.
            assert_eq!(ffi_save_bytes(ed), b"!abc".to_vec());
            paste(ed, c"?");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(dirty(ed), 0, "undo back to the capture cleans");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn mark_saved_after_replace_bytes_reseed_stays_dirty_on_post_reseed_edit() {
        // Issue #723: replace_bytes used to clear the pending-save
        // capture, reopening the #642 race. Interleaving:
        // save_bytes captures A (shell writing A) -> replace_bytes
        // reseeds with external C (clean vs C) -> user types B ->
        // the shell's stale mark_saved for A must NOT adopt CB...,
        // because disk holds A, not the live buffer.
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            fn dirty(ed: *mut KestrelEditor) -> i32 {
                let mut value: i32 = 99;
                assert_eq!(
                    unsafe { kestrel_editor_is_dirty(ed, &mut value) },
                    KestrelStatus::Ok
                );
                value
            }

            // Capture A = "abc"; the shell is writing it out.
            assert_eq!(ffi_save_bytes(ed), b"abc".to_vec());
            // External change reseeds the buffer to "xyz" (clean).
            assert_eq!(
                kestrel_editor_replace_bytes(ed, b"xyz".as_ptr(), 3),
                KestrelStatus::Ok
            );
            assert_eq!(dirty(ed), 0, "reseed is clean against its content");
            // A post-reseed edit dirties.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(dirty(ed), 1);
            // The shell's stale mark (for the captured "abc" it
            // wrote... disk now holds "abc" from that write, or the
            // reseed source) must not falsely clean "!xyz".
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(
                dirty(ed),
                1,
                "stale mark_saved after reseed+edit must stay dirty (#723)"
            );
            // A fresh capture of the live buffer marks clean.
            assert_eq!(ffi_save_bytes(ed), b"!xyz".to_vec());
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(dirty(ed), 0, "mark_saved after recapture cleans");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn check_external_classifies_all_cases_and_errors() {
        // Issue #450: Unchanged / ExternalOnly / LocalOnly /
        // Conflict / Deleted through the C ABI.
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelExternalChange::Conflict;
            assert_eq!(
                kestrel_editor_check_external(ed, b"abc".as_ptr(), 3, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::Unchanged);

            assert_eq!(
                kestrel_editor_check_external(ed, b"abc!".as_ptr(), 4, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::ExternalOnly);

            // Null disk pointer = file deleted.
            assert_eq!(
                kestrel_editor_check_external(ed, std::ptr::null(), 0, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::Deleted);

            // Local edit: disk untouched is LocalOnly; disk also
            // moved (differently) is Conflict.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_check_external(ed, b"abc".as_ptr(), 3, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::LocalOnly);
            assert_eq!(
                kestrel_editor_check_external(ed, b"abc?".as_ptr(), 4, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::Conflict);

            // Errors: null out, null handle (out reset to Unchanged).
            assert_eq!(
                kestrel_editor_check_external(ed, b"abc".as_ptr(), 3, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            out = KestrelExternalChange::Deleted;
            assert_eq!(
                kestrel_editor_check_external(std::ptr::null(), b"abc".as_ptr(), 3, &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(out, KestrelExternalChange::Unchanged);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // An empty-but-present file (valid pointer, len 0) is not
        // Deleted: it matches an empty saved editor exactly.
        let ed = unsafe { kestrel_editor_open_bytes(std::ptr::null(), 0) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelExternalChange::ExternalOnly;
            assert_eq!(
                kestrel_editor_check_external(ed, b"".as_ptr(), 0, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, KestrelExternalChange::Unchanged);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // ABI round-trip sanity for the append-only codes.
        for change in KestrelExternalChange::ALL {
            assert_eq!(
                KestrelExternalChange::from_i32(change.as_i32()),
                Some(change)
            );
        }
        assert_eq!(KestrelExternalChange::from_i32(999), None);
    }

    fn save_test_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kestrel-capi-save-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn save_to_path_is_atomic_byte_exact_and_marks_clean() {
        // Issue #452: UTF-16LE+BOM CRLF round-trips byte-exact, an
        // existing file keeps its mode, no temp litter, editor clean.
        let dir = save_test_dir("roundtrip");
        let target = dir.join("main.kt");
        std::fs::write(&target, b"stale contents, longer than the save").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        let source = utf16_fixture("a\r\nb\r\n", false);
        let ed = unsafe { kestrel_editor_open_bytes(source.as_ptr(), source.len()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            let mut dirty: i32 = 0;
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1);
            let expected = ffi_save_bytes(ed);
            assert_eq!(expected, utf16_fixture("!a\r\nb\r\n", false));

            let cpath = CString::new(target.to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, cpath.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                std::fs::read(&target).unwrap(),
                expected,
                "saved bytes are byte-exact (no stale trailing bytes)"
            );
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0, "successful save-to-path marks clean");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&target).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o750, "existing permissions preserved");
            }
            let litter: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("kestrel-tmp"))
                .collect();
            assert!(litter.is_empty(), "no temp-file litter: {litter:?}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_to_path_writes_through_cross_directory_symlink() {
        // Regression (issue #652): the destination is a symlink to a
        // file in a sibling directory. Rooting the writer at the
        // destination's parent made the target `OutsideRoot` and the
        // save failed `IoError`; it must write through the link
        // (target updated, link intact, editor clean) for both the
        // plain and guarded variants.
        let dir = save_test_dir("symlink-sibling");
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let real = b.join("real.txt");
        std::fs::write(&real, b"old").unwrap();
        std::os::unix::fs::symlink("../b/real.txt", a.join("link.txt")).unwrap();
        let link = a.join("link.txt");

        for guarded in [false, true] {
            let ed = unsafe { kestrel_editor_open_bytes(b"old".as_ptr(), 3) };
            assert!(!ed.is_null());
            unsafe {
                assert_eq!(
                    kestrel_editor_insert_text(ed, c"!".as_ptr()),
                    KestrelStatus::Ok
                );
                let cpath = CString::new(link.to_str().unwrap()).unwrap();
                let status = if guarded {
                    kestrel_editor_save_to_path_guarded(ed, cpath.as_ptr())
                } else {
                    kestrel_editor_save_to_path(ed, cpath.as_ptr())
                };
                assert_eq!(status, KestrelStatus::Ok, "guarded={guarded}");
                assert_eq!(std::fs::read(&real).unwrap(), b"!old");
                assert!(
                    a.join("link.txt")
                        .symlink_metadata()
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "the link itself is preserved"
                );
                let mut dirty: i32 = 0;
                assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
                assert_eq!(dirty, 0, "save through symlink marks clean");
                assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            }
            // Reset for the next variant: target back to the opened bytes.
            std::fs::write(&real, b"old").unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_path_errors_leave_dirty_state_unchanged() {
        // Issue #452: missing parent / directory target → IoError,
        // dirty unchanged; argument errors map to their statuses.
        let dir = save_test_dir("errors");
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            let mut dirty: i32 = 0;

            let missing = dir.join("nope").join("f.txt");
            let cpath = CString::new(missing.to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, cpath.as_ptr()),
                KestrelStatus::IoError
            );
            assert!(!missing.exists());
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1, "failed save leaves the editor dirty");

            let subdir = dir.join("subdir");
            std::fs::create_dir_all(&subdir).unwrap();
            let cpath = CString::new(subdir.to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, cpath.as_ptr()),
                KestrelStatus::IoError,
                "target is a directory"
            );

            assert_eq!(
                kestrel_editor_save_to_path(ed, c"".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_save_to_path(ed, c"/".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_save_to_path(ed, std::ptr::null()),
                KestrelStatus::NullString
            );
            let bad_utf8 = CString::new(vec![0xFFu8]).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, bad_utf8.as_ptr()),
                KestrelStatus::InvalidUtf8
            );
            let good = CString::new(dir.join("ok.txt").to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(std::ptr::null_mut(), good.as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1, "no error path above marked the editor saved");

            // A good save-as still works afterwards and cleans.
            assert_eq!(
                kestrel_editor_save_to_path(ed, good.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                std::fs::read(dir.join("ok.txt")).unwrap(),
                ffi_save_bytes(ed)
            );
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_path_trailing_slash_is_invalid_argument() {
        // Regression (issue #606): `Path::file_name` ignores a
        // trailing separator, so "/dir/newfile/" used to create a
        // regular file and report Ok (marking the editor saved),
        // and an existing-directory trailing-slash path yielded
        // IoError — both contradict the documented InvalidArgument
        // for paths with no file to write. Both save variants share
        // the impl, so both are pinned here.
        let dir = save_test_dir("trailing-slash");
        let ed = unsafe { kestrel_editor_open_bytes(b"abc".as_ptr(), 3) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            let mut dirty: i32 = 0;

            // Nonexistent target spelled with a trailing slash:
            // refused, and no slashless file is created.
            let newfile = dir.join("newfile");
            let slashed = CString::new(format!("{}/", newfile.display())).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, slashed.as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert!(
                !newfile.exists(),
                "trailing-slash save must not create the slashless file"
            );
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, slashed.as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert!(!newfile.exists());

            // Existing directory with a trailing slash: the
            // documented InvalidArgument, not IoError.
            let subdir = dir.join("subdir");
            std::fs::create_dir_all(&subdir).unwrap();
            let slashed_dir = CString::new(format!("{}/", subdir.display())).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, slashed_dir.as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert!(subdir.is_dir());

            // Repeated trailing separators are refused too.
            let double_slashed = CString::new(format!("{}//", newfile.display())).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, double_slashed.as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert!(!newfile.exists());

            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1, "refused saves leave the editor dirty");

            // The slashless path still saves normally afterwards.
            let good = CString::new(newfile.to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, good.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(std::fs::read(&newfile).unwrap(), ffi_save_bytes(ed));
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_path_guarded_refuses_raced_external_changes() {
        // Issue #510: the guarded save re-reads the target and
        // refuses when the disk moved away from both the saved
        // fingerprint and the live buffer.
        let dir = save_test_dir("guarded");
        let target = dir.join("main.rs");
        std::fs::write(&target, b"saved v1\n").unwrap();
        let source = b"saved v1\n";
        let ed = unsafe { kestrel_editor_open_bytes(source.as_ptr(), source.len()) };
        assert!(!ed.is_null());
        unsafe {
            let cpath = CString::new(target.to_str().unwrap()).unwrap();
            let mut dirty: i32 = 0;

            // External-only change (buffer still at saved state):
            // refused, disk bytes preserved.
            std::fs::write(&target, b"external edit\n").unwrap();
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, cpath.as_ptr()),
                KestrelStatus::IoError
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"external edit\n");

            // Conflict (buffer also moved): still refused, editor
            // stays dirty, disk preserved.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, cpath.as_ptr()),
                KestrelStatus::IoError
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"external edit\n");
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 1, "refused guarded save leaves dirty state alone");

            // Disk back at the saved bytes (LocalOnly): the guard
            // lets the save through and cleans the editor.
            std::fs::write(&target, b"saved v1\n").unwrap();
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, cpath.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(std::fs::read(&target).unwrap(), ffi_save_bytes(ed));
            assert_eq!(kestrel_editor_is_dirty(ed, &mut dirty), KestrelStatus::Ok);
            assert_eq!(dirty, 0);

            // Clean editor + untouched disk (Unchanged): Ok.
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, cpath.as_ptr()),
                KestrelStatus::Ok
            );

            // Missing target: guarded save creates it.
            let fresh = dir.join("fresh.rs");
            assert_eq!(
                kestrel_editor_insert_text(ed, c"?".as_ptr()),
                KestrelStatus::Ok
            );
            let cfresh = CString::new(fresh.to_str().unwrap()).unwrap();
            assert_eq!(
                kestrel_editor_save_to_path_guarded(ed, cfresh.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(std::fs::read(&fresh).unwrap(), ffi_save_bytes(ed));

            // The plain variant keeps unconditional (Save-As)
            // semantics: it overwrites the external change.
            std::fs::write(&target, b"someone else\n").unwrap();
            assert_eq!(
                kestrel_editor_save_to_path(ed, cpath.as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(std::fs::read(&target).unwrap(), ffi_save_bytes(ed));

            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_info_reports_encoding_bom_replacements_and_size() {
        // Issue #452: JSON load metadata for BOM / invalid /
        // low-confidence / large sources, plus error paths.
        fn load_info_value(ed: *mut KestrelEditor) -> serde_json::Value {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_editor_load_info(ed, &mut out) },
                KestrelStatus::Ok
            );
            let bytes = if out.len == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
            };
            assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
            serde_json::from_slice(&bytes).unwrap()
        }

        unsafe {
            // UTF-8 BOM + CRLF.
            let mut bytes = vec![0xEF, 0xBB, 0xBF];
            bytes.extend_from_slice(b"a\r\nb\r\n");
            let ed = kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len());
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value.as_object().unwrap().len(), 8);
            assert_eq!(value["encoding"], "utf8");
            assert_eq!(value["had_bom"], true);
            assert_eq!(value["replacement_count"], 0);
            assert_eq!(value["encoding_low_confidence"], false);
            assert_eq!(value["line_ending"], "crlf");
            assert_eq!(value["source_bytes"], bytes.len() as u64);
            assert_eq!(value["is_large_file"], false);
            assert_eq!(value["binary"], false);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Invalid bytes are replaced and counted.
            let ed = kestrel_editor_open_bytes(b"\xff\xffabc\n".as_ptr(), 7);
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value["encoding"], "utf8");
            assert_eq!(value["replacement_count"], 2);
            assert_eq!(value["line_ending"], "lf");
            assert_eq!(value["binary"], false);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Binary source (NUL bytes): flagged so the shell can
            // warn/refuse instead of lossily saving over it (#508).
            let bin: &[u8] = b"\x89PNG\r\n\x1a\nIHDR\0\0\0\x0dend";
            let ed = kestrel_editor_open_bytes(bin.as_ptr(), bin.len());
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value["binary"], true);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // BOM-less short UTF-16 heuristic: low confidence.
            let heuristic_bytes = [b'a', 0, b'b', 0];
            let ed = kestrel_editor_open_bytes(heuristic_bytes.as_ptr(), 4);
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value["encoding"], "utf16le");
            assert_eq!(value["had_bom"], false);
            assert_eq!(value["encoding_low_confidence"], true);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // UTF-16BE with BOM.
            let bytes = utf16_fixture("x\n", true);
            let ed = kestrel_editor_open_bytes(bytes.as_ptr(), bytes.len());
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value["encoding"], "utf16be");
            assert_eq!(value["had_bom"], true);
            assert_eq!(value["encoding_low_confidence"], false);
            assert_eq!(value["line_ending"], "lf");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Line ending reflects live edits (LF file, CRLF typed in).
            let ed = kestrel_editor_open_bytes(b"a\n".as_ptr(), 2);
            assert!(!ed.is_null());
            assert_eq!(
                kestrel_editor_insert_text(ed, c"b\r\n".as_ptr()),
                KestrelStatus::Ok
            );
            let value = load_info_value(ed);
            assert_eq!(value["line_ending"], "mixed");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Large file classification (> 8 MiB default threshold).
            let big = vec![b'a'; (8 * 1024 * 1024) + 1];
            let ed = kestrel_editor_open_bytes(big.as_ptr(), big.len());
            assert!(!ed.is_null());
            let value = load_info_value(ed);
            assert_eq!(value["is_large_file"], true);
            assert_eq!(value["source_bytes"], big.len() as u64);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Error paths zero the out-param.
            let sentinel = KestrelString {
                ptr: b"stale!".as_ptr().cast(),
                len: 99,
            };
            let mut out = sentinel;
            assert_eq!(
                kestrel_editor_load_info(std::ptr::null(), &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(
                kestrel_editor_load_info(std::ptr::null(), std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
        }
    }

    #[test]
    fn handle_command_moves_edits_and_reports_errors() {
        let ed = unsafe { kestrel_editor_open(c"one two".as_ptr()) };
        unsafe {
            // Word-forward from 0 lands at "two" (char 4).
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::MoveWordForward.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (usize::MAX, usize::MAX);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (4, 4));

            // Unknown command codes change nothing.
            for code in [-1, 17, 999] {
                assert_eq!(
                    kestrel_editor_handle_command(ed, code, std::ptr::null()),
                    KestrelStatus::InvalidArgument
                );
            }
            // InsertText needs valid text; failures change nothing.
            assert_eq!(
                kestrel_editor_handle_command(ed, 0, std::ptr::null()),
                KestrelStatus::NullString
            );
            let invalid: [u8; 2] = [0xC3, 0x00];
            assert_eq!(
                kestrel_editor_handle_command(ed, 0, invalid.as_ptr().cast()),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(ffi_editor_text(ed), "one two");

            // Paste + backspace + undo through the integer codes.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Paste.as_i32(), c"X".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "one Xtwo");
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::Backspace.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "one two");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "one Xtwo");

            // Null handle is reported; non-text commands ignore `text`
            // even when it is not valid UTF-8.
            assert_eq!(
                kestrel_editor_handle_command(std::ptr::null_mut(), 2, std::ptr::null()),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::MoveLeft.as_i32(),
                    invalid.as_ptr().cast()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn line_col_offset_and_jump_use_char_columns_and_clamp() {
        // Issue #512: task Problem coordinates are 1-based lines with
        // 1-based char columns. Line 2 is `x😀yz`: char col 3 is the
        // `y` (chars x=1, 😀=2, y=3), at UTF-16 offset
        // line1 "ab\n" (3) + x (1) + 😀 (2) = 6.
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let offset = |line: i32, col: i32| {
                let mut out = usize::MAX;
                let st = kestrel_editor_offset_utf16_for_line_col(ed, line, col, &mut out);
                (st, out)
            };
            assert_eq!(offset(1, 1), (KestrelStatus::Ok, 0));
            assert_eq!(offset(2, 1), (KestrelStatus::Ok, 3));
            assert_eq!(offset(2, 3), (KestrelStatus::Ok, 6), "char col 3 = y");
            assert_eq!(offset(2, 4), (KestrelStatus::Ok, 7), "char col 4 = z");
            // col <= 1 (incl. the -1 "no column" shell sends) = line start.
            assert_eq!(offset(2, 0), (KestrelStatus::Ok, 3));
            assert_eq!(offset(2, -1), (KestrelStatus::Ok, 3));
            // Overshooting col clamps to the line's own end (#771):
            // the len+1 caret position just before the terminator
            // (offset 8), never into the next line (offset 9 would
            // be line 3 col 1 — a stale problem on line 2 must not
            // jump the caret a line too far).
            assert_eq!(offset(2, 5), (KestrelStatus::Ok, 8), "char col 5 = EOL");
            assert_eq!(offset(2, 6), (KestrelStatus::Ok, 8), "one past EOL clamps");
            assert_eq!(offset(2, 99), (KestrelStatus::Ok, 8));
            // Overshooting line clamps to the last line (empty, at 9).
            assert_eq!(offset(99, 5), (KestrelStatus::Ok, 9));
            // line < 1 is InvalidArgument with the out zeroed.
            assert_eq!(offset(0, 1), (KestrelStatus::InvalidArgument, 0));
            assert_eq!(offset(-3, 1), (KestrelStatus::InvalidArgument, 0));
            // Null out / null handle.
            assert_eq!(
                kestrel_editor_offset_utf16_for_line_col(ed, 1, 1, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            let mut out = 7usize;
            assert_eq!(
                kestrel_editor_offset_utf16_for_line_col(std::ptr::null(), 1, 1, &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(out, 0);

            // The jump places a caret at the converted offset.
            assert_eq!(
                kestrel_editor_set_selection_line_col(ed, 2, 3),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (9, 9);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (6, 6));
            // …and refuses line < 1 without moving the caret.
            assert_eq!(
                kestrel_editor_set_selection_line_col(ed, 0, 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (6, 6));
            assert_eq!(
                kestrel_editor_set_selection_line_col(std::ptr::null_mut(), 1, 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn jump_to_error_overshoot_col_clamps_to_same_line_eol() {
        // Issue #771 (AoC live flow): a stale problem whose column
        // now overshoots the (shrunk) line — or a gcc display
        // column past EOL — must land the caret at that line's end,
        // not at the next line's start. Covers LF and CRLF lines
        // (CRLF terminator is two chars; neither may be counted).
        for src in ["ab\ncd\nef", "ab\r\ncd\r\nef"] {
            let ed = unsafe { kestrel_editor_open_bytes(src.as_ptr(), src.len()) };
            assert!(!ed.is_null());
            unsafe {
                let mut out = usize::MAX;
                assert_eq!(
                    kestrel_editor_offset_utf16_for_line_col(ed, 2, 3, &mut out),
                    KestrelStatus::Ok
                );
                let eol = out;
                for col in [4, 5, 99] {
                    assert_eq!(
                        kestrel_editor_offset_utf16_for_line_col(ed, 2, col, &mut out),
                        KestrelStatus::Ok
                    );
                    assert_eq!(out, eol, "{src:?} col {col} clamps to line 2 EOL");
                }
                // The jump itself stays on line 2 at its EOL.
                assert_eq!(
                    kestrel_editor_set_selection_line_col(ed, 2, 99),
                    KestrelStatus::Ok
                );
                let (mut anchor, mut head) = (0usize, 0usize);
                assert_eq!(
                    kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                    KestrelStatus::Ok
                );
                let (mut line, mut col) = (0usize, 0usize);
                assert_eq!(
                    kestrel_editor_line_col_for_offset_utf16(ed, head, &mut line, &mut col),
                    KestrelStatus::Ok
                );
                assert_eq!((line, col), (2, 3), "{src:?} caret at line 2 EOL");
                assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            }
        }
        // Last line (no terminator): overshoot clamps to EOF.
        let ed = unsafe { kestrel_editor_open(c"ab\ncd".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_selection_line_col(ed, 2, 99),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (0usize, 0usize);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!(head, 5, "EOF");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn line_col_for_offset_round_trips_and_clamps() {
        // Issue #663: the reverse of the #512 forward jump. Same
        // fixture: "ab\n" (UTF-16 0..3), line 2 `x😀yz` (x at 3,
        // 😀 at 4..6, y at 6, z at 7, \n at 8), final empty line
        // starts at 9. Columns come back in chars, not UTF-16.
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let line_col = |offset: usize| {
                let (mut line, mut col) = (usize::MAX, usize::MAX);
                let st = kestrel_editor_line_col_for_offset_utf16(ed, offset, &mut line, &mut col);
                (st, line, col)
            };
            assert_eq!(line_col(0), (KestrelStatus::Ok, 1, 1));
            assert_eq!(line_col(3), (KestrelStatus::Ok, 2, 1), "line start");
            assert_eq!(line_col(6), (KestrelStatus::Ok, 2, 3), "char col 3 = y");
            assert_eq!(line_col(7), (KestrelStatus::Ok, 2, 4), "char col 4 = z");
            // Mid-surrogate offset (inside 😀 at UTF-16 4..6) snaps
            // down to its owning char: still char col 2.
            assert_eq!(line_col(5), (KestrelStatus::Ok, 2, 2));
            // The terminator itself belongs to line 2, one past z;
            // the next offset is the final line's start.
            assert_eq!(line_col(8), (KestrelStatus::Ok, 2, 5));
            assert_eq!(line_col(9), (KestrelStatus::Ok, 3, 1));
            // Past EOF clamps to the document end (line 3, col 1).
            assert_eq!(line_col(10_000), (KestrelStatus::Ok, 3, 1));
            // Round-trip: every offset the forward jump produces
            // for an in-range (line, col) maps back to itself.
            for (line, col) in [(1i32, 1i32), (2, 1), (2, 2), (2, 3), (2, 4), (3, 1)] {
                let mut off = usize::MAX;
                assert_eq!(
                    kestrel_editor_offset_utf16_for_line_col(ed, line, col, &mut off),
                    KestrelStatus::Ok
                );
                assert_eq!(
                    line_col(off),
                    (KestrelStatus::Ok, line as usize, col as usize),
                    "round trip {line}:{col}"
                );
            }
            // Null outs report InvalidArgument (the non-null out is
            // zeroed); null handle is NullHandle with outs zeroed.
            let mut line = 7usize;
            assert_eq!(
                kestrel_editor_line_col_for_offset_utf16(ed, 0, &mut line, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(line, 0);
            let mut col = 7usize;
            assert_eq!(
                kestrel_editor_line_col_for_offset_utf16(std::ptr::null(), 0, &mut line, &mut col),
                KestrelStatus::NullHandle
            );
            assert_eq!((line, col), (0, 0));
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_json_queues_diagnostics_with_converted_columns() {
        // Issue #514: runner problem JSON → editor Diagnostic events.
        // Line 2 is `x😀yz`; problem col 3 (chars) is `y`, whose
        // UTF-16 column is 3 (x=1 unit, 😀=2 units).
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_filename(ed, c"/aoc/src/Day15.java".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            let problems = r#"[
                {"severity":"error","message":"';' expected","file":"/aoc/src/Day15.java","line":2,"col":3,"code":null,"kind":"java","context":[]},
                {"severity":"warning","message":"elsewhere","file":"src/Other.java","line":1,"col":2,"code":null,"kind":"java","context":[]},
                {"severity":"note","message":"no place","file":null,"line":null,"col":null,"code":null,"kind":"rust","context":[]}
            ]"#;
            let cs = |text: &str| CString::new(text).unwrap();
            assert_eq!(
                kestrel_editor_push_problems_json(ed, cs(problems).as_ptr(), cs("/aoc").as_ptr()),
                KestrelStatus::Ok
            );
            let first = ffi_next_event(ed).expect("first diagnostic");
            assert_eq!(first.0, KestrelEventKind::Diagnostic);
            assert_eq!(first.1, 1, "error severity code");
            assert_eq!(first.3, 1, "0-based line");
            assert_eq!(
                first.4, 3,
                "char col 3 measured as UTF-16 against the buffer"
            );
            assert_eq!(first.5, "';' expected");
            assert_eq!(first.6, "src/Day15.java", "root-relative resolved path");
            let second = ffi_next_event(ed).expect("second diagnostic");
            assert_eq!(second.0, KestrelEventKind::Diagnostic);
            assert_eq!(second.1, 2, "warning severity code");
            assert_eq!(second.4, 1, "other file: char-column fallback (col 2 -> 1)");
            assert_eq!(second.6, "src/Other.java");
            let third = ffi_next_event(ed).expect("location-less diagnostic");
            assert_eq!((third.3, third.4), (0, 0));
            assert_eq!(third.6, "");
            assert!(ffi_next_event(ed).is_none());

            // Malformed payloads refuse and queue nothing.
            for bad in [
                "{oops",
                r#"{"severity":"error"}"#,
                r#"[{"severity":"fatal","message":"x"}]"#,
                r#"[{"severity":"error","message":"x","line":"two"}]"#,
            ] {
                assert_eq!(
                    kestrel_editor_push_problems_json(ed, cs(bad).as_ptr(), cs("/aoc").as_ptr()),
                    KestrelStatus::InvalidArgument,
                    "payload {bad}"
                );
                assert!(ffi_next_event(ed).is_none(), "nothing queued for {bad}");
            }
            assert_eq!(
                kestrel_editor_push_problems_json(ed, std::ptr::null(), c"/aoc".as_ptr()),
                KestrelStatus::NullString
            );
            assert_eq!(
                kestrel_editor_push_problems_json(
                    std::ptr::null_mut(),
                    cs("[]").as_ptr(),
                    cs("/aoc").as_ptr()
                ),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_clamps_own_buffer_line_and_col() {
        // Issue #722: own-buffer problems with a line past EOF or a
        // column past EOL must queue clamped coordinates, not
        // phantom ones. Buffer (no trailing newline): line 1 `ab`
        // (2 chars), line 2 `x😀yz` (4 chars, 5 UTF-16 units).
        // Other-file problems keep the char-column fallback.
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_filename(ed, c"/aoc/src/Day15.java".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            let cs = |text: &str| CString::new(text).unwrap();
            let problems = r#"[
                {"severity":"error","message":"past eof","file":"/aoc/src/Day15.java","line":999,"col":99,"code":null,"kind":"java","context":[]},
                {"severity":"error","message":"past eol","file":"/aoc/src/Day15.java","line":1,"col":99,"code":null,"kind":"java","context":[]},
                {"severity":"error","message":"at eol","file":"/aoc/src/Day15.java","line":2,"col":5,"code":null,"kind":"java","context":[]},
                {"severity":"error","message":"line only past eof","file":"/aoc/src/Day15.java","line":999,"col":null,"code":null,"kind":"java","context":[]},
                {"severity":"error","message":"other file","file":"src/Other.java","line":999,"col":99,"code":null,"kind":"java","context":[]}
            ]"#;
            assert_eq!(
                kestrel_editor_push_problems_json(ed, cs(problems).as_ptr(), cs("/aoc").as_ptr()),
                KestrelStatus::Ok
            );
            // Line 999 clamps to the last line (0-based 1); col 99
            // clamps to that line's UTF-16 length (5).
            let ev = ffi_next_event(ed).expect("past-EOF diagnostic");
            assert_eq!(ev.0, KestrelEventKind::Diagnostic);
            assert_eq!(
                (ev.3, ev.4),
                (1, 5),
                "line 999 / col 99 clamp to last line EOL"
            );
            assert_eq!(ev.6, "src/Day15.java");
            // Col 99 on line 1 clamps to line 1's length (2).
            let ev = ffi_next_event(ed).expect("past-EOL diagnostic");
            assert_eq!((ev.3, ev.4), (0, 2), "col 99 clamps to line 1 EOL");
            // Col 5 == line_char_len + 1 (the EOL caret) is in range
            // and queues unchanged.
            let ev = ffi_next_event(ed).expect("at-EOL diagnostic");
            assert_eq!((ev.3, ev.4), (1, 5), "EOL caret position unchanged");
            // A line-only own-buffer problem past EOF also clamps.
            let ev = ffi_next_event(ed).expect("line-only past-EOF diagnostic");
            assert_eq!((ev.3, ev.4), (1, 0), "line 999 with no column clamps too");
            // Other file: no buffer to clamp against, so the
            // fallback keeps the unclamped coordinates.
            let ev = ffi_next_event(ed).expect("other-file diagnostic");
            assert_eq!((ev.3, ev.4), (998, 98), "other file keeps the fallback");
            assert_eq!(ev.6, "src/Other.java");
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_bare_filenames_resolve_via_editor_and_known_paths() {
        // Issue #594: JVM stack frames and Gradle JUnit lines name
        // files bare (`Day15.java:23`). The pre-#594 export queued
        // those with an empty path even when the editor's own file
        // was the match; the known-paths export now resolves other
        // files (test frames) from the shell's file list.
        let ed = unsafe { kestrel_editor_open(c"class Day15 {\n    boom\n}\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_filename(ed, c"/aoc/src/main/java/Day15.java".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            let cs = |text: &str| CString::new(text).unwrap();

            // Old export: bare frame in the edited file resolves
            // against the editor filename core-side, and the column
            // is measured against this buffer (char col 5 on the
            // boom line = UTF-16 col 4).
            let problems = r#"[
                {"severity":"error","message":"boom","file":"Day15.java","line":2,"col":5,"code":null,"kind":"java"}
            ]"#;
            assert_eq!(
                kestrel_editor_push_problems_json(ed, cs(problems).as_ptr(), cs("/aoc").as_ptr()),
                KestrelStatus::Ok
            );
            let ev = ffi_next_event(ed).expect("bare-frame diagnostic");
            assert_eq!(ev.6, "src/main/java/Day15.java", "editor-file match");
            assert_eq!((ev.3, ev.4), (1, 4));
            assert!(ffi_next_event(ed).is_none());

            // Known-paths export: a test-file frame resolves from the
            // shell list (absolute entries strip the root; relative
            // entries pass through as written); an unknown bare name
            // still queues, located but path-less.
            let problems = r#"[
                {"severity":"error","message":"assert","file":"Day15Test.java","line":8,"col":1,"code":null,"kind":"java"},
                {"severity":"error","message":"elsewhere","file":"Ghost.java","line":1,"col":1,"code":null,"kind":"java"}
            ]"#;
            assert_eq!(
                kestrel_editor_push_problems_json_known(
                    ed,
                    cs(problems).as_ptr(),
                    cs("/aoc").as_ptr(),
                    cs(r#"["/aoc/src/test/java/Day15Test.java"]"#).as_ptr(),
                ),
                KestrelStatus::Ok
            );
            let ev = ffi_next_event(ed).expect("test-frame diagnostic");
            assert_eq!(ev.6, "src/test/java/Day15Test.java");
            let ev = ffi_next_event(ed).expect("unknown-file diagnostic");
            assert_eq!(ev.6, "", "unresolved bare name queues path-less");
            assert!(ffi_next_event(ed).is_none());

            // Relative known entries resolve as written.
            assert_eq!(
                kestrel_editor_push_problems_json_known(
                    ed,
                    cs(r#"[{"severity":"error","message":"assert","file":"Day15Test.java","line":8,"col":1,"code":null,"kind":"java"}]"#).as_ptr(),
                    cs("/aoc").as_ptr(),
                    cs(r#"["src/test/java/Day15Test.java"]"#).as_ptr(),
                ),
                KestrelStatus::Ok
            );
            let ev = ffi_next_event(ed).expect("relative known diagnostic");
            assert_eq!(ev.6, "src/test/java/Day15Test.java");
            assert!(ffi_next_event(ed).is_none());

            // Null known list = editor-file matching only; malformed
            // known JSON refuses and queues nothing.
            assert_eq!(
                kestrel_editor_push_problems_json_known(
                    ed,
                    cs(problems).as_ptr(),
                    cs("/aoc").as_ptr(),
                    std::ptr::null(),
                ),
                KestrelStatus::Ok
            );
            let ev = ffi_next_event(ed).expect("null-known diagnostic");
            assert_eq!(ev.6, "", "Day15Test.java unknown without a list");
            let _ = ffi_next_event(ed);
            assert!(ffi_next_event(ed).is_none());
            for bad_known in ["{oops", r#"{"a":1}"#, "[1,2]"] {
                assert_eq!(
                    kestrel_editor_push_problems_json_known(
                        ed,
                        cs(problems).as_ptr(),
                        cs("/aoc").as_ptr(),
                        cs(bad_known).as_ptr(),
                    ),
                    KestrelStatus::InvalidArgument,
                    "known paths {bad_known}"
                );
                assert!(ffi_next_event(ed).is_none(), "nothing queued");
            }
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_measures_columns_when_editor_filename_is_bare() {
        // Issue #773: the own-buffer match was asymmetric — an
        // absolute editor filename vs a root-relative problem path
        // measured columns against the buffer, but a bare editor
        // filename (`Day15.java`, e.g. from `:e Day15.java`) vs a
        // dir-carrying problem path (`src/Day15.java`) fell back
        // to `col - 1`, off by one on the emoji line below.
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_filename(ed, c"Day15.java".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            let problems = r#"[
                {"severity":"error","message":"cannot find symbol","file":"src/Day15.java","line":2,"col":3,"code":null,"kind":"java","context":[]}
            ]"#;
            let cs = |text: &str| CString::new(text).unwrap();
            assert_eq!(
                kestrel_editor_push_problems_json(ed, cs(problems).as_ptr(), cs("/aoc").as_ptr()),
                KestrelStatus::Ok
            );
            let first = ffi_next_event(ed).expect("diagnostic");
            assert_eq!(first.0, KestrelEventKind::Diagnostic);
            assert_eq!(
                first.4, 3,
                "char col 3 measured as UTF-16 col 3, not the col-1 fallback (2)"
            );
            assert_eq!(first.6, "src/Day15.java");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn utf16_selection_and_marked_text_convert_at_the_boundary() {
        // "a👍b": chars a=0, 👍=1, b=2; UTF-16 units: a=0, 👍=1..3, b=3.
        let ed = unsafe { kestrel_editor_open(c"a\u{1F44D}b".as_ptr()) };
        unsafe {
            // Mid-surrogate UTF-16 offset 2 snaps down to the 👍 char.
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 2, 2),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (9, 9);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!(
                (anchor, head),
                (1, 1),
                "snapped char re-encodes to its UTF-16 start"
            );

            // Out-of-range clamps to the document ends.
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, usize::MAX, usize::MAX),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (4, 4));

            // Marked text inserted at UTF-16 offset 3 (before "b")…
            assert_eq!(
                kestrel_editor_set_marked_text(ed, c"X".as_ptr(), 3, 0),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "a\u{1F44D}Xb");
            // …then replaced wholesale by the next composition update,
            // regardless of the range arguments.
            assert_eq!(
                kestrel_editor_set_marked_text(ed, c"YZ".as_ptr(), 0, 0),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "a\u{1F44D}YZb");
            // Commit keeps the text; the next insert lands after it.
            assert_eq!(kestrel_editor_commit_marked_text(ed), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "a\u{1F44D}YZ!b");

            // Empty marked text deletes an active composition.
            assert_eq!(
                kestrel_editor_set_marked_text(ed, c"tmp".as_ptr(), 0, 0),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_marked_text(ed, c"".as_ptr(), 0, 0),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "a\u{1F44D}YZ!b");

            // Errors: null text, invalid UTF-8, null selection outs.
            assert_eq!(
                kestrel_editor_set_marked_text(ed, std::ptr::null(), 0, 0),
                KestrelStatus::NullString
            );
            let invalid: [u8; 2] = [0xFF, 0x00];
            assert_eq!(
                kestrel_editor_set_marked_text(ed, invalid.as_ptr().cast(), 0, 0),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_selection_utf16(ed, std::ptr::null_mut(), &mut head),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(head, 0, "non-null out is zeroed on error");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn find_next_prev_report_utf16_ranges_and_move_selection() {
        // "a👍b ab ab": the 👍 is one char but two UTF-16 units, so
        // the first "ab" is chars 4..6 / UTF-16 units 5..7.
        let sensitive = KestrelFindOptions {
            case_sensitive: 1,
            whole_word: 0,
            regex: 0,
        };
        let ed = unsafe { kestrel_editor_open(c"a\u{1F44D}b ab ab".as_ptr()) };
        unsafe {
            let (mut found, mut start, mut end) = (0i32, 0usize, 0usize);
            fn step(
                ed: *mut KestrelEditor,
                previous: bool,
                wrap: i32,
                sensitive: KestrelFindOptions,
                found: &mut i32,
                start: &mut usize,
                end: &mut usize,
            ) -> KestrelStatus {
                if previous {
                    unsafe {
                        kestrel_editor_find_prev(
                            ed,
                            c"ab".as_ptr(),
                            sensitive,
                            wrap,
                            found,
                            start,
                            end,
                        )
                    }
                } else {
                    unsafe {
                        kestrel_editor_find_next(
                            ed,
                            c"ab".as_ptr(),
                            sensitive,
                            wrap,
                            found,
                            start,
                            end,
                        )
                    }
                }
            }
            let selection = |ed: *mut KestrelEditor| {
                let (mut anchor, mut head) = (0usize, 0usize);
                assert_eq!(
                    kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                    KestrelStatus::Ok
                );
                (anchor, head)
            };

            assert_eq!(
                step(ed, false, 0, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (1, 5, 7));
            assert_eq!(selection(ed), (5, 7));

            // Repeating advances past the covering selection.
            assert_eq!(
                step(ed, false, 0, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (1, 8, 10));
            assert_eq!(selection(ed), (8, 10));

            // No wrap past the last match: found 0, zeroed range,
            // selection untouched, still Ok.
            assert_eq!(
                step(ed, false, 0, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (0, 0, 0));
            assert_eq!(selection(ed), (8, 10));

            // Wrap continues from the top.
            assert_eq!(
                step(ed, false, 1, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (1, 5, 7));

            // Prev from a covering selection steps back (no match
            // before the first without wrap), then wraps to the last.
            assert_eq!(
                step(ed, true, 0, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (0, 0, 0));
            assert_eq!(selection(ed), (5, 7));
            assert_eq!(
                step(ed, true, 1, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (1, 8, 10));
            assert_eq!(
                step(ed, true, 0, sensitive, &mut found, &mut start, &mut end),
                KestrelStatus::Ok
            );
            assert_eq!((found, start, end), (1, 5, 7));

            // Find never touches the text or queues events.
            assert_eq!(ffi_editor_text(ed), "a\u{1F44D}b ab ab");
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn find_count_honours_flags_and_moves_nothing() {
        let ed = unsafe { kestrel_editor_open(c"Cat cat scatter CAT".as_ptr()) };
        unsafe {
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 3, 3),
                KestrelStatus::Ok
            );
            let count = |pattern: &CString, options: KestrelFindOptions| {
                let mut count = usize::MAX;
                assert_eq!(
                    kestrel_editor_find_count(ed, pattern.as_ptr(), options, &mut count),
                    KestrelStatus::Ok
                );
                count
            };
            let sensitive = KestrelFindOptions {
                case_sensitive: 1,
                whole_word: 0,
                regex: 0,
            };
            let insensitive = KestrelFindOptions {
                case_sensitive: 0,
                whole_word: 0,
                regex: 0,
            };
            let whole = KestrelFindOptions {
                whole_word: 1,
                ..insensitive
            };
            let regex = KestrelFindOptions {
                regex: 1,
                ..insensitive
            };
            let cat = CString::new("cat").unwrap();
            assert_eq!(count(&cat, sensitive), 2);
            assert_eq!(count(&cat, insensitive), 4);
            assert_eq!(count(&cat, whole), 3);
            assert_eq!(count(&CString::new("c.t").unwrap(), regex), 4);
            assert_eq!(count(&CString::new("dog").unwrap(), insensitive), 0);
            // Counting moved nothing and queued nothing.
            let (mut anchor, mut head) = (0usize, 0usize);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (3, 3));
            assert_eq!(kestrel_editor_pending_events(ed), 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn find_replace_next_and_all_are_single_undo_steps() {
        let sensitive = KestrelFindOptions {
            case_sensitive: 1,
            whole_word: 0,
            regex: 0,
        };
        let ed = unsafe { kestrel_editor_open(c"hello world hello".as_ptr()) };
        unsafe {
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 6, 6),
                KestrelStatus::Ok
            );
            let (mut replaced, mut anchor, mut head) = (0usize, 0usize, 0usize);

            // Replace-next from cursor 6 takes the second "hello".
            assert_eq!(
                kestrel_editor_replace_next(
                    ed,
                    c"hello".as_ptr(),
                    sensitive,
                    c"hi".as_ptr(),
                    0,
                    &mut replaced,
                ),
                KestrelStatus::Ok
            );
            assert_eq!(replaced, 1);
            assert_eq!(ffi_editor_text(ed), "hello world hi");
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (14, 14));
            let event = ffi_next_event(ed).expect("buffer-changed event");
            assert_eq!(event.0, KestrelEventKind::BufferChanged);
            assert!(ffi_next_event(ed).is_none());

            // One undo restores the text and the pre-replace cursor;
            // redo reapplies both.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello world hello");
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (6, 6));
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Redo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello world hi");

            // Back to the original for replace-all: one undo step
            // for both replacements, restoring the cursor at 6.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_replace_all(
                    ed,
                    c"hello".as_ptr(),
                    sensitive,
                    c"hi".as_ptr(),
                    &mut replaced,
                ),
                KestrelStatus::Ok
            );
            assert_eq!(replaced, 2);
            assert_eq!(ffi_editor_text(ed), "hi world hi");
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello world hello");
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (6, 6));
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Replace-all with no matches: Ok, count 0, no event, and
        // nothing for undo to do.
        let ed = unsafe { kestrel_editor_open(c"abc".as_ptr()) };
        unsafe {
            let mut replaced = usize::MAX;
            assert_eq!(
                kestrel_editor_replace_all(
                    ed,
                    c"zzz".as_ptr(),
                    sensitive,
                    c"x".as_ptr(),
                    &mut replaced,
                ),
                KestrelStatus::Ok
            );
            assert_eq!(replaced, 0);
            assert_eq!(ffi_editor_text(ed), "abc");
            assert_eq!(kestrel_editor_pending_events(ed), 0);
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "abc");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn find_replace_regex_expansion_and_case_flags_through_capi() {
        let regex = KestrelFindOptions {
            case_sensitive: 1,
            whole_word: 0,
            regex: 1,
        };
        let ed = unsafe { kestrel_editor_open(c"k1 = v22; k3 = v4;".as_ptr()) };
        unsafe {
            let mut replaced = 0usize;
            assert_eq!(
                kestrel_editor_replace_all(
                    ed,
                    c"([a-z])([0-9]+)".as_ptr(),
                    regex,
                    c"$2$1".as_ptr(),
                    &mut replaced,
                ),
                KestrelStatus::Ok
            );
            assert_eq!(replaced, 4);
            assert_eq!(ffi_editor_text(ed), "1k = 22v; 3k = 4v;");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Case-insensitive literal replace takes the first casing.
        let insensitive = KestrelFindOptions {
            case_sensitive: 0,
            whole_word: 0,
            regex: 0,
        };
        let ed = unsafe { kestrel_editor_open(c"Hello HELLO hello".as_ptr()) };
        unsafe {
            let mut replaced = 0usize;
            assert_eq!(
                kestrel_editor_replace_next(
                    ed,
                    c"hello".as_ptr(),
                    insensitive,
                    c"hi".as_ptr(),
                    0,
                    &mut replaced,
                ),
                KestrelStatus::Ok
            );
            assert_eq!(replaced, 1);
            assert_eq!(ffi_editor_text(ed), "hi HELLO hello");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn find_errors_zero_outs_and_leave_editor_untouched() {
        let sensitive = KestrelFindOptions {
            case_sensitive: 1,
            whole_word: 0,
            regex: 0,
        };
        let regex = KestrelFindOptions {
            regex: 1,
            ..sensitive
        };
        let ed = unsafe { kestrel_editor_open(c"seed text".as_ptr()) };
        unsafe {
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 2, 4),
                KestrelStatus::Ok
            );
            // Sentinel outs: every error must zero them.
            let (mut found, mut start, mut end) = (99i32, 99usize, 99usize);
            let zeroed = |found: i32, start: usize, end: usize| {
                assert_eq!((found, start, end), (0, 0, 0));
            };
            assert_eq!(
                kestrel_editor_find_next(
                    std::ptr::null_mut(),
                    c"seed".as_ptr(),
                    sensitive,
                    0,
                    &mut found,
                    &mut start,
                    &mut end,
                ),
                KestrelStatus::NullHandle
            );
            zeroed(found, start, end);
            assert_eq!(
                kestrel_editor_find_next(
                    ed,
                    std::ptr::null(),
                    sensitive,
                    0,
                    &mut found,
                    &mut start,
                    &mut end,
                ),
                KestrelStatus::NullString
            );
            zeroed(found, start, end);
            let invalid: [u8; 2] = [0xFF, 0x00];
            assert_eq!(
                kestrel_editor_find_next(
                    ed,
                    invalid.as_ptr().cast(),
                    sensitive,
                    0,
                    &mut found,
                    &mut start,
                    &mut end,
                ),
                KestrelStatus::InvalidUtf8
            );
            zeroed(found, start, end);
            // Empty pattern and uncompilable regex are InvalidPattern.
            for options in [sensitive, regex] {
                let pattern = if options.regex != 0 {
                    c"(".as_ptr()
                } else {
                    c"".as_ptr()
                };
                assert_eq!(
                    kestrel_editor_find_next(
                        ed, pattern, options, 0, &mut found, &mut start, &mut end,
                    ),
                    KestrelStatus::InvalidPattern
                );
                zeroed(found, start, end);
            }
            assert_eq!(
                kestrel_editor_find_next(
                    ed,
                    c"seed".as_ptr(),
                    sensitive,
                    0,
                    std::ptr::null_mut(),
                    &mut start,
                    &mut end,
                ),
                KestrelStatus::InvalidArgument
            );
            assert_eq!((start, end), (0, 0));

            let mut count = 99usize;
            assert_eq!(
                kestrel_editor_find_count(ed, c"seed".as_ptr(), sensitive, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_find_count(ed, c"".as_ptr(), sensitive, &mut count),
                KestrelStatus::InvalidPattern
            );
            assert_eq!(count, 0);

            let mut replaced = 99usize;
            assert_eq!(
                kestrel_editor_replace_next(
                    ed,
                    c"seed".as_ptr(),
                    sensitive,
                    std::ptr::null(),
                    0,
                    &mut replaced,
                ),
                KestrelStatus::NullString
            );
            assert_eq!(replaced, 0);
            assert_eq!(
                kestrel_editor_replace_all(ed, c"(".as_ptr(), regex, c"x".as_ptr(), &mut replaced,),
                KestrelStatus::InvalidPattern
            );
            assert_eq!(replaced, 0);

            // Nothing moved, changed, or queued.
            assert_eq!(ffi_editor_text(ed), "seed text");
            let (mut anchor, mut head) = (0usize, 0usize);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (2, 4));
            assert_eq!(kestrel_editor_pending_events(ed), 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn event_queue_is_fifo_for_producer_kinds_and_zeroes_on_error() {
        let ed = unsafe { kestrel_editor_open(c"seed".as_ptr()) };
        unsafe {
            // Errors zero the out-struct (stale sentinel must not survive).
            let mut ev = KestrelEvent {
                kind: KestrelEventKind::GitStatus,
                value: 9,
                code: 9,
                line: 9,
                column_utf16: 9,
                message: KestrelString {
                    ptr: b"stale!".as_ptr().cast(),
                    len: 6,
                },
                path: KestrelString {
                    ptr: b"stale!".as_ptr().cast(),
                    len: 6,
                },
            };
            assert_eq!(
                kestrel_editor_next_event(ed, &mut ev),
                KestrelStatus::NoEvent
            );
            assert_eq!(ev.value, 0);
            assert!(ev.message.ptr.is_null() && ev.message.len == 0);
            assert!(ev.path.ptr.is_null() && ev.path.len == 0);
            assert_eq!(
                kestrel_editor_next_event(std::ptr::null_mut(), &mut ev),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_next_event(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // Producer helpers (crate-side LSP/task/git wiring) queue FIFO.
            let state = &mut (*ed).inner;
            state.push_diagnostic(1, 3, 5, "expected `;`");
            state.push_task_output(1, 0, "warning: unused");
            state.push_task_output(2, 42, "");
            state.push_git_status(2, "src/main.rs");
            assert_eq!(kestrel_editor_pending_events(ed), 4);

            let diag = ffi_next_event(ed).unwrap();
            assert_eq!(
                diag,
                (
                    KestrelEventKind::Diagnostic,
                    1,
                    0,
                    3,
                    5,
                    "expected `;`".to_owned(),
                    String::new()
                )
            );
            let task = ffi_next_event(ed).unwrap();
            assert_eq!(
                task,
                (
                    KestrelEventKind::TaskOutput,
                    1,
                    0,
                    0,
                    0,
                    "warning: unused".to_owned(),
                    String::new()
                )
            );
            let exit = ffi_next_event(ed).unwrap();
            assert_eq!(
                exit,
                (
                    KestrelEventKind::TaskOutput,
                    2,
                    42,
                    0,
                    0,
                    String::new(),
                    String::new()
                )
            );
            let git = ffi_next_event(ed).unwrap();
            assert_eq!(
                git,
                (
                    KestrelEventKind::GitStatus,
                    2,
                    0,
                    0,
                    0,
                    "src/main.rs".to_owned(),
                    String::new()
                )
            );
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn frame_and_text_error_paths_zero_the_out_param() {
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        let sentinel = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        unsafe {
            let mut out = sentinel;
            assert_eq!(
                kestrel_frame(std::ptr::null_mut(), 0, 1, 100.0, &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(
                kestrel_frame(ed, 0, 1, 100.0, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            // Absurd viewports still produce a valid empty-ish frame.
            let mut out = sentinel;
            assert_eq!(
                kestrel_frame(ed, usize::MAX, usize::MAX, f32::NAN, &mut out),
                KestrelStatus::Ok
            );
            let bytes = std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len);
            assert!(decode(bytes).is_ok());
            assert_eq!(kestrel_string_free(&out), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn close_frees_queued_event_messages() {
        // No observable leak check here beyond not crashing / returning
        // Ok; the Drop path frees queued messages (see EditorState).
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        unsafe {
            (*ed).inner.push_diagnostic(2, 0, 0, "never polled");
            assert_eq!(kestrel_editor_pending_events(ed), 1);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_pending_events(std::ptr::null()), 0);
            assert_eq!(kestrel_editor_len_utf16(std::ptr::null()), 0);
        }
    }

    #[test]
    fn resolve_problem_path_covers_aoc_shapes() {
        let known = vec![
            PathBuf::from("src/test/java/aoc/day01/Day01Test.java"),
            PathBuf::from("src/main/java/aoc/day01/Day01.java"),
        ];
        let root = "/home/dev/aoc";
        // Absolute under root strips.
        assert_eq!(
            resolve_problem_path(
                "/home/dev/aoc/src/main/java/aoc/day01/Day01.java",
                root,
                &known
            ),
            Some("src/main/java/aoc/day01/Day01.java".to_string())
        );
        // Absolute elsewhere passes through.
        assert_eq!(
            resolve_problem_path("/elsewhere/X.java", root, &known),
            Some("/elsewhere/X.java".to_string())
        );
        // Root-relative as written; leading ./ dropped.
        assert_eq!(
            resolve_problem_path("src/main.rs", root, &known),
            Some("src/main.rs".to_string())
        );
        assert_eq!(
            resolve_problem_path("./src/main.rs", root, &known),
            Some("src/main.rs".to_string())
        );
        // Bare stack-frame filename found via known files.
        assert_eq!(
            resolve_problem_path("Day01Test.java", root, &known),
            Some("src/test/java/aoc/day01/Day01Test.java".to_string())
        );
        // Bare and unknown: unresolved.
        assert_eq!(resolve_problem_path("Nope.java", root, &known), None);
        assert_eq!(resolve_problem_path("", root, &known), None);
        // Trailing-slash root and backslash separators normalize.
        assert_eq!(
            resolve_problem_path("/home/dev/aoc/src\\main.rs", "/home/dev/aoc/", &known),
            Some("src/main.rs".to_string())
        );
    }

    #[test]
    fn aoc_gradle_failure_replays_through_capi_events() {
        // JUnit failure output in the shape ./gradlew test prints
        // (mirrors crates/tasks/tests/aoc_e2e.rs fixtures).
        let output = "\
> Task :test\n\
Day01Test > part1() FAILED\n\
    org.opentest4j.AssertionFailedError: expected: <42> but was: <41>\n\
        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)\n\
        at aoc.day01.Day01Test.part1(Day01Test.java:10)\n\
\n\
1 test completed, 1 failed\n\
\n\
> Task :test FAILED\n\
FAILURE: Build failed with an exception.\n\
\n\
* What went wrong:\n\
Execution failed for task ':test'.\n\
> There were failing tests. See the report.\n\
\n\
* Try:\n\
> Run with --stacktrace option to get the stack trace.\n\
\n\
BUILD FAILED in 2s\n";
        let problems = kestrel_tasks::parse_problems(output);
        assert_eq!(problems.len(), 2, "{problems:?}");

        let test_text = "package aoc.day01;\n\nclass Day01Test {\n    void part1() {\n        assertEquals(41, Day01.solve(\"42\\n\"));\n    }\n}\n";
        let ed = unsafe { kestrel_editor_open(CString::new(test_text).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let test_buffer = Buffer::from_text(test_text);
            let known = vec![
                PathBuf::from("src/test/java/aoc/day01/Day01Test.java"),
                PathBuf::from("src/main/java/aoc/day01/Day01.java"),
            ];
            let queued = (*ed)
                .inner
                .push_problems(&problems, "/home/dev/aoc", &known, &|path| {
                    if path == "src/test/java/aoc/day01/Day01Test.java" {
                        Some(test_buffer.clone())
                    } else {
                        None
                    }
                });
            assert_eq!(queued, 2);
            assert_eq!(kestrel_editor_pending_events(ed), 2);

            // Located JUnit diagnostic: bare Day01Test.java resolved,
            // no column -> 0. Line 10 (1-based) is past the 8-line
            // fixture buffer, so it clamps to the last line (#722:
            // measured against this buffer, line clamps into
            // `[1, line_count]` instead of queueing a phantom line).
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(ev.0, KestrelEventKind::Diagnostic);
            assert_eq!(ev.1, 1, "error severity");
            assert_eq!(ev.3, 7, "line 10 clamped to the fixture's last line");
            assert_eq!(ev.4, 0);
            assert!(ev.5.contains("expected: <42> but was: <41>"), "{}", ev.5);
            assert_eq!(ev.6, "src/test/java/aoc/day01/Day01Test.java");

            // Location-less Gradle block: empty path, line/col 0.
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(ev.0, KestrelEventKind::Diagnostic);
            assert_eq!(ev.1, 1);
            assert_eq!((ev.3, ev.4), (0, 0));
            assert!(ev.5.contains("Execution failed for task"), "{}", ev.5);
            assert_eq!(ev.6, "");

            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_converts_char_columns_to_utf16() {
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        unsafe {
            // Line: a(0) 👍(1) b(2) space(3) c(4). Char col 5 (1-based
            // `c`) is UTF-16 offset 5 (👍 counts twice).
            let buffer = Buffer::from_text("a\u{1F44D}b c\nsecond\n");
            let problem = Problem {
                severity: ProblemSeverity::Error,
                message: "boom".into(),
                file: Some("f.txt".into()),
                line: Some(1),
                col: Some(5),
                code: None,
                kind: kestrel_tasks::MatcherKind::Rust,
                context: Vec::new(),
            };
            let no_col = Problem {
                severity: ProblemSeverity::Note,
                message: "note".into(),
                file: None,
                line: None,
                col: None,
                code: None,
                kind: kestrel_tasks::MatcherKind::Rust,
                context: Vec::new(),
            };
            let queued = (*ed).inner.push_problems(
                &[problem, no_col],
                "",
                &[PathBuf::from("f.txt")],
                &|path| (path == "f.txt").then(|| buffer.clone()),
            );
            assert_eq!(queued, 2);
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.1, ev.3, ev.4, ev.6.as_str()), (1, 0, 5, "f.txt"));
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.1, ev.3, ev.4, ev.6.as_str()), (3, 0, 0, ""));
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_problems_clamps_stale_coordinates_for_measured_buffer() {
        // Issue #722, producer-API level: when `buffer_for` yields
        // the problem file's buffer, line 999 and a past-EOL column
        // clamp to the last line's end; a file with no buffer keeps
        // the `col - 1` fallback. Buffer: line 1 `a👍b c` (5 chars),
        // line 2 `xy👍` (3 chars, 4 UTF-16 units), no trailing
        // newline.
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        unsafe {
            let buffer = Buffer::from_text("a\u{1F44D}b c\nxy\u{1F44D}");
            let problem = |message: &str, file: &str| Problem {
                severity: ProblemSeverity::Error,
                message: message.into(),
                file: Some(file.into()),
                line: Some(999),
                col: Some(99),
                code: None,
                kind: kestrel_tasks::MatcherKind::Rust,
                context: Vec::new(),
            };
            let queued = (*ed).inner.push_problems(
                &[
                    problem("stale own", "f.txt"),
                    problem("stale other", "other.txt"),
                ],
                "",
                &[PathBuf::from("f.txt"), PathBuf::from("other.txt")],
                &|path| (path == "f.txt").then(|| buffer.clone()),
            );
            assert_eq!(queued, 2);
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(
                (ev.3, ev.4, ev.6.as_str()),
                (1, 4, "f.txt"),
                "line 999 / col 99 clamp to last line's UTF-16 length"
            );
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(
                (ev.3, ev.4, ev.6.as_str()),
                (998, 98, "other.txt"),
                "no buffer supplied: unclamped fallback"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn push_response_and_run_summary_stream_task_output_events() {
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        unsafe {
            let state = &mut (*ed).inner;
            assert!(state.push_response(&Response::Output {
                id: 7,
                stream: Stream::Stdout,
                data: "out\n".into(),
            }));
            assert!(state.push_response(&Response::Output {
                id: 7,
                stream: Stream::Stderr,
                data: "err\n".into(),
            }));
            assert!(state.push_response(&Response::Exit { id: 7, code: 101 }));
            assert!(state.push_response(&Response::Error {
                id: 8,
                code: kestrel_remote_proto::ErrorCode::Io,
                message: "spawn failed".into(),
            }));
            // Non-output/non-terminal frames queue nothing.
            assert!(!state.push_response(&Response::Ack { id: 9 }));
            assert_eq!(kestrel_editor_pending_events(ed), 4);

            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(
                (ev.0, ev.1, ev.2, ev.5.as_str()),
                (KestrelEventKind::TaskOutput, 0, 0, "out\n")
            );
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.1, ev.5.as_str()), (1, "err\n"));
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.1, ev.2), (2, 101));
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.1, ev.2, ev.5.as_str()), (2, -1, "spawn failed"));

            // Finished summary: problems first, exit notification last.
            let summary = RunSummary {
                label: "test".into(),
                outcome: kestrel_tasks::RunOutcome::Exited(1),
                problems: vec![Problem {
                    severity: ProblemSeverity::Warning,
                    message: "careful".into(),
                    file: Some("src/main.rs".into()),
                    line: Some(3),
                    col: Some(2),
                    code: None,
                    kind: kestrel_tasks::MatcherKind::Rust,
                    context: Vec::new(),
                }],
                elapsed_ms: 10,
                line_count: 1,
            };
            let queued = state.push_run_summary(&summary, "/w", &[], &|_| None);
            assert_eq!(queued, 1);
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(
                (ev.0, ev.1, ev.3, ev.4, ev.6.as_str()),
                (KestrelEventKind::Diagnostic, 2, 2, 1, "src/main.rs")
            );
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!((ev.0, ev.1, ev.2), (KestrelEventKind::TaskOutput, 2, 1));
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn event_queue_cap_still_drops_oldest_with_problems() {
        let ed = unsafe { kestrel_editor_open(c"x".as_ptr()) };
        unsafe {
            for i in 0..(MAX_PENDING_EVENTS + 5) {
                (*ed).inner.push_diagnostic(1, i, 0, "flood");
            }
            assert_eq!(kestrel_editor_pending_events(ed), MAX_PENDING_EVENTS);
            // Oldest 5 dropped: first drained event is line 5.
            let ev = ffi_next_event(ed).unwrap();
            assert_eq!(ev.3, 5);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_feed_through_c_abi_applies_mode_cursor_and_one_undo_step() {
        let ed = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Disabled: feed/mode report InvalidArgument, mode out
            // is zeroed, text untouched.
            let mut mode = 99;
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_mode(ed, &mut mode),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(mode, 0);
            assert_eq!(kestrel_editor_vim_enabled(ed), 0);
            assert_eq!(ffi_editor_text(ed), "hello world");

            // Null handle / null notation / invalid UTF-8 errors.
            assert_eq!(
                kestrel_editor_set_vim_enabled(std::ptr::null_mut(), 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_feed(std::ptr::null_mut(), c"dw".as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_mode(std::ptr::null(), &mut mode),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_vim_enabled(std::ptr::null()), 0);

            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_enabled(ed), 1);
            assert_eq!(
                kestrel_editor_vim_feed(ed, std::ptr::null()),
                KestrelStatus::NullString
            );
            let invalid: [u8; 2] = [0xFF, 0x00];
            assert_eq!(
                kestrel_editor_vim_feed(ed, invalid.as_ptr().cast()),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_vim_mode(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // One feed = one undo transaction + one BufferChanged.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "world");
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 0, "normal mode");
            assert_eq!(kestrel_editor_pending_events(ed), 1);
            assert_eq!(
                ffi_next_event(ed).map(|ev| ev.0),
                Some(KestrelEventKind::BufferChanged)
            );

            // Visual feed: mode + head readable, Esc returns normal.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"vll".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 2, "visual mode");
            let (mut anchor, mut head) = (9, 9);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!((anchor, head), (0, 2));
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<Esc>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 0);

            // Insert feed applies text; each feed was its own
            // transaction, so two undos walk both feeds back.
            // Cursor sits at offset 2 after the visual feed, so the
            // insert lands mid-word.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"iX<Esc>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "woXrld");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "world", "insert feed undone");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello world", "`dw` feed undone");
            while ffi_next_event(ed).is_some() {}

            // Disabling drops the engine: feeds/mode refuse again.
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 0), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_enabled(ed), 0);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    /// Issue #729: `:q` must E37 exactly while the *editor* is
    /// dirty. A bridge created/reseeded over a dirty editor seeds
    /// `modified`, and the C API save paths (`mark_saved`,
    /// `save_to_path`, `replace_bytes`) reconcile the flag, so
    /// Cmd-S followed by `:q` quits instead of false-E37ing.
    #[test]
    fn q_e37_tracks_editor_dirty_across_capi_saves() {
        let ed = unsafe { kestrel_editor_open(c"hello".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"A!<Esc>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello!");

            // Unsaved: :q E37s, no Quit effect.
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":q<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(drained.contains("E37"), "{drained}");
            assert!(!drained.contains("\"kind\":\"quit\""), "{drained}");

            // Shell Cmd-S (mark_saved): the bridge flag follows,
            // so :q now quits clean.
            assert_eq!(kestrel_editor_mark_saved(ed), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":q<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(drained.contains("\"kind\":\"quit\""), "{drained}");
            assert!(!drained.contains("E37"), "{drained}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    /// Issue #467: while Vim is enabled, the Undo/Redo *commands*
    /// route through the bridge (`u` / `<C-r>`), so Vim's redo stack
    /// survives a command undo. (Pre-fix: editor-tree undo restored
    /// the text, the next feed reseeded the bridge, and `<C-r>` was
    /// lost.) With Vim disabled the commands keep editor-tree
    /// semantics (covered by `handle_command_moves_edits...`).
    #[test]
    fn undo_redo_commands_route_through_vim_bridge() {
        let ed = unsafe { kestrel_editor_open(c"one two three\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "two three\n");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "three\n");

            // Command Undo goes through Vim: text restored AND the
            // redo stack intact.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "two three\n");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-r>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                ffi_editor_text(ed),
                "three\n",
                "Vim redo survives command undo"
            );

            // Command Redo likewise routes through the bridge.
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Redo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "three\n");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "one two three\n");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    /// Issue #501: the Undo/Redo command routing (#467) feeds literal
    /// `u` / `<C-r>` notation, which is only correct in Normal mode.
    /// In Insert mode `u` would be typed as a character; in Visual
    /// mode it is the lowercase operator. Outside Normal mode the
    /// commands must fall through to the editor undo tree.
    #[test]
    fn undo_command_in_insert_and_visual_modes_does_not_feed_bridge() {
        // Insert mode: type a char through the bridge, then Cmd-Z
        // (Undo command) must undo the typing, not insert `u`.
        let ed = unsafe { kestrel_editor_open(c"bc".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            // Enter insert at offset 0 and type `x` through the bridge.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"ix".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "xbc");
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(
                ffi_editor_text(ed),
                "bc",
                "insert-mode Undo command undoes typing instead of inserting 'u'"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Visual mode: select `D`, then Undo must not lowercase the
        // selection via a fed `u`.
        let ed = unsafe { kestrel_editor_open(c"ABC DEF".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"dw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "DEF");
            // Visual-select the first char, then Undo command.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"v".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(ed, KestrelCommand::Undo.as_i32(), std::ptr::null()),
                KestrelStatus::Ok
            );
            assert_eq!(
                ffi_editor_text(ed),
                "ABC DEF",
                "visual-mode Undo command undoes the delete instead of lowercasing"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_feed_buffer_changed_tracks_editor_text_not_vim_snapshot() {
        // Regression (#268): after an external edit diverges the
        // editor from the Vim snapshot, the BufferChanged decision
        // must follow the editor buffer, not the snapshot compare.
        unsafe {
            // Missed-event case: the feed deletes the externally
            // inserted '!', returning Vim text to its pre-feed
            // snapshot — the editor text DID change during the feed.
            let ed = kestrel_editor_open(c"hello".as_ptr());
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "!hello");
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"hx".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello");
            assert_eq!(
                ffi_next_event(ed).map(|ev| ev.0),
                Some(KestrelEventKind::BufferChanged),
                "feed changed the editor text: exactly one event"
            );
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Spurious-event case: motion-only feed after an
            // external edit reseeds the Vim snapshot but must not
            // queue BufferChanged (editor text unchanged by the feed).
            let ed = kestrel_editor_open(c"hello".as_ptr());
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"h".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "!hello");
            assert!(
                ffi_next_event(ed).is_none(),
                "motion-only feed queues no BufferChanged"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    /// Decodes one frame for the visible rows through the C ABI.
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_frame(ed: *mut KestrelEditor) -> kestrel_render::encode::EncodedFrame {
        let mut blob = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_frame(ed, 0, 64, 800.0, &mut blob) },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len) };
        let frame = decode(bytes).expect("frame blob decodes");
        assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
        frame
    }

    fn glyphs_with_rgba(frame: &kestrel_render::encode::EncodedFrame, rgba: u32) -> usize {
        frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun {
                    glyphs,
                    rgba: run_rgba,
                    ..
                } if *run_rgba == rgba => glyphs.len(),
                _ => 0,
            })
            .sum()
    }

    /// Packed `0xRRGGBBAA` for the Kestrel Night keyword style.
    fn keyword_rgba() -> u32 {
        let c = kestrel_theme::Theme::kestrel_night()
            .style_for("keyword")
            .foreground;
        (u32::from(c.0) << 24) | (u32::from(c.1) << 16) | (u32::from(c.2) << 8) | u32::from(c.3)
    }

    /// Frames through the C ABI at a specific display-row viewport.
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_frame_at(
        ed: *mut KestrelEditor,
        first_row: usize,
        row_count: usize,
        width_points: f32,
    ) -> kestrel_render::encode::EncodedFrame {
        let mut blob = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_frame(ed, first_row, row_count, width_points, &mut blob) },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len) };
        let frame = decode(bytes).expect("frame blob decodes");
        assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
        frame
    }

    /// Sets the primary selection to `anchor..head` (char offsets).
    /// # Safety-caller: `ed` must be live.
    unsafe fn set_selection_chars(ed: *mut KestrelEditor, anchor: usize, head: usize) {
        let state = unsafe { &mut (*ed).inner };
        let mut set = SelectionSet::default();
        set.add(Selection { anchor, head });
        state
            .editor
            .handle(EditorCommand::SetSelections(set))
            .unwrap();
    }

    /// Puts a single cursor at char offset `pos`.
    /// # Safety-caller: `ed` must be live.
    unsafe fn set_cursor_char(ed: *mut KestrelEditor, pos: usize) {
        unsafe { set_selection_chars(ed, pos, pos) };
    }

    /// Reads the primary selection head's logical line (ASCII fixtures).
    /// # Safety-caller: `ed` must be live.
    unsafe fn ffi_head_line(ed: *mut KestrelEditor) -> usize {
        let (mut anchor, mut head) = (0usize, 0usize);
        assert_eq!(
            unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) },
            KestrelStatus::Ok
        );
        let text = unsafe { ffi_editor_text(ed) };
        text[..head.min(text.len())].matches('\n').count()
    }

    /// Builds a `FoldRange` spanning lines `start_row..=end_row` (byte
    /// fields derived from `text`; row fields deliberately left 0 so
    /// `Editor::set_fold_ranges` must recompute them from bytes).
    fn fold_range_for_lines(
        text: &str,
        start_row: usize,
        end_row: usize,
    ) -> kestrel_syntax::FoldRange {
        let mut starts = vec![0usize];
        for (i, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(i + 1);
            }
        }
        let start_byte = starts[start_row];
        let next_start = starts.get(end_row + 1).copied().unwrap_or(text.len());
        let end_byte =
            if next_start > start_byte && text.as_bytes().get(next_start - 1) == Some(&b'\n') {
                next_start - 1
            } else {
                next_start
            };
        kestrel_syntax::FoldRange {
            start_byte,
            end_byte,
            start_row: 0,
            end_row: 0,
        }
    }

    /// Waits for the background syntax reparse to finish without
    /// polling the frame (which would commit it).
    /// # Safety-caller: `ed` must be live.
    unsafe fn wait_syntax_job_finished(ed: *mut KestrelEditor) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let done = unsafe { &*ed }
                .inner
                .syntax_inflight
                .as_ref()
                .and_then(|job| job.handle.as_ref())
                .is_some_and(|handle| handle.is_finished());
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background syntax job did not finish"
            );
            std::thread::yield_now();
        }
    }

    /// Large Java document whose first method body folds away ~240 lines
    /// while 200 field lines stay visible below it.
    fn java_big_fold_source() -> String {
        let mut source = String::from("public class Big {\n    void work() {\n");
        for i in 0..240 {
            source.push_str(&format!("        int v{i} = {i};\n"));
        }
        source.push_str("    }\n");
        for i in 0..200 {
            source.push_str(&format!("    public final int f{i} = {i};\n"));
        }
        source.push_str("}\n");
        source
    }

    const JAVA_SOURCE: &str = "package aoc.day01;\n\
        \n\
        public final class Day01 {\n\
        \x20   public static int solve(long input) {\n\
        \x20       return 42;\n\
        \x20   }\n\
        }\n";

    #[test]
    fn set_language_by_extension_colors_java_frame_glyphs() {
        let ed = unsafe { kestrel_editor_open(CString::new(JAVA_SOURCE).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Before install every glyph paints in the foreground.
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()), 0);
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let pink = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(
                pink >= 16,
                "package/public/final/class keywords coloured: {pink}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_language_rehighlights_after_an_edit() {
        let ed = unsafe { kestrel_editor_open(c"class A {}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"Java".as_ptr()),
                KestrelStatus::Ok
            );
            let before = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(before >= 5, "`class` coloured: {before}");
            // Cursor sits at 0: typing a new keyword colours it too,
            // once the background reparse commits (issue #411: the
            // frame right after the edit serves the invalidated
            // cache instead of blocking on the reparse). Poll
            // frames the way the shell's display loop does.
            assert_eq!(
                kestrel_editor_insert_text(ed, c"public ".as_ptr()),
                KestrelStatus::Ok
            );
            let mut after = 0;
            for _ in 0..1_000 {
                after = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
                if after >= before + 6 {
                    break;
                }
            }
            assert!(
                after >= before + 6,
                "inserted `public` coloured after background reparse: {before} -> {after}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn first_frame_after_edit_keeps_surviving_highlight_colours() {
        // Regression (#604): the synchronous highlight path must
        // populate the session cache, or the first edit after
        // open serves an empty cache and every colour vanishes
        // until the background reparse commits.
        let ed = unsafe { kestrel_editor_open(c"public final class Day01 { }".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let before = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(before >= 10, "keywords coloured after open: {before}");
            assert_eq!(
                kestrel_editor_insert_text(ed, c"x ".as_ptr()),
                KestrelStatus::Ok
            );
            // The issuance frame dispatches the background reparse
            // inside this very refresh, so it deterministically
            // serves the edit-invalidated cache: keywords away
            // from the edit (`final`, `class`, shifted) survive.
            let issuance = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(
                issuance > 0,
                "surviving keywords stay coloured while reparse is pending: {before} -> {issuance}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_language_highlights_viewport_after_scrolling_outside_initial_coverage() {
        // Issue #407: only the viewport ± margin is highlighted per
        // frame, so scrolling far past the initial coverage must
        // re-highlight that viewport from the cached tree.
        let mut source = String::from("package aoc.day;\n");
        for i in 0..2_000 {
            source.push_str(&format!("public final class Day{i} {{ }}\n"));
        }
        let ed = unsafe { kestrel_editor_open(CString::new(source).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let frame_at = |first_row: usize| {
                let mut blob = KestrelString::EMPTY;
                assert_eq!(
                    kestrel_frame(ed, first_row, 64, 800.0, &mut blob),
                    KestrelStatus::Ok
                );
                let bytes = std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len);
                let frame = decode(bytes).expect("frame blob decodes");
                assert_eq!(kestrel_string_free(&blob), KestrelStatus::Ok);
                frame
            };
            let top = glyphs_with_rgba(&frame_at(0), keyword_rgba());
            assert!(top > 0, "top viewport coloured: {top}");
            let bottom = glyphs_with_rgba(&frame_at(1_900), keyword_rgba());
            assert!(
                bottom > 0,
                "scrolled viewport recoloured from cached tree: {bottom}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn highlighted_rapid_edits_recolour_after_background_reparses() {
        // Issue #411: several edits issued while a background
        // reparse is in flight coalesce (one cumulative stashed
        // job) and the final text ends up correctly coloured —
        // never synchronously on the first frame after typing.
        let ed = unsafe { kestrel_editor_open(c"class A {}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"Java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame(ed);
            // Type a burst, framing between keystrokes like the
            // shell does; each frame returns immediately with the
            // previous spans (edited region invalidated) while the
            // reparses run behind it.
            for text in [c"public ".as_ptr(), c"final ".as_ptr()] {
                assert_eq!(kestrel_editor_insert_text(ed, text), KestrelStatus::Ok);
                let _ = ffi_frame(ed);
            }
            // Settled text is "public final class A {}": all three
            // keywords (6 + 5 + 5 glyphs) coloured.
            let mut pink = 0;
            for _ in 0..1_000 {
                pink = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
                if pink >= 16 {
                    break;
                }
            }
            assert!(pink >= 16, "background reparses settle coloured: {pink}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn close_with_background_reparse_in_flight_returns_ok() {
        // Issue #411: closing an editor whose reparse job is still
        // running must not hang or panic; the job's token is
        // cancelled and its thread exits on its own.
        let mut source = String::from("package aoc.day;\n");
        for i in 0..2_000 {
            source.push_str(&format!("public final class Day{i} {{ }}\n"));
        }
        for _ in 0..8 {
            let ed =
                unsafe { kestrel_editor_open(CString::new(source.as_str()).unwrap().as_ptr()) };
            assert!(!ed.is_null());
            unsafe {
                assert_eq!(
                    kestrel_editor_set_language(ed, c"java".as_ptr()),
                    KestrelStatus::Ok
                );
                let _ = ffi_frame(ed);
                assert_eq!(
                    kestrel_editor_insert_text(ed, c"x".as_ptr()),
                    KestrelStatus::Ok
                );
                // One frame issues the background job; close at once,
                // very likely while it is still running.
                let _ = ffi_frame(ed);
                assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
            }
        }
    }

    #[test]
    fn reseed_during_background_reparse_rehighlights_new_text() {
        // Issue #411/#407: a reseed while a job is in flight drops
        // the session (cancelling the job); the next frames parse
        // and colour the reseeded text.
        let ed = unsafe { kestrel_editor_open(c"class A {}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"Java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame(ed);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"public ".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame(ed);
            let reseeded = b"final class B {}";
            assert_eq!(
                kestrel_editor_replace_bytes(ed, reseeded.as_ptr(), reseeded.len()),
                KestrelStatus::Ok
            );
            let mut pink = 0;
            for _ in 0..1_000 {
                pink = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
                // `final` (5) + `class` (5) coloured.
                if pink >= 10 {
                    break;
                }
            }
            assert!(pink >= 10, "reseeded text coloured: {pink}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_language_accepts_names_extensions_paths_and_rejects_unsupported() {
        let ed = unsafe { kestrel_editor_open(CString::new(JAVA_SOURCE).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            for lang in [
                "java",
                "Java",
                "JAVA",
                ".java",
                "src/Day01.java",
                "rs",
                "Rust",
                "rust",
                "swift",
                "py",
                "python",
                "ts",
                "TypeScript",
                "tsx",
                "c",
                "cpp",
                "C++",
            ] {
                let c_lang = CString::new(lang).unwrap();
                assert_eq!(
                    kestrel_editor_set_language(ed, c_lang.as_ptr()),
                    KestrelStatus::Ok,
                    "{lang}"
                );
            }
            // Java again so the untouched-check below has colours.
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let pink_before = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(pink_before > 0, "java installed: {pink_before}");
            // Bare no-grammar names stay rejected (`""` now clears —
            // see the #469 test below); prior highlights untouched.
            for lang in ["json", "markdown", "md", "blood", "javascript", "bogus"] {
                let c_lang = CString::new(lang).unwrap();
                assert_eq!(
                    kestrel_editor_set_language(ed, c_lang.as_ptr()),
                    KestrelStatus::InvalidArgument,
                    "{lang:?}"
                );
            }
            assert_eq!(
                glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()),
                pink_before,
                "rejected installs leave prior highlights untouched"
            );
            // Error token shapes leave everything untouched too.
            assert_eq!(
                kestrel_editor_set_language(ed, std::ptr::null()),
                KestrelStatus::NullString
            );
            let invalid: [u8; 2] = [0xFF, 0x00];
            assert_eq!(
                kestrel_editor_set_language(ed, invalid.as_ptr().cast()),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_set_language(std::ptr::null_mut(), c"java".as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()),
                pink_before
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_language_no_language_designators_and_paths_clear_to_plain_text() {
        // Issue #469: explicit no-language tokens and path/dotted
        // designators with no grammar clear any installed language
        // (and language-aware indent) and report Ok, so the shell can
        // call set_language unconditionally on open-file.
        let ed = unsafe { kestrel_editor_open(CString::new(JAVA_SOURCE).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            for lang in [
                "",
                "   ",
                "none",
                "NONE",
                "text",
                "Text",
                "plain-text",
                "plaintext",
                "plain_text",
                "txt",
                "  none  ",
            ] {
                assert_eq!(
                    kestrel_editor_set_language(ed, c"java".as_ptr()),
                    KestrelStatus::Ok,
                    "reinstall java before {lang:?}"
                );
                assert!(
                    glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()) > 0,
                    "java installed before {lang:?}"
                );
                let c_lang = CString::new(lang).unwrap();
                assert_eq!(
                    kestrel_editor_set_language(ed, c_lang.as_ptr()),
                    KestrelStatus::Ok,
                    "{lang:?} clears"
                );
                assert_eq!(
                    glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()),
                    0,
                    "{lang:?} removes highlights"
                );
                assert!(
                    (*ed).inner.syntax_language.is_none(),
                    "{lang:?} clears syntax_language"
                );
                assert_eq!(
                    (*ed).inner.editor.indent_language(),
                    None,
                    "{lang:?} clears indent language"
                );
            }
            for lang in [
                "inputs/day15.txt",
                "src/data.json",
                "notes.md",
                "/tmp/Day15.txt",
                "inputs\\day15.txt",
                ".txt",
                "day15.txt",
                "x.blood",
            ] {
                assert_eq!(
                    kestrel_editor_set_language(ed, c"java".as_ptr()),
                    KestrelStatus::Ok,
                    "reinstall java before {lang:?}"
                );
                assert!(glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()) > 0);
                let c_lang = CString::new(lang).unwrap();
                assert_eq!(
                    kestrel_editor_set_language(ed, c_lang.as_ptr()),
                    KestrelStatus::Ok,
                    "{lang:?} (path with no grammar) clears"
                );
                assert_eq!(
                    glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()),
                    0,
                    "{lang:?} removes highlights"
                );
            }
            // Bare unknown / no-grammar names stay InvalidArgument
            // and leave the installed language untouched.
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let pink_before = glyphs_with_rgba(&ffi_frame(ed), keyword_rgba());
            assert!(pink_before > 0, "java installed: {pink_before}");
            for lang in ["bogus", "json", "markdown", "md", "blood", "javascript"] {
                let c_lang = CString::new(lang).unwrap();
                assert_eq!(
                    kestrel_editor_set_language(ed, c_lang.as_ptr()),
                    KestrelStatus::InvalidArgument,
                    "{lang:?}"
                );
            }
            assert_eq!(
                glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()),
                pink_before
            );
            // Clearing is idempotent, including with nothing installed.
            assert_eq!(
                kestrel_editor_set_language(ed, c"none".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_language(ed, c"".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_language(ed, c"none".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()), 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
        // Manual spans are cleared too: "no language" means plain text.
        let ed2 = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed2.is_null());
        unsafe {
            let spans = [KestrelHighlightSpan {
                start_byte: 0,
                end_byte: 5,
                rgba: 0x1122_3344,
            }];
            assert_eq!(
                kestrel_editor_set_highlights(ed2, spans.as_ptr(), spans.len()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed2), 0x1122_3344), 5);
            assert_eq!(
                kestrel_editor_set_language(ed2, c"text".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed2), 0x1122_3344), 0);
            assert_eq!(kestrel_editor_close(ed2), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_highlights_colors_frame_drops_stale_and_errors_leave_prior_untouched() {
        let ed = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            // Manual spans replace language highlighting.
            let spans = [KestrelHighlightSpan {
                start_byte: 0,
                end_byte: 5,
                rgba: 0x1122_3344,
            }];
            assert_eq!(
                kestrel_editor_set_highlights(ed, spans.as_ptr(), spans.len()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), 0x1122_3344), 5);
            // Typing does not resurrect language highlighting over
            // manual spans (the mode was replaced, not paused).
            assert_eq!(
                kestrel_editor_insert_text(ed, c"public ".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), keyword_rgba()), 0);
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), 0x1122_3344), 5);
            // A rejected null array leaves prior spans untouched.
            assert_eq!(
                kestrel_editor_set_highlights(ed, std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), 0x1122_3344), 5);
            assert_eq!(
                kestrel_editor_set_highlights(std::ptr::null_mut(), spans.as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            // Stale/empty/reversed spans drop safely (replace
            // semantics: the previous colour is gone, none paints).
            let stale = [
                KestrelHighlightSpan {
                    start_byte: 999,
                    end_byte: 1000,
                    rgba: 0xff00_00ff,
                },
                KestrelHighlightSpan {
                    start_byte: 3,
                    end_byte: 3,
                    rgba: 0x00ff_00ff,
                },
                KestrelHighlightSpan {
                    start_byte: 8,
                    end_byte: 2,
                    rgba: 0x0000_ffff,
                },
            ];
            assert_eq!(
                kestrel_editor_set_highlights(ed, stale.as_ptr(), stale.len()),
                KestrelStatus::Ok
            );
            let frame = ffi_frame(ed);
            assert_eq!(glyphs_with_rgba(&frame, 0xff00_00ff), 0);
            assert_eq!(glyphs_with_rgba(&frame, 0x1122_3344), 0);
            // count 0 (null array accepted) clears.
            assert_eq!(
                kestrel_editor_set_highlights(ed, spans.as_ptr(), spans.len()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), 0x1122_3344), 5);
            assert_eq!(
                kestrel_editor_set_highlights(ed, std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed), 0x1122_3344), 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Byte ranges convert to chars in core: bytes 0..3 of
            // "héllo" are chars 0..2 (`h`, `é`) — two glyphs.
            let ed2 = kestrel_editor_open(c"héllo".as_ptr());
            let wide = [KestrelHighlightSpan {
                start_byte: 0,
                end_byte: 3,
                rgba: 0x1122_3344,
            }];
            assert_eq!(
                kestrel_editor_set_highlights(ed2, wide.as_ptr(), wide.len()),
                KestrelStatus::Ok
            );
            assert_eq!(glyphs_with_rgba(&ffi_frame(ed2), 0x1122_3344), 2);
            assert_eq!(kestrel_editor_close(ed2), KestrelStatus::Ok);
        }
    }

    /// Arbitrary language designators and manual spans never
    /// panic and leave the editor usable (#329).
    #[test]
    fn prop_highlight_installs_never_panic() {
        property(
            gens::tuple((
                gens::vec(gens::char().filter(|c| *c != '\0'), 0..20)
                    .map(|cs| cs.into_iter().collect::<String>()),
                gens::vec(
                    gens::tuple((
                        gens::u32_range(u32::MIN..=u32::MAX),
                        gens::u32_range(u32::MIN..=u32::MAX),
                        gens::u32_range(u32::MIN..=u32::MAX),
                    )),
                    0..6,
                ),
            )),
            |_cx, (lang, raw_spans): (String, Vec<(u32, u32, u32)>)| {
                let ed = unsafe { kestrel_editor_open(c"class A {}".as_ptr()) };
                prop_assert!(!ed.is_null());
                let c_lang = CString::new(lang).unwrap();
                let status = unsafe { kestrel_editor_set_language(ed, c_lang.as_ptr()) };
                prop_assert!(
                    status == KestrelStatus::Ok || status == KestrelStatus::InvalidArgument
                );
                let spans: Vec<KestrelHighlightSpan> = raw_spans
                    .iter()
                    .map(|&(a, b, c)| KestrelHighlightSpan {
                        start_byte: (a % 32) as usize,
                        end_byte: (b % 32) as usize,
                        rgba: c,
                    })
                    .collect();
                prop_assert_eq!(
                    unsafe { kestrel_editor_set_highlights(ed, spans.as_ptr(), spans.len()) },
                    KestrelStatus::Ok
                );
                prop_assert_eq!(
                    unsafe { kestrel_editor_insert_text(ed, c"!".as_ptr()) },
                    KestrelStatus::Ok
                );
                let mut blob = KestrelString::EMPTY;
                prop_assert_eq!(
                    unsafe { kestrel_frame(ed, 0, 4, 400.0, &mut blob) },
                    KestrelStatus::Ok
                );
                let bytes = unsafe { std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len) };
                prop_assert!(decode(bytes).is_ok());
                prop_assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
                prop_assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn vim_feed_at_poll_at_and_set_filename_through_c_abi() {
        // #307: clock + filename surface on the editor path.
        // Behaviour (jj timeout windows) is pinned at the bridge
        // layer; here the C wiring and the filename→commentary
        // effect are pinned end to end.
        let ed = unsafe { kestrel_editor_open(c"x = 1".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Disabled / null errors.
            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c"gcc".as_ptr(), 0),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_poll_at(ed, 0),
                KestrelStatus::InvalidArgument
            );
            // Since #662 the filename is editor-owned: setting it
            // with Vim disabled succeeds (and is applied when Vim
            // is enabled below), instead of InvalidArgument.
            assert_eq!(
                kestrel_editor_vim_set_filename(ed, c"script.py".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed_at(std::ptr::null_mut(), c"gcc".as_ptr(), 0),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_poll_at(std::ptr::null_mut(), 0),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_set_filename(std::ptr::null_mut(), c"script.py".as_ptr()),
                KestrelStatus::NullHandle
            );

            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed_at(ed, std::ptr::null(), 0),
                KestrelStatus::NullString
            );
            assert_eq!(
                kestrel_editor_vim_set_filename(ed, std::ptr::null()),
                KestrelStatus::NullString
            );

            // Filename drives commentary syntax: Python gets `#`.
            assert_eq!(
                kestrel_editor_vim_set_filename(ed, c"script.py".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c"gcc".as_ptr(), 1000),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "# x = 1");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"gcc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "x = 1", "gcc toggled back off");

            // Poll with nothing pending is a no-op Ok.
            while ffi_next_event(ed).is_some() {}
            assert_eq!(kestrel_editor_vim_poll_at(ed, 2000), KestrelStatus::Ok);
            assert_eq!(ffi_editor_text(ed), "x = 1");
            assert!(ffi_next_event(ed).is_none());
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn editor_filename_without_vim_measures_problem_columns() {
        // #662: with Vim off the shell can still name the file, and
        // push_problems measures the column against this buffer:
        // line 2 is `x😀yz`, problem col 3 (chars) is `y`, whose
        // UTF-16 column is 3 — not the char fallback's 2.
        let ed = unsafe { kestrel_editor_open(c"ab\nx\u{1F600}yz\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_filename(ed, c"/aoc/src/main/java/Day15.java".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_filename(std::ptr::null_mut(), c"Day15.java".as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_set_filename(ed, std::ptr::null()),
                KestrelStatus::NullString
            );
            let bad_utf8 = CString::new(vec![0xff_u8]).unwrap();
            assert_eq!(
                kestrel_editor_set_filename(ed, bad_utf8.as_ptr()),
                KestrelStatus::InvalidUtf8
            );
            while ffi_next_event(ed).is_some() {}
            let problems = r#"[{"severity":"error","message":"m","file":"/aoc/src/main/java/Day15.java","line":2,"col":3,"code":null,"kind":"java","context":[]}]"#;
            assert_eq!(
                kestrel_editor_push_problems_json(
                    ed,
                    CString::new(problems).unwrap().as_ptr(),
                    c"/aoc".as_ptr(),
                ),
                KestrelStatus::Ok
            );
            let ev = ffi_next_event(ed).expect("one diagnostic");
            assert_eq!(ev.0, KestrelEventKind::Diagnostic);
            assert_eq!(ev.3, 1, "0-based line");
            assert_eq!(ev.4, 3, "UTF-16 column measured against the buffer");
            assert_eq!(ev.6, "src/main/java/Day15.java");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn editor_filename_survives_vim_toggle_for_commentary() {
        // #662: a filename named with Vim off seeds the bridge on
        // enable, and survives an off/on toggle — `gcc` on a
        // Python file keeps `#` (before the fix the toggle dropped
        // the name and gcc fell back to the `//` default).
        let ed = unsafe { kestrel_editor_open(c"x = 1".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_filename(ed, c"script.py".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"gcc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "# x = 1");
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 0), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"gcc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "x = 1", "gcc still uncomments with #");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_gf_open_file_effect_through_editor_c_abi() {
        // #531: on the editor path, `gf` retains an `open_file`
        // effect drained via `kestrel_editor_vim_effects`, with
        // the path resolved against the buffer filename's
        // directory (set through the same filename surface).
        let ed = unsafe { kestrel_editor_open(c"see Main.java here".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Disabled / null errors mirror the filename setter.
            assert_eq!(
                kestrel_editor_vim_set_workspace_root(ed, c"/aoc".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_set_workspace_root(std::ptr::null_mut(), c"/aoc".as_ptr()),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_workspace_root(ed, std::ptr::null()),
                KestrelStatus::NullString
            );
            assert_eq!(
                kestrel_editor_vim_set_filename(ed, c"/aoc/src/Day01.java".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_set_workspace_root(ed, c"/aoc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"w".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"gf".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "see Main.java here");
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(
                drained.contains("\"kind\":\"open_file\"")
                    && drained.contains("\"path\":\"/aoc/src/Main.java\"")
                    && drained.contains("\"raw\":\"Main.java\""),
                "{drained}"
            );
            // Drained: a second call is empty.
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn first_frame_with_ideavimrc_foldlevel_zero_highlights_visible_folded_lines() {
        // #741 slice 8: a `foldlevel=0` ideavimrc applied before the
        // first frame reaches the editor, so the first syntax fold
        // install closes folds and the frame highlights the folded
        // headers it actually draws.
        let ed = unsafe { kestrel_editor_open(CString::new(JAVA_SOURCE).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"set foldlevel=0\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(
                (*ed).inner.editor.fold_state().foldlevel(),
                0,
                "ideavimrc foldlevel reached the editor before the first frame"
            );
            let frame = ffi_frame_at(ed, 0, 64, 800.0);
            assert!(
                glyphs_with_rgba(&frame, keyword_rgba()) > 0,
                "visible folded headers stay highlighted"
            );
            let state = &(*ed).inner;
            assert!(!state.editor.fold_ranges().is_empty());
            assert!(!state.editor.fold_state().hidden_lines().is_empty());
            let info = state
                .editor
                .last_frame_info()
                .expect("frame recorded")
                .clone();
            let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
            assert_eq!(
                lines,
                vec![0, 1, 2, 7],
                "class-body fold hides lines 3..=6; trailing line 7 stays visible"
            );
            assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
            assert!(!state.folds_dirty);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn fold_install_rehighlights_changed_mapping_and_scroll_uses_logical_lines() {
        // #741 slice 8: installing folds at foldlevel=1 on the first
        // frame changes the display-row mapping (a 240-line method body
        // collapses); the same frame re-highlights the logical lines it
        // now draws, and scrolling with folds closed highlights the
        // correct logical lines.
        let source = java_big_fold_source();
        let ed = unsafe { kestrel_editor_open(CString::new(source).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            (*ed).inner.editor.set_foldlevel(1);
            let top = ffi_frame_at(ed, 0, 5, 800.0);
            {
                let state = &(*ed).inner;
                assert!(state.editor.fold_ranges().len() >= 2);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..243]
                );
                let info = state.editor.last_frame_info().unwrap();
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![0, 1, 243, 244, 245]);
                assert!(
                    state.syntax_covered_lines.end >= 246,
                    "same-frame fold install re-highlighted the mapped 0..246 range, got {:?}",
                    state.syntax_covered_lines
                );
            }
            assert!(glyphs_with_rgba(&top, keyword_rgba()) > 0);
            // Display row 150 maps past the collapsed body to logical
            // line 391 (row 0 -> line 0, row 1 -> line 1, row 2 -> 243).
            let scrolled = ffi_frame_at(ed, 150, 10, 800.0);
            {
                let state = &(*ed).inner;
                let info = state.editor.last_frame_info().unwrap();
                assert_eq!(info.first_logical_line, Some(391));
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, (391..401).collect::<Vec<_>>());
                assert!(
                    state.syntax_covered_lines.start <= 391
                        && state.syntax_covered_lines.end >= 401,
                    "scrolled folded viewport highlighted its logical lines: {:?}",
                    state.syntax_covered_lines
                );
                assert_eq!(state.editor.fold_state().foldlevel(), 1);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..243]
                );
            }
            assert!(
                glyphs_with_rgba(&scrolled, keyword_rgba()) > 0,
                "scrolled folded frame highlights the lines it draws"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn syntax_folds_skip_stale_commit_and_keep_remapped_ranges() {
        // #741 slice 8: commit of a tree whose target version lags the
        // live buffer must never install old-coordinate ranges; the
        // previously installed ranges stay remapped and manual closed.
        let ed = unsafe { kestrel_editor_open(c"class A {\n    int x = 1;\n}\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            let (key0, version0) = {
                let state = &mut (*ed).inner;
                assert_eq!(state.editor.fold_ranges().len(), 1);
                let key = state.editor.fold_ranges()[0].key;
                state
                    .editor
                    .apply_fold_action(kestrel_editor::FoldAction::Close, 0, None);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
                (key, state.editor.buffer().version())
            };
            // First prefix edit at v1, frame dispatches the background job.
            set_cursor_char(ed, 0);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"// a\n".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            wait_syntax_job_finished(ed);
            let key1 = {
                let state = &(*ed).inner;
                let folds = state.editor.fold_ranges();
                assert_eq!(folds[0].key.start_byte, key0.start_byte + 5);
                assert_eq!(folds[0].start_row, 1);
                assert_eq!(folds[0].end_row, 3);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..4]
                );
                assert_eq!(state.folds_version, Some(version0));
                assert!(state.folds_dirty);
                folds[0].key
            };
            // Second prefix edit at v2 while the v1 result is waiting.
            set_cursor_char(ed, 0);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"// b\n".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                let version2 = state.editor.buffer().version();
                assert!(version2 > version0 + 1);
                assert_ne!(state.syntax_version, Some(version2));
                assert_eq!(state.syntax_version, Some(version2 - 1));
                assert_eq!(
                    state.folds_version,
                    Some(version0),
                    "stale commit did not install"
                );
                assert!(state.folds_dirty);
                let folds = state.editor.fold_ranges();
                assert_eq!(folds.len(), 1);
                assert_eq!(folds[0].key.start_byte, key1.start_byte + 5);
                assert_eq!(folds[0].key.end_byte, key1.end_byte + 5);
                assert_eq!(folds[0].start_row, 2);
                assert_eq!(folds[0].end_row, 4);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![3..5]
                );
                assert_eq!(
                    state.editor.fold_state().manual().get(&folds[0].key),
                    Some(&true)
                );
            }
            wait_syntax_job_finished(ed);
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                let version2 = state.editor.buffer().version();
                assert_eq!(state.syntax_version, Some(version2));
                assert_eq!(state.folds_version, Some(version2));
                assert!(!state.folds_dirty);
                let folds = state.editor.fold_ranges();
                assert_eq!(folds.len(), 1);
                assert_eq!(folds[0].key.start_byte, key0.start_byte + 10);
                assert_eq!(folds[0].key.end_byte, key0.end_byte + 10);
                assert_eq!(folds[0].start_row, 2);
                assert_eq!(folds[0].end_row, 4);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![3..5]
                );
                assert_eq!(
                    state.editor.fold_state().manual().get(&folds[0].key),
                    Some(&true)
                );
            }
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn syntax_folds_net_zero_edit_and_parse_failure_keep_remapped_state() {
        // #741 slice 8: a net-zero edit catches folds up through the
        // committed-source match path, and a failed background parse
        // keeps the last remapped closed ranges then retries cleanly.
        let ed = unsafe { kestrel_editor_open(c"class A {\n    int x = 1;\n}\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            let (key0, version0) = {
                let state = &mut (*ed).inner;
                let key = state.editor.fold_ranges()[0].key;
                state
                    .editor
                    .apply_fold_action(kestrel_editor::FoldAction::Close, 0, None);
                (key, state.editor.buffer().version())
            };
            // Insert then delete a prefix: text returns to the committed
            // source, but the buffer version moved.
            set_cursor_char(ed, 0);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"// p\n".as_ptr()),
                KestrelStatus::Ok
            );
            set_selection_chars(ed, 0, 5);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class A {\n    int x = 1;\n}\n");
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            let version2 = {
                let state = &(*ed).inner;
                let version = state.editor.buffer().version();
                assert!(version > version0);
                assert_eq!(state.syntax_version, Some(version));
                assert_eq!(state.folds_version, Some(version));
                assert!(!state.folds_dirty);
                assert_eq!(state.editor.fold_ranges()[0].key, key0);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
                assert_eq!(state.editor.fold_state().manual().get(&key0), Some(&true));
                version
            };
            // Failed background job: session dropped, last remapped
            // ranges kept, and folds left dirty for the retry.
            let failed = std::thread::spawn(|| None::<ReparseResult>);
            (*ed).inner.syntax_inflight = Some(SyntaxInflight {
                handle: Some(failed),
                token: CancellationToken::new(),
            });
            wait_syntax_job_finished(ed);
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert_eq!(state.syntax_version, None);
                assert!(state.syntax_session.is_none());
                assert_eq!(state.folds_version, Some(version2));
                assert!(state.folds_dirty);
                assert_eq!(state.editor.fold_ranges()[0].key, key0);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
                assert_eq!(state.editor.fold_state().manual().get(&key0), Some(&true));
            }
            // Next frame does a clean initial parse and reinstalls folds.
            let frame = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert_eq!(state.syntax_version, Some(version2));
                assert_eq!(state.folds_version, Some(version2));
                assert!(!state.folds_dirty);
                assert_eq!(state.editor.fold_ranges()[0].key, key0);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
                assert_eq!(state.editor.fold_state().manual().get(&key0), Some(&true));
            }
            assert!(glyphs_with_rgba(&frame, keyword_rgba()) > 0);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn manual_highlights_and_language_changes_reset_syntax_fold_lifecycle() {
        // #741 slice 8: manual highlights clear syntax-driven folds and
        // set_language("none")/reinstall reset the fold bookkeeping.
        let ed = unsafe { kestrel_editor_open(c"public class A {\n    int x = 1;\n}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &mut (*ed).inner;
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
                assert!(!state.folds_dirty);
                state
                    .editor
                    .apply_fold_action(kestrel_editor::FoldAction::Close, 0, None);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
            }
            let spans = [KestrelHighlightSpan {
                start_byte: 0,
                end_byte: 6,
                rgba: 0x1122_3344,
            }];
            assert_eq!(
                kestrel_editor_set_highlights(ed, spans.as_ptr(), spans.len()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert_eq!(state.syntax_language, None);
                assert!(!state.manual_folds);
                assert!(state.editor.fold_ranges().is_empty());
                assert!(state.editor.fold_state().manual().is_empty());
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert!(state.syntax_folder.is_none());
                assert_eq!(state.folds_version, None);
                assert!(!state.folds_dirty);
            }
            let manual_frame = ffi_frame_at(ed, 0, 16, 800.0);
            assert_eq!(glyphs_with_rgba(&manual_frame, 0x1122_3344), 6);
            // Reinstalling the grammar brings syntax folds back.
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let lang_frame = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert!(state.syntax_folder.is_some());
                assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
                assert!(!state.folds_dirty);
            }
            assert!(glyphs_with_rgba(&lang_frame, keyword_rgba()) > 0);
            // Clearing the language removes syntax folds and resets fields.
            assert_eq!(
                kestrel_editor_set_language(ed, c"none".as_ptr()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert_eq!(state.syntax_language, None);
                assert!(state.editor.fold_ranges().is_empty());
                assert!(state.syntax_folder.is_none());
                assert_eq!(state.folds_version, None);
                assert!(!state.folds_dirty);
            }
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let info = (*ed).inner.editor.last_frame_info().unwrap().clone();
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![0, 1, 2]);
            }
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn manual_fold_ranges_take_precedence_and_reseed_resets_lifecycle() {
        // #741 slice 8: manual_folds makes syntax refresh a no-op;
        // manual ranges survive edits, manual highlights, and language
        // clear, are reset by a grammar install, and reseed clears all
        // fold state and bookkeeping.
        let ed = unsafe { kestrel_editor_open(c"public class A {\n    int x = 1;\n}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            let text = ffi_editor_text(ed);
            // A manual range hiding line 1 only (the syntax class-body
            // fold would hide lines 1..=2).
            let manual = fold_range_for_lines(&text, 0, 1);
            {
                let state = &mut (*ed).inner;
                state.manual_folds = true;
                state.editor.set_fold_ranges(&[manual]);
                state
                    .editor
                    .apply_fold_action(kestrel_editor::FoldAction::Close, 0, None);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..2]
                );
            }
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(state.editor.fold_ranges()[0].end_row, 1);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..2]
                );
                assert_eq!(state.editor.fold_state().manual().len(), 1);
            }
            // Manual ranges survive an edit under manual_folds precedence.
            set_cursor_char(ed, 0);
            assert_eq!(
                kestrel_editor_insert_text(ed, c"// p\n".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(state.editor.fold_ranges()[0].start_row, 1);
                assert_eq!(state.editor.fold_ranges()[0].end_row, 2);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..3]
                );
                assert_eq!(state.editor.fold_state().manual().len(), 1);
            }
            // Manual highlights leave manual ranges installed.
            let spans = [KestrelHighlightSpan {
                start_byte: 0,
                end_byte: 2,
                rgba: 0x1122_3344,
            }];
            assert_eq!(
                kestrel_editor_set_highlights(ed, spans.as_ptr(), spans.len()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(state.syntax_language, None);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..3]
                );
                assert!(state.syntax_folder.is_none());
                assert_eq!(state.folds_version, None);
                assert!(!state.folds_dirty);
            }
            let manual_frame = ffi_frame_at(ed, 0, 16, 800.0);
            assert_eq!(glyphs_with_rgba(&manual_frame, 0x1122_3344), 2);
            {
                let info = (*ed).inner.editor.last_frame_info().unwrap().clone();
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![0, 1, 3], "manual fold still hides line 2");
            }
            // Clearing the language leaves manual ranges installed.
            assert_eq!(
                kestrel_editor_set_language(ed, c"none".as_ptr()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..3]
                );
                assert!(state.syntax_folder.is_none());
                assert_eq!(state.folds_version, None);
                assert!(!state.folds_dirty);
            }
            // Grammar install resets manual_folds and installs its folds.
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(!state.manual_folds);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_ne!(state.editor.fold_ranges()[0].end_row, 2);
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
                assert!(!state.folds_dirty);
            }
            // Reseed clears every fold range/override and all bookkeeping.
            let reseeded = b"public class B {\n    int y = 2;\n}\n";
            assert_eq!(
                kestrel_editor_replace_bytes(ed, reseeded.as_ptr(), reseeded.len()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert!(!state.manual_folds);
                assert!(state.editor.fold_ranges().is_empty());
                assert!(state.syntax_folder.is_none());
                assert_eq!(state.folds_version, None);
                assert!(state.syntax_session.is_none());
                assert!(state.folds_dirty);
            }
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
                assert!(!state.folds_dirty);
            }
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn folded_frame_syncs_vim_viewport_top_and_distinct_visible_page_lines() {
        // #741 slice 8: Vim viewport sync happens after encode from
        // FrameInfo — first produced logical line for viewport_top and
        // distinct visible logical lines for page_lines (hidden gaps
        // don't inflate it), driving H/M/L across closed folds.
        let source = "public class A {\n    void one() {\n        int a = 1;\n    }\n    void two() {\n        int b = 2;\n    }\n    void three() {\n        int c = 3;\n    }\n}";
        let ed = unsafe { kestrel_editor_open(CString::new(source).unwrap().as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            // Drop the shipped H/L remaps (`gT`/`gt`) and scrolloff so
            // H/M/L directly exercise the synced viewport.
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"set scrolloff=0\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            (*ed).inner.editor.set_foldlevel(1);
            let _ = ffi_frame_at(ed, 0, 8, 800.0);
            {
                let state = &(*ed).inner;
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![2..4, 5..7, 8..10]
                );
                let info = state.editor.last_frame_info().unwrap();
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![0, 1, 4, 7, 10]);
                let bridge = state.vim.as_ref().unwrap();
                assert_eq!(bridge.vim().viewport_top(), 0);
                assert_eq!(
                    bridge.vim().page_lines(),
                    5,
                    "distinct visible logical lines, not row_count 8 or span 11"
                );
            }
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"M".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_head_line(ed), 4, "M lands on middle visible line");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"L".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_head_line(ed), 10, "L lands on bottom visible line");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"H".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_head_line(ed), 0, "H lands on top visible line");
            // Frame from display row 2 produces logical lines 4 and 7.
            let _ = ffi_frame_at(ed, 2, 2, 800.0);
            {
                let state = &(*ed).inner;
                let info = state.editor.last_frame_info().unwrap();
                assert_eq!(info.first_logical_line, Some(4));
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![4, 7]);
                let bridge = state.vim.as_ref().unwrap();
                assert_eq!(
                    bridge.vim().viewport_top(),
                    4,
                    "viewport_top is FrameInfo.first_logical_line, not display row 2"
                );
                assert_eq!(bridge.vim().page_lines(), 2);
            }
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"M".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                ffi_head_line(ed),
                7,
                "M uses viewport_top 4 and page_lines 2 across closed folds"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn frame_syncs_editor_folds_before_vim_viewport_normalization() {
        // #741 slice 8: a fold removed/opened outside a Vim feed (language
        // clear here) must not let the Vim bridge's stale fold snapshot
        // normalize an actually-visible FrameInfo.first_logical_line back
        // to an old hidden fold header when syncing viewport_top.
        let ed = unsafe { kestrel_editor_open(c"public class A {\n    int x = 1;\n}\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"set scrolloff=0\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            (*ed).inner.editor.set_foldlevel(0);
            let _ = ffi_frame_at(ed, 0, 8, 800.0);
            // Sync the Vim fold snapshot while line 1 is hidden.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"k".as_ptr()),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..3]
                );
                assert_eq!(
                    state
                        .vim
                        .as_ref()
                        .unwrap()
                        .vim()
                        .fold_state()
                        .hidden_lines()
                        .to_vec(),
                    vec![1..3]
                );
            }
            // Editor-side clear removes the fold without a Vim feed; line 1
            // is now visible in the frame.
            assert_eq!(
                kestrel_editor_set_language(ed, c"none".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 1, 1, 800.0);
            let state = &(*ed).inner;
            let info = state.editor.last_frame_info().unwrap();
            assert_eq!(info.first_logical_line, Some(1));
            assert_eq!(
                state.vim.as_ref().unwrap().vim().viewport_top(),
                1,
                "frame sync uses the current editor folds, not a stale Vim snapshot"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_fold_effect_through_editor_c_abi() {
        // #741 (core slice): the editor path drains `z…` fold
        // commands through the same `effects_value` encoding as the
        // pure Vim handle, as `fold` effects at the cursor line.
        let ed = unsafe { kestrel_editor_open(c"fn a() {\n    x();\n}".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            // `j` onto line 1, then `zc` closes the fold there, `zv`
            // views the cursor line.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"jzc".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"zv".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "fn a() {\n    x();\n}");
            let mut out = KestrelString::EMPTY;
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(
                drained.contains("\"kind\":\"fold\"")
                    && drained.contains("\"action\":\"close\"")
                    && drained.contains("\"action\":\"open_at_cursor\"")
                    && drained.contains("\"line\":1"),
                "{drained}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_gx_open_url_effect_through_editor_c_abi() {
        // #740: on the editor path, `gx` mid-URL retains an
        // `open_url` effect drained via
        // `kestrel_editor_vim_effects`, mirroring `gf`'s
        // `open_file` (#531).
        let ed = unsafe { kestrel_editor_open(c"go https://example.com/day1 end".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"w".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"10l".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"gx".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "go https://example.com/day1 end");
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(
                drained.contains("\"kind\":\"open_url\"")
                    && drained.contains("\"url\":\"https://example.com/day1\""),
                "{drained}"
            );
            // Drained: a second call is empty.
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_feed_effects_survive_later_feeds_until_drained() {
        // Issue #730: `kestrel_editor_vim_feed`/`..._feed_at` used
        // to *replace* the retained effects, so feeding `:w<CR>`
        // and then any other key before the shell drained
        // destroyed the pending Write effect (the file silently
        // never saved, e.g. one keystroke per frame with a
        // next-frame drain). Effects now append across feeds,
        // like `poll_at` expiry effects always did.
        let ed = unsafe { kestrel_editor_open(c"class Day15 {}\n".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            let mut out = KestrelString::EMPTY;
            let drain = |out: &mut KestrelString| -> String {
                assert_eq!(kestrel_editor_vim_effects(ed, out), KestrelStatus::Ok);
                take_ffi_string(out)
            };
            // Plain feed: :w, then an unrelated motion, then drain.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":w<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"j".as_ptr()),
                KestrelStatus::Ok
            );
            let drained = drain(&mut out);
            assert!(drained.contains("\"kind\":\"write\""), "{drained}");
            // feed_at: same shape through the timestamped path.
            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c":w<CR>".as_ptr(), 1_000),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c"j".as_ptr(), 1_001),
                KestrelStatus::Ok
            );
            let drained = drain(&mut out);
            assert!(drained.contains("\"kind\":\"write\""), "{drained}");
            // Mixed: feed, then poll_at with nothing expiring must
            // not clear the pending effect either.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":w<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_poll_at(ed, 2_000), KestrelStatus::Ok);
            let drained = drain(&mut out);
            assert_eq!(
                drained.matches("\"kind\":\"write\"").count(),
                1,
                "{drained}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_feed_at_motion_queues_no_buffer_changed() {
        // #410: feed_at/poll_at detect changes by buffer-version
        // delta (like vim_feed, #326), not whole-document
        // snapshots. A motion-only feed_at must queue no
        // BufferChanged; a text-changing feed_at must queue one;
        // poll_at with nothing expiring queues none.
        let ed = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            while ffi_next_event(ed).is_some() {}

            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c"G".as_ptr(), 0),
                KestrelStatus::Ok
            );
            assert!(
                ffi_next_event(ed).is_none(),
                "motion-only feed_at queues no BufferChanged"
            );

            assert_eq!(
                kestrel_editor_vim_feed_at(ed, c"dw".as_ptr(), 50),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "world");
            let ev = ffi_next_event(ed).expect("dw via feed_at queues BufferChanged");
            assert_eq!(ev.0, KestrelEventKind::BufferChanged);
            assert!(ffi_next_event(ed).is_none());

            assert_eq!(kestrel_editor_vim_poll_at(ed, 100), KestrelStatus::Ok);
            assert!(
                ffi_next_event(ed).is_none(),
                "idle poll_at queues no BufferChanged"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_viewport_setters_through_c_abi() {
        // #348: page_lines / wrap_width / shiftwidth / commentstring
        // on the editor path (the pure kestrel_vim_* setters'
        // counterparts), exercised through real feeds.
        unsafe fn head_line(ed: *mut KestrelEditor) -> usize {
            let (mut anchor, mut head) = (0usize, 0usize);
            assert_eq!(
                unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) },
                KestrelStatus::Ok
            );
            let text = unsafe { ffi_editor_text(ed) };
            text[..head.min(text.len())].matches('\n').count()
        }

        let text30: String = (0..30)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text30_c = CString::new(text30).unwrap();
        let ed = unsafe { kestrel_editor_open(text30_c.as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Disabled / null errors.
            for status in [
                kestrel_editor_vim_set_page_lines(ed, 4),
                kestrel_editor_vim_set_wrap_width(ed, 5),
                kestrel_editor_vim_set_shiftwidth(ed, 4),
            ] {
                assert_eq!(status, KestrelStatus::InvalidArgument);
            }
            assert_eq!(
                kestrel_editor_vim_set_commentstring(ed, c"/* %s */".as_ptr()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_set_page_lines(std::ptr::null_mut(), 4),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_commentstring(ed, std::ptr::null()),
                KestrelStatus::NullString
            );

            // Page size 4: <C-f> lands 4 lines down, <C-b> returns.
            assert_eq!(kestrel_editor_vim_set_page_lines(ed, 4), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-f>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 4);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-b>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 0);
            // Half page is half of the configured size.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-d>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 2);

            // The setter survives an external-edit reseed (#305 carry-over).
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-f>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 2 + 4);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Wrap width makes the shipped expr `j`/`gj` display motions work.
        let ed = unsafe { kestrel_editor_open(c"abcdefghij\nsecond".as_ptr()) };
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_set_wrap_width(ed, 5), KestrelStatus::Ok);
            // Shipped config is nowrap; <leader>uw toggles wrap on.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c" uw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"j".as_ptr()),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (0usize, 0usize);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!(head, 5, "gj to the second display segment");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Shiftwidth drives visual indent; commentstring drives gcc.
        let ed = unsafe { kestrel_editor_open(c"a\nb".as_ptr()) };
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_set_shiftwidth(ed, 4), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"Vj>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "    a\n    b");
            assert_eq!(
                kestrel_editor_vim_set_commentstring(ed, c"/* %s */".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<Esc>gcc".as_ptr()),
                KestrelStatus::Ok
            );
            // Cursor rests on the second line after the visual indent,
            // so <Esc>gcc comments that line with the explicit token.
            assert_eq!(ffi_editor_text(ed), "    a\n    /* b */");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }

        // Viewport top drives H/M/L; zt repositions it (#528).
        let ed = unsafe { kestrel_editor_open(text30_c.as_ptr()) };
        unsafe {
            assert_eq!(
                kestrel_editor_vim_set_viewport_top(ed, 10),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_set_viewport_top(std::ptr::null_mut(), 10),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_set_page_lines(ed, 10), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_viewport_top(ed, 10),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"M".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 15, "M: middle of top=10 height=10");
            // zt puts the cursor line (15) at the top: M moves to 20.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"zt".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"M".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 20);
            // A frame syncs the shell viewport (top 5, height 10):
            // M lands on line 10.
            let mut blob = KestrelString::EMPTY;
            assert_eq!(
                kestrel_frame(ed, 5, 10, 800.0, &mut blob),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"M".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(head_line(ed), 10);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_feed_effects_drain_through_c_abi() {
        // #306: command/message/ex effects of a feed must reach the
        // shell instead of being dropped. Ex-command effects are
        // config-independent, so they pin the drain mechanics on
        // any branch; leader-mapped effects use the same path.
        let ed = unsafe { kestrel_editor_open(c"hello".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Disabled: drain refuses.
            assert_eq!(
                kestrel_editor_vim_effects(ed, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_effects(std::ptr::null_mut(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_effects(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // Motion-only feed: nothing to drain.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"l".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(take_ffi_string(&out), "[]");

            // :bd emits the buffer.close command effect.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":bd<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(
                drained.contains("\"kind\":\"command\"")
                    && drained.contains("\"id\":\"buffer.close\""),
                "{drained}"
            );
            // Drained: a second call is empty.
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(take_ffi_string(&out), "[]");

            // :registers emits its listing command.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":registers<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(drained.contains("vim.showRegisters"), "{drained}");

            // Disabling clears any undrained effects.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":bd<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 0), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_insert_ctrl_kills_and_unconsumed_signal_through_c_abi() {
        // Issue #352: with the shipped config loaded on enable,
        // Insert <C-w>/<C-u>/<C-h> edit through the bridge and
        // return Ok; an unmapped Insert Ctrl key returns
        // `Unconsumed`, rides the retained effects, and shows in
        // the status JSON — so the shell can fall back to its own
        // handling instead of the key vanishing.
        let ed = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            let mut out = KestrelString::EMPTY;

            assert_eq!(
                kestrel_editor_vim_feed(ed, c"A".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-w>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "hello ");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"xy".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-u>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"zz".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-h>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "z");

            // Unmapped in Insert (<C-g>n is the completion-next
            // mapping): signalled, applied nowhere, still drained
            // as an effect for shells that poll effects per feed.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-n>".as_ptr()),
                KestrelStatus::Unconsumed
            );
            assert_eq!(ffi_editor_text(ed), "z", "unconsumed key edits nothing");
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(
                drained.contains("\"kind\":\"unconsumed_key\"")
                    && drained.contains("\"key\":\"<C-N>\""),
                "{drained}"
            );
            assert_eq!(kestrel_editor_vim_status(ed, &mut out), KestrelStatus::Ok);
            let status = take_ffi_string(&out);
            assert!(
                status.contains("\"last_unconsumed_key\":\"<C-N>\""),
                "{status}"
            );

            // A mapped Insert Ctrl key (<C-s> SaveAll) is consumed:
            // Ok, command effect, and the signal clears.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<C-s>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_editor_vim_effects(ed, &mut out), KestrelStatus::Ok);
            let drained = take_ffi_string(&out);
            assert!(drained.contains("editor.saveAll"), "{drained}");
            assert_eq!(kestrel_editor_vim_status(ed, &mut out), KestrelStatus::Ok);
            let status = take_ffi_string(&out);
            assert!(status.contains("\"last_unconsumed_key\":null"), "{status}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_clipboard_callbacks_through_c_abi() {
        // #350: clipboard=unnamedplus (shipped config) reaches the
        // shell pasteboard on the editor path, and the installed
        // backend survives an external-edit reseed.
        struct FfiClipboard {
            stored: String,
            sets: usize,
        }
        unsafe extern "C" fn ffi_clip_get(data: *mut c_void, out: *mut KestrelString) -> i32 {
            let clip = unsafe { &mut *(data as *mut FfiClipboard) };
            if clip.stored.is_empty() {
                0
            } else {
                let status = unsafe {
                    crate::kestrel_string_clone(clip.stored.as_ptr(), clip.stored.len(), out)
                };
                (status == KestrelStatus::Ok) as i32
            }
        }
        unsafe extern "C" fn ffi_clip_set(
            data: *mut c_void,
            text: *const c_char,
            _kind: i32,
            _width: usize,
        ) {
            let clip = unsafe { &mut *(data as *mut FfiClipboard) };
            clip.sets += 1;
            clip.stored = unsafe { CStr::from_ptr(text) }
                .to_string_lossy()
                .into_owned();
        }

        let ed = unsafe { kestrel_editor_open(c"hello world".as_ptr()) };
        assert!(!ed.is_null());
        let mut clip = FfiClipboard {
            stored: String::new(),
            sets: 0,
        };
        unsafe {
            // Disabled / null errors.
            assert_eq!(
                kestrel_editor_vim_set_clipboard_callbacks(
                    ed,
                    Some(ffi_clip_get),
                    &mut clip as *mut FfiClipboard as *mut c_void,
                    Some(ffi_clip_set),
                    &mut clip as *mut FfiClipboard as *mut c_void,
                ),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_set_clipboard_callbacks(
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null_mut(),
                ),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_clipboard_callbacks(
                    ed,
                    Some(ffi_clip_get),
                    &mut clip as *mut FfiClipboard as *mut c_void,
                    Some(ffi_clip_set),
                    &mut clip as *mut FfiClipboard as *mut c_void,
                ),
                KestrelStatus::Ok
            );

            // Yank mirrors to the (test) pasteboard.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"yiw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(clip.stored, "hello");
            assert!(clip.sets >= 1);

            // Unnamed reads prefer pasteboard content: seed it, put it.
            clip.stored = "seeded".to_string();
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"p".as_ptr()),
                KestrelStatus::Ok
            );
            assert!(
                ffi_editor_text(ed).contains("seeded"),
                "{}",
                ffi_editor_text(ed)
            );

            // External edit + feed reseeds the bridge; the backend
            // must survive (yank reaches the pasteboard again).
            clip.stored = "seeded".to_string();
            let sets_before = clip.sets;
            assert_eq!(
                kestrel_editor_insert_text(ed, c"!".as_ptr()),
                KestrelStatus::Ok
            );
            while ffi_next_event(ed).is_some() {}
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"yiw".as_ptr()),
                KestrelStatus::Ok
            );
            assert!(
                clip.sets > sets_before,
                "yank after reseed reached pasteboard"
            );
            assert_ne!(clip.stored, "seeded");

            // Null callbacks restore the in-memory clipboard.
            assert_eq!(
                kestrel_editor_vim_set_clipboard_callbacks(
                    ed,
                    None,
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null_mut(),
                ),
                KestrelStatus::Ok
            );
            let sets_before = clip.sets;
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"yiw".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(clip.sets, sets_before);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_easymotion_through_c_abi() {
        // #473: begin/labels/setter on the editor path mirror the
        // pure kestrel_vim_* easymotion exports, and a label fed
        // through kestrel_editor_vim_feed resolves the jump.
        unsafe fn status_json(ed: *mut KestrelEditor) -> serde_json::Value {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_editor_vim_status(ed, &mut out) },
                KestrelStatus::Ok
            );
            serde_json::from_str(&unsafe { take_ffi_string(&out) }).unwrap()
        }

        let ed = unsafe { kestrel_editor_open(c"axaxax".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Vim disabled: InvalidArgument across the easymotion surface.
            assert_eq!(
                kestrel_editor_vim_easymotion_begin(ed, 1, c"a".as_ptr(), &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_easymotion_labels(ed, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_set_easymotion_overlay(ed, 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_easymotion_begin(
                    std::ptr::null_mut(),
                    1,
                    c"a".as_ptr(),
                    &mut out
                ),
                KestrelStatus::NullHandle
            );

            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_set_easymotion_overlay(ed, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                status_json(ed)["easymotion_overlay"],
                serde_json::json!(true)
            );

            // Bad kind / wrong-length target are rejected, no state change.
            assert_eq!(
                kestrel_editor_vim_easymotion_begin(ed, 9, c"a".as_ptr(), &mut out),
                KestrelStatus::InvalidArgument
            );

            assert_eq!(
                kestrel_editor_vim_easymotion_begin(ed, 1, c"a".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let expected = serde_json::json!([
                {"label": "a", "offset": 2},
                {"label": "s", "offset": 4},
            ]);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&take_ffi_string(&out)).unwrap(),
                expected
            );
            assert_eq!(
                kestrel_editor_vim_easymotion_labels(ed, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&take_ffi_string(&out)).unwrap(),
                expected
            );
            assert_eq!(status_json(ed)["easymotion_labels"], expected);

            // The label keypress resolves through the normal feed.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"s".as_ptr()),
                KestrelStatus::Ok
            );
            let status = status_json(ed);
            assert_eq!(status["cursor"], serde_json::json!(4));
            assert_eq!(status["easymotion_labels"], serde_json::json!([]));

            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_status_and_which_key_hints_through_c_abi() {
        // #349: the shell reads status-line state and the
        // Which-Key popup from the editor path, mirroring the
        // pure kestrel_vim_status / kestrel_vim_which_key_hints.
        unsafe fn status_json(ed: *mut KestrelEditor) -> serde_json::Value {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_editor_vim_status(ed, &mut out) },
                KestrelStatus::Ok
            );
            serde_json::from_str(&unsafe { take_ffi_string(&out) }).unwrap()
        }
        unsafe fn hints_json(ed: *mut KestrelEditor) -> serde_json::Value {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_editor_vim_which_key_hints(ed, &mut out) },
                KestrelStatus::Ok
            );
            serde_json::from_str(&unsafe { take_ffi_string(&out) }).unwrap()
        }

        let ed = unsafe { kestrel_editor_open(c"one two one".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Disabled / null errors zero the out-string.
            assert_eq!(
                kestrel_editor_vim_status(ed, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_which_key_hints(ed, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_vim_status(std::ptr::null_mut(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_status(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_which_key_hints(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // Shipped config: display options + 200ms which-key delay.
            let status = status_json(ed);
            assert_eq!(status["mode"], "normal");
            assert_eq!(status["options"]["number"], true);
            assert_eq!(status["options"]["relativenumber"], true);
            assert_eq!(status["options"]["wrap"], false);
            assert_eq!(status["options"]["scrolloff"], 4);
            assert_eq!(status["options"]["sidescrolloff"], 8);
            // #632: engine viewport top rides beside the scroll
            // options (and at the top level) so the shell can
            // follow engine-driven scrolls.
            assert_eq!(status["options"]["viewport_top"], 0);
            assert_eq!(status["viewport_top"], 0);
            assert_eq!(status["options"]["timeoutlen"], 500);
            assert_eq!(status["options"]["which_key"], true);
            assert_eq!(status["which_key_delay_ms"], 200);

            // Typed :set toggles are reflected in the next status.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":set number!<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(status_json(ed)["options"]["number"], false);

            // Which-Key: leader-level groups, then the f-group leaves.
            let hints = hints_json(ed);
            let descs: Vec<&str> = hints
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["description"].as_str().unwrap())
                .collect();
            assert!(descs.contains(&"Files"), "{descs:?}");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c" ".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(status_json(ed)["pending_mapping"], " ");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"f".as_ptr()),
                KestrelStatus::Ok
            );
            let hints = hints_json(ed);
            let descs: Vec<&str> = hints
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["description"].as_str().unwrap())
                .collect();
            assert!(descs.contains(&"Find file"), "{descs:?}");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<Esc>".as_ptr()),
                KestrelStatus::Ok
            );

            // Status mirrors search typing (input + incsearch preview).
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"/tw".as_ptr()),
                KestrelStatus::Ok
            );
            let status = status_json(ed);
            assert_eq!(status["search_input"]["text"], "tw");
            assert_eq!(status["search_input"]["direction"], "forward");
            assert!(status["incsearch_preview"].is_array(), "{status}");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<CR>".as_ptr()),
                KestrelStatus::Ok
            );

            // Pending operator + ex input mirror the pure status.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"2".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(status_json(ed)["typed_count"], 2);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"d".as_ptr()),
                KestrelStatus::Ok
            );
            // Shipped config maps `ds` (surround delete), so a lone
            // `d` is a buffered mapping prefix, not yet the delete
            // operator: status shows the pending mapping + count
            // the shell's showcmd line needs. The operator itself
            // resolves when the motion/choice key arrives.
            let status = status_json(ed);
            assert_eq!(status["pending_mapping"], "d");
            assert_eq!(status["typed_count"], 2);
            assert_eq!(status["pending_operator"], serde_json::Value::Null);
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"w".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<Esc>".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c":bd".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(status_json(ed)["ex_input"], "bd");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_load_shipped_ideavimrc_export_restores_shipped_config() {
        // #360 remainder: the explicit reload-to-shipped export
        // mirrors the standalone handle. Enabling Vim loads the
        // shipped config (#304); a shell-supplied empty config
        // drops `jj`; reloading the shipped config restores it.
        let ed = unsafe { kestrel_editor_open(c"one two".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Disabled: refuses and zeroes the out-string.
            assert_eq!(
                kestrel_editor_vim_load_shipped_ideavimrc(ed, &mut out),
                KestrelStatus::InvalidArgument
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);

            // Replace the shipped config with an empty one: `jj`
            // no longer escapes, the presses insert literally.
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            for keys in ["i", "j", "j"] {
                assert_eq!(
                    kestrel_editor_vim_feed(ed, CString::new(keys).unwrap().as_ptr()),
                    KestrelStatus::Ok
                );
            }
            let mut mode = 99;
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 1, "without the shipped mapping jj inserts");
            assert_eq!(ffi_editor_text(ed), "jjone two");
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"<Esc>".as_ptr()),
                KestrelStatus::Ok
            );

            // Reload the shipped config: clean diagnostics, and
            // `jj` escapes again without inserting.
            assert_eq!(
                kestrel_editor_vim_load_shipped_ideavimrc(ed, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            for keys in ["i", "j", "j"] {
                assert_eq!(
                    kestrel_editor_vim_feed(ed, CString::new(keys).unwrap().as_ptr()),
                    KestrelStatus::Ok
                );
            }
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 0, "jj left Insert mode after shipped reload");
            assert_eq!(ffi_editor_text(ed), "jjone two");

            // Null out / null handle reporting.
            assert_eq!(
                kestrel_editor_vim_load_shipped_ideavimrc(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_vim_load_shipped_ideavimrc(std::ptr::null_mut(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn display_option_exports_and_vim_toggle_sync() {
        // Issue #519: the shipped toggles (<leader>uw/ul/uL) must
        // reach the EditorConfig the frame renderer reads, and the
        // shell must have direct C exports for the same switches.
        let ed = unsafe { kestrel_editor_open(c"l1\nl2\nl3".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            // Null-handle reporting for every new export.
            for status in [
                kestrel_editor_set_wrap_enabled(std::ptr::null_mut(), 1),
                kestrel_editor_set_show_gutter(std::ptr::null_mut(), 1),
                kestrel_editor_set_absolute_line_numbers(std::ptr::null_mut(), 1),
                kestrel_editor_set_relative_line_numbers(std::ptr::null_mut(), 1),
            ] {
                assert_eq!(status, KestrelStatus::NullHandle);
            }

            // Enabling Vim loads the shipped config (nowrap, number
            // + relativenumber) and syncs it onto the editor.
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
            let config = |ed: *mut KestrelEditor| {
                state_ref(ed).expect("live editor").editor.config().clone()
            };
            let cfg = config(ed);
            assert!(!cfg.wrap_enabled, "shipped nowrap");
            assert!(cfg.show_gutter && cfg.absolute_line_numbers && cfg.relative_line_numbers);

            // <leader>uw through the editor Vim feed flips wrap in
            // the render config (not just VimOptions).
            assert_eq!(
                kestrel_editor_vim_feed(ed, c" uw".as_ptr()),
                KestrelStatus::Ok
            );
            assert!(config(ed).wrap_enabled, "<leader>uw reached EditorConfig");

            // Direct exports flip individual switches.
            assert_eq!(kestrel_editor_set_wrap_enabled(ed, 0), KestrelStatus::Ok);
            assert!(!config(ed).wrap_enabled);
            assert_eq!(
                kestrel_editor_set_relative_line_numbers(ed, 0),
                KestrelStatus::Ok
            );
            assert!(!config(ed).relative_line_numbers);
            assert_eq!(kestrel_editor_set_show_gutter(ed, 0), KestrelStatus::Ok);
            assert!(!config(ed).show_gutter);
            assert_eq!(
                kestrel_editor_set_absolute_line_numbers(ed, 0),
                KestrelStatus::Ok
            );
            assert!(!config(ed).absolute_line_numbers);

            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn vim_enable_loads_shipped_ideavimrc_and_load_export_replaces_it() {
        // #304 parity: enabling Vim on an editor must apply Will's
        // shipped ideavimrc — smartcase search and `jj` escape only
        // work with it loaded (bare VimState defaults fail both).
        let ed = unsafe { kestrel_editor_open(c"one two".as_ptr()) };
        assert!(!ed.is_null());
        unsafe {
            let mut out = KestrelString::EMPTY;
            // Disabled: load refuses and zeroes the out-string.
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"set number\n".as_ptr(), &mut out),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);

            // Smartcase: /ONE matches "one" (ignorecase+smartcase
            // from the shipped config). Park the cursor at the end
            // first so the wrap is observable.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"G".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"/ONE<CR>".as_ptr()),
                KestrelStatus::Ok
            );
            let (mut anchor, mut head) = (9, 9);
            assert_eq!(
                kestrel_editor_selection_utf16(ed, &mut anchor, &mut head),
                KestrelStatus::Ok
            );
            assert_eq!(head, 0, "smartcase /ONE wrapped to \"one\"");

            // jj escape from the shipped config.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"i".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"j".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"j".as_ptr()),
                KestrelStatus::Ok
            );
            let mut mode = 99;
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 0, "jj left Insert mode");
            assert_eq!(ffi_editor_text(ed), "one two", "jj inserted nothing");

            // load_ideavimrc diagnostics: unknown option warns with
            // its line; an empty file is clean and drops `jj`.
            let bad = CString::new("set frobnicate=3\n").unwrap();
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, bad.as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            let diags = take_ffi_string(&out);
            assert!(
                diags.contains("E518") && diags.contains("\"line\":1"),
                "{diags}"
            );
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"\n".as_ptr(), &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(take_ffi_string(&out), "[]");
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, std::ptr::null(), &mut out),
                KestrelStatus::NullString
            );
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(std::ptr::null_mut(), c"\n".as_ptr(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_vim_load_ideavimrc(ed, c"\n".as_ptr(), std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // The replacement (empty) config has no jj mapping:
            // two j's now type literally and stay in Insert.
            assert_eq!(
                kestrel_editor_vim_feed(ed, c"ijj".as_ptr()),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "jjone two");
            assert_eq!(kestrel_editor_vim_mode(ed, &mut mode), KestrelStatus::Ok);
            assert_eq!(mode, 1, "still Insert without the jj mapping");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn indent_language_through_c_abi_drives_newline() {
        // Regression (#343): auto-indent was unreachable from the
        // shell — InsertNewline only copied the line's indent.
        unsafe {
            // Java (code 8): Enter after `{` adds one 4-space level.
            let ed = kestrel_editor_open(c"class Day01 {".as_ptr());
            assert!(!ed.is_null());
            assert_eq!(
                kestrel_editor_set_indent_language(std::ptr::null_mut(), 8),
                KestrelStatus::NullHandle
            );
            assert_eq!(kestrel_editor_set_indent_language(ed, 8), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 13, 13),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n    ");

            // Unknown codes change nothing: Java auto-indent stays on.
            for code in [9, -2, i32::MAX] {
                assert_eq!(
                    kestrel_editor_set_indent_language(ed, code),
                    KestrelStatus::InvalidArgument,
                    "code {code}"
                );
            }
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n    \n    ");

            // -1 clears: Enter now only copies the current line's indent.
            assert_eq!(
                kestrel_editor_set_indent_language(ed, -1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n    \n    \n    ");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);

            // Rust (code 2): before a closer, Enter dedents to column 0.
            let ed = kestrel_editor_open(c"fn main() {}".as_ptr());
            assert_eq!(kestrel_editor_set_indent_language(ed, 2), KestrelStatus::Ok);
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 11, 11),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "fn main() {\n}");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn indent_options_tabs_and_defaults_through_c_abi() {
        unsafe {
            // Tabs unit for Java.
            let ed = kestrel_editor_open(c"class Day01 {".as_ptr());
            assert_eq!(
                kestrel_editor_set_indent_options(std::ptr::null_mut(), 8, 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_set_indent_options(ed, 8, 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_set_selection_utf16(ed, 13, 13),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n\t");

            // use_tabs == 0 restores the language default (4 spaces).
            assert_eq!(
                kestrel_editor_set_indent_options(ed, 8, 0),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n\t\n    ");

            // Unknown language code: error, previous setting kept
            // (the next Enter still indents by the Java default).
            assert_eq!(
                kestrel_editor_set_indent_options(ed, 42, 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_handle_command(
                    ed,
                    KestrelCommand::InsertNewline.as_i32(),
                    std::ptr::null()
                ),
                KestrelStatus::Ok
            );
            assert_eq!(ffi_editor_text(ed), "class Day01 {\n\t\n    \n    ");
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn command_and_event_kind_codes_round_trip() {
        for cmd in KestrelCommand::ALL {
            assert_eq!(KestrelCommand::from_i32(cmd.as_i32()), Some(cmd));
        }
        assert_eq!(KestrelCommand::from_i32(-1), None);
        assert_eq!(KestrelCommand::from_i32(17), None);
        for kind in KestrelEventKind::ALL {
            assert_eq!(KestrelEventKind::from_i32(kind.as_i32()), Some(kind));
        }
        assert_eq!(KestrelEventKind::from_i32(4), None);
    }

    /// Arbitrary UTF-16 offsets never panic: setting a selection
    /// from them always succeeds (clamped) and reading it back
    /// yields in-document offsets.
    #[test]
    fn prop_utf16_selection_never_panics() {
        property(
            gens::tuple((
                gens::vec(gens::char().filter(|c| *c != '\0'), 0..40)
                    .map(|cs| cs.into_iter().collect::<String>()),
                gens::u32_range(u32::MIN..=u32::MAX),
                gens::u32_range(u32::MIN..=u32::MAX),
            )),
            |_cx, (text, a, b): (String, u32, u32)| {
                let c_text = CString::new(text.clone()).unwrap();
                let ed = unsafe { kestrel_editor_open(c_text.as_ptr()) };
                prop_assert!(!ed.is_null());
                let len16 = unsafe { kestrel_editor_len_utf16(ed) };
                prop_assert_eq!(len16, text.encode_utf16().count());
                let status =
                    unsafe { kestrel_editor_set_selection_utf16(ed, a as usize, b as usize) };
                prop_assert_eq!(status, KestrelStatus::Ok);
                let (mut anchor, mut head) = (usize::MAX, usize::MAX);
                prop_assert_eq!(
                    unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) },
                    KestrelStatus::Ok
                );
                prop_assert!(anchor <= len16 && head <= len16);
                prop_assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Arbitrary command codes + optional text: known codes apply
    /// (or report the text error), unknown codes are rejected —
    /// and the editor always stays usable afterwards.
    #[test]
    fn prop_handle_command_any_code_never_panics() {
        property(
            gens::tuple((gens::i32_range(i32::MIN..=i32::MAX), gens::bool())),
            |_cx, (code, insert): (i32, bool)| {
                let ed = unsafe { kestrel_editor_open(c"seed text".as_ptr()) };
                prop_assert!(!ed.is_null());
                let text_arg = if insert {
                    c"z".as_ptr()
                } else {
                    std::ptr::null()
                };
                let status = unsafe { kestrel_editor_handle_command(ed, code, text_arg) };
                match KestrelCommand::from_i32(code) {
                    Some(cmd) if cmd.needs_text() && !insert => {
                        prop_assert_eq!(status, KestrelStatus::NullString);
                    }
                    Some(_) => prop_assert_eq!(status, KestrelStatus::Ok),
                    None => prop_assert_eq!(status, KestrelStatus::InvalidArgument),
                }
                prop_assert_eq!(
                    unsafe { kestrel_editor_insert_text(ed, c"!".as_ptr()) },
                    KestrelStatus::Ok
                );
                prop_assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Producer-queued events drain FIFO through the C ABI.
    #[test]
    fn prop_event_queue_fifo() {
        property(
            gens::vec(
                gens::vec(gens::char(), 0..20).map(|cs| cs.into_iter().collect::<String>()),
                0..8,
            ),
            |_cx, messages: Vec<String>| {
                let ed = unsafe { kestrel_editor_open(std::ptr::null()) };
                prop_assert!(!ed.is_null());
                unsafe {
                    for (i, message) in messages.iter().enumerate() {
                        (*ed).inner.push_diagnostic(1, i, i, message);
                    }
                    for (i, message) in messages.iter().enumerate() {
                        let ev = ffi_next_event(ed).expect("queued event");
                        prop_assert_eq!(ev.0, KestrelEventKind::Diagnostic);
                        prop_assert_eq!(ev.3, i);
                        prop_assert_eq!(&ev.5, message);
                    }
                    prop_assert!(ffi_next_event(ed).is_none());
                }
                prop_assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn frame_info_c_abi_pre_and_post_frame_shape_and_errors() {
        // #741 slice 9: FrameInfo JSON is additive and has the exact
        // pre-frame zero/null/empty shape; post-frame rows carry fold
        // summaries on closed headers.
        unsafe {
            let ed = kestrel_editor_open(c"a\nb\nc".as_ptr());
            assert!(!ed.is_null());
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                kestrel_editor_frame_info(ed, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_frame_info(std::ptr::null(), &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(take_ffi_string(&out), "");
            assert_eq!(kestrel_editor_frame_info(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(
                take_ffi_string(&out),
                "{\"first_row\":0,\"row_count\":0,\"total_display_rows\":0,\
                 \"total_logical_lines\":0,\"first_logical_line\":null,\
                 \"last_logical_line\":null,\"anchored_first_row\":0,\"rows\":[]}"
            );
            let _ = ffi_frame_at(ed, 0, 2, 400.0);
            assert_eq!(kestrel_editor_frame_info(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(
                take_ffi_string(&out),
                "{\"first_row\":0,\"row_count\":2,\"total_display_rows\":3,\
                 \"total_logical_lines\":3,\"first_logical_line\":0,\
                 \"last_logical_line\":1,\"anchored_first_row\":0,\"rows\":[\
                 {\"display_row\":0,\"logical_line\":0,\"fold\":null},\
                 {\"display_row\":1,\"logical_line\":1,\"fold\":null}]}"
            );
            let starts = [0usize];
            let ends = [1usize];
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), ends.as_ptr(), 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 0, -1),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 2, 400.0);
            assert_eq!(kestrel_editor_frame_info(ed, &mut out), KestrelStatus::Ok);
            assert_eq!(
                take_ffi_string(&out),
                "{\"first_row\":0,\"row_count\":2,\"total_display_rows\":2,\
                 \"total_logical_lines\":3,\"first_logical_line\":0,\
                 \"last_logical_line\":2,\"anchored_first_row\":0,\"rows\":[\
                 {\"display_row\":0,\"logical_line\":0,\"fold\":\
                 {\"hidden_lines\":1,\"level\":1,\"end_line\":1}},\
                 {\"display_row\":1,\"logical_line\":2,\"fold\":null}]}"
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn display_row_mapping_exports_roundtrip_and_errors() {
        // #741 slice 9: display_row_count + row mapping queries take
        // width_points, sanitise it like kestrel_frame, round-trip in
        // unwrapped and wrapped modes, map hidden lines to their fold
        // header, and report OutOfRange/null errors cleanly.
        unsafe {
            let ed = kestrel_editor_open(
                c"abcdefghij klmnopqrst uvwxyz\nsecond line is short\nthird line".as_ptr(),
            );
            assert!(!ed.is_null());
            let mut out = 0usize;
            assert_eq!(
                kestrel_editor_display_row_count(ed, 400.0, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, 3, "unwrapped no-fold rows equal logical lines");
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(ed, 400.0, 2, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, 2);
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 400.0, 2, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(out, 2);

            assert_eq!(
                kestrel_editor_display_row_count(std::ptr::null_mut(), 400.0, &mut out),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_display_row_count(ed, 400.0, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(
                    std::ptr::null_mut(),
                    400.0,
                    0,
                    &mut out
                ),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(ed, 400.0, 0, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(
                    std::ptr::null_mut(),
                    400.0,
                    0,
                    &mut out
                ),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 400.0, 0, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            out = 99;
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(ed, 400.0, 3, &mut out),
                KestrelStatus::OutOfRange
            );
            assert_eq!(out, 0);
            out = 99;
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 400.0, 3, &mut out),
                KestrelStatus::OutOfRange
            );
            assert_eq!(out, 0);

            assert_eq!(kestrel_editor_set_wrap_enabled(ed, 1), KestrelStatus::Ok);
            let mut narrow = 0usize;
            let mut wide = 0usize;
            assert_eq!(
                kestrel_editor_display_row_count(ed, 80.0, &mut narrow),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_display_row_count(ed, 2000.0, &mut wide),
                KestrelStatus::Ok
            );
            assert!(narrow > wide, "narrow width wraps into more display rows");
            assert_eq!(wide, 3);
            let mut previous_line = 0usize;
            for row in 0..narrow {
                let mut line = 0usize;
                assert_eq!(
                    kestrel_editor_logical_line_for_display_row(ed, 80.0, row, &mut line),
                    KestrelStatus::Ok
                );
                assert!(line >= previous_line);
                previous_line = line;
                let mut start = 0usize;
                assert_eq!(
                    kestrel_editor_display_row_for_logical_line(ed, 80.0, line, &mut start),
                    KestrelStatus::Ok
                );
                assert!(start <= row);
                let mut back = 0usize;
                assert_eq!(
                    kestrel_editor_logical_line_for_display_row(ed, 80.0, start, &mut back),
                    KestrelStatus::Ok
                );
                assert_eq!(back, line);
            }
            let mut nan_rows = 0usize;
            let mut zero_rows = 0usize;
            assert_eq!(
                kestrel_editor_display_row_count(ed, f32::NAN, &mut nan_rows),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_display_row_count(ed, 0.0, &mut zero_rows),
                KestrelStatus::Ok
            );
            assert_eq!(nan_rows, zero_rows, "NaN sanitises like frame width");
            assert_eq!(nan_rows, 3);
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(ed, 80.0, narrow, &mut out),
                KestrelStatus::OutOfRange
            );

            let starts = [1usize];
            let ends = [2usize];
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), ends.as_ptr(), 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 1, -1),
                KestrelStatus::Ok
            );
            let mut header_row = 0usize;
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 80.0, 1, &mut header_row),
                KestrelStatus::Ok
            );
            let mut hidden_row = 0usize;
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 80.0, 2, &mut hidden_row),
                KestrelStatus::Ok
            );
            assert_eq!(hidden_row, header_row, "hidden line maps to fold header");
            let mut mapped_line = 0usize;
            assert_eq!(
                kestrel_editor_logical_line_for_display_row(ed, 80.0, header_row, &mut mapped_line),
                KestrelStatus::Ok
            );
            assert_eq!(mapped_line, 1);
            assert_eq!(
                kestrel_editor_display_row_for_logical_line(ed, 80.0, 3, &mut out),
                KestrelStatus::OutOfRange
            );
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn fold_action_c_abi_spellings_counts_and_errors() {
        // #741 slice 9: the non-Vim fold_action export takes FoldAction
        // spellings, clamps counts (0 -> 1, negative = none), targets
        // enclosing folds from hidden lines, and rejects bad input.
        unsafe {
            let ed = kestrel_editor_open(c"L0\nL1\nL2\nL3\nL4\nL5\nL6\nL7".as_ptr());
            assert!(!ed.is_null());
            let starts = [0usize, 1usize];
            let ends = [5usize, 3usize];
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), ends.as_ptr(), 2),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert_eq!(state.editor.fold_ranges().len(), 2);
                assert_eq!(state.editor.fold_ranges()[0].level, 1);
                assert_eq!(state.editor.fold_ranges()[1].level, 2);
            }
            let hidden = |ed: *mut KestrelEditor| -> Vec<Range<usize>> {
                (*ed).inner.editor.fold_state().hidden_lines().to_vec()
            };
            assert_eq!(
                kestrel_editor_fold_action(std::ptr::null_mut(), c"close".as_ptr(), 0, -1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_fold_action(ed, std::ptr::null(), 0, -1),
                KestrelStatus::NullString
            );
            let bad_utf8 = b"\xFF\0";
            assert_eq!(
                kestrel_editor_fold_action(ed, bad_utf8.as_ptr().cast(), 0, -1),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_editor_fold_action(ed, c"explode".as_ptr(), 0, -1),
                KestrelStatus::InvalidArgument
            );
            assert!(hidden(ed).is_empty(), "rejected actions leave state alone");

            // count 0 clamps to 1: closes only the innermost fold.
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 2, 0),
                KestrelStatus::Ok
            );
            assert_eq!(hidden(ed), vec![2..4]);
            // Hidden line 2 targets header line 1; open has no count.
            assert_eq!(
                kestrel_editor_fold_action(ed, c"open".as_ptr(), 2, -1),
                KestrelStatus::Ok
            );
            assert!(hidden(ed).is_empty());
            // count 2 closes both enclosing folds.
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 2, 2),
                KestrelStatus::Ok
            );
            assert_eq!(hidden(ed), vec![1..6]);
            // One close-level step from foldlevel 0 opens the outer fold
            // and leaves the inner level-2 fold closed.
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close_all".as_ptr(), 0, -1),
                KestrelStatus::Ok
            );
            assert_eq!(hidden(ed), vec![1..6]);
            assert_eq!(
                kestrel_editor_fold_action(ed, c"fold_less".as_ptr(), 0, 1),
                KestrelStatus::Ok
            );
            assert_eq!(hidden(ed), vec![2..4]);
            assert_eq!(
                kestrel_editor_fold_action(ed, c"fold_less".as_ptr(), 0, 1),
                KestrelStatus::Ok
            );
            assert!(hidden(ed).is_empty());
            assert_eq!(
                kestrel_editor_fold_action(ed, c"fold_more".as_ptr(), 0, 1),
                KestrelStatus::Ok
            );
            assert_eq!(hidden(ed), vec![2..4]);
            assert_eq!(
                kestrel_editor_fold_action(ed, c"open_all".as_ptr(), 0, -1),
                KestrelStatus::Ok
            );
            assert!(hidden(ed).is_empty());

            for spelling in [
                "close",
                "open",
                "toggle",
                "close_recursive",
                "open_recursive",
                "toggle_recursive",
                "open_at_cursor",
                "update",
                "reset",
                "fold_more",
                "fold_less",
                "close_all",
                "open_all",
            ] {
                let action = CString::new(spelling).unwrap();
                assert_eq!(
                    kestrel_editor_fold_action(ed, action.as_ptr(), 0, -1),
                    KestrelStatus::Ok,
                    "spelling {spelling}"
                );
            }
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_fold_ranges_c_abi_manual_precedence_clear_and_errors() {
        // #741 slice 9: set_fold_ranges installs row-pair manual ranges,
        // takes precedence over syntax refresh while installed, clears
        // back to syntax folds on count 0, and validates its inputs.
        unsafe {
            let ed = kestrel_editor_open(c"public class A {\n    int x = 1;\n}".as_ptr());
            assert!(!ed.is_null());
            let starts = [0usize];
            let ends = [1usize];
            assert_eq!(
                kestrel_editor_set_fold_ranges(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0
                ),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, std::ptr::null(), std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, std::ptr::null(), ends.as_ptr(), 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );
            assert!((*ed).inner.editor.fold_ranges().is_empty());

            assert_eq!(
                kestrel_editor_set_language(ed, c"java".as_ptr()),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(!state.manual_folds);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(state.editor.fold_ranges()[0].end_row, 2);
            }
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), ends.as_ptr(), 1),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(state.syntax_language, Some(kestrel_syntax::Language::Java));
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(state.editor.fold_ranges()[0].start_row, 0);
                assert_eq!(state.editor.fold_ranges()[0].end_row, 1);
            }
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 0, -1),
                KestrelStatus::Ok
            );
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(state.manual_folds);
                assert_eq!(
                    state.editor.fold_state().hidden_lines().to_vec(),
                    vec![1..2]
                );
                let info = state.editor.last_frame_info().unwrap();
                let lines: Vec<usize> = info.rows.iter().map(|r| r.logical_line).collect();
                assert_eq!(lines, vec![0, 2]);
            }
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, std::ptr::null(), std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );
            assert!((*ed).inner.manual_folds);
            assert_eq!((*ed).inner.editor.fold_ranges().len(), 1);

            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, std::ptr::null(), std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            {
                let state = &(*ed).inner;
                assert!(!state.manual_folds);
                assert!(state.folds_dirty);
                assert!(state.editor.fold_ranges().is_empty());
            }
            let _ = ffi_frame_at(ed, 0, 16, 800.0);
            {
                let state = &(*ed).inner;
                assert!(!state.manual_folds);
                assert_eq!(state.editor.fold_ranges().len(), 1);
                assert_eq!(state.editor.fold_ranges()[0].end_row, 2);
                assert!(state.editor.fold_state().hidden_lines().is_empty());
                assert_eq!(state.folds_version, Some(state.editor.buffer().version()));
            }
            let extreme_starts = [0usize, usize::MAX];
            let extreme_ends = [1usize, usize::MAX];
            assert_eq!(
                kestrel_editor_set_fold_ranges(
                    ed,
                    extreme_starts.as_ptr(),
                    extreme_ends.as_ptr(),
                    extreme_starts.len()
                ),
                KestrelStatus::Ok
            );
            let folds = (*ed).inner.editor.fold_ranges();
            assert_eq!(folds.len(), 1);
            assert_eq!(folds[0].end_row, 1);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }

    #[test]
    fn set_selection_line_col_reveals_hidden_line() {
        // #741 slice 9: programmatic jump-to-line reveals covering folds
        // before installing the caret (docs/vim-folds.md §3.4/§4.6).
        unsafe {
            let ed = kestrel_editor_open(c"L0\nL1\nL2\nL3\nL4".as_ptr());
            assert!(!ed.is_null());
            let starts = [0usize];
            let ends = [3usize];
            assert_eq!(
                kestrel_editor_set_fold_ranges(ed, starts.as_ptr(), ends.as_ptr(), 1),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_editor_fold_action(ed, c"close".as_ptr(), 0, -1),
                KestrelStatus::Ok
            );
            assert_eq!(
                (*ed).inner.editor.fold_state().hidden_lines().to_vec(),
                vec![1..4]
            );
            assert_eq!(
                kestrel_editor_set_selection_line_col(ed, 3, 1),
                KestrelStatus::Ok
            );
            assert!(
                (*ed).inner.editor.fold_state().hidden_lines().is_empty(),
                "jump revealed the hidden line"
            );
            assert_eq!(ffi_head_line(ed), 2);
            let before = (*ed).inner.editor.selections().clone();
            assert_eq!(
                kestrel_editor_set_selection_line_col(ed, 0, 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!((*ed).inner.editor.selections(), &before);
            assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
        }
    }
}
