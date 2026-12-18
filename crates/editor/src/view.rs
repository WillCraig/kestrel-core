//! The editor view: the keystroke-to-pixel owner of buffer, selections,
//! undo history, layout cache and (optionally) the soft-wrap map.
//!
//! [`Editor`] ties the merged building blocks together:
//!
//! - **Edits** go through the multi-cursor operations in [`crate::edit`]
//!   ([`insert_text`](crate::edit::insert_text), backspace, paste, …),
//!   each producing one [`Transaction`](crate::edit::Transaction) for the
//!   whole operation.
//! - **Undo** is a [`crate::undo::UndoTree`] over those transactions
//!   (`EditorUndoTree`): recording a transaction makes the whole
//!   multi-cursor operation exactly one undo step, and consecutive
//!   typing may group further under the tree's usual rules. See the
//!   `undo::Edit` impl for `edit::Transaction` in [`crate::edit`].
//! - **Movement** dispatches [`Motion`](crate::movement::Motion) through
//!   [`apply_motion`](crate::movement::apply_motion) per selection.
//! - **Frames** are produced by [`Editor::frame`], implemented in the
//!   sibling [`frame`](crate::frame) module. Only the visible rows are
//!   laid out (through a [`LayoutCache`]), against the viewport given by
//!   the shell; highlights are consumed opportunistically and never
//!   block frame production.
//!
//! The editor is deliberately single-owned and `&mut`-based, matching
//! the foreground-tree threading model in ARCHITECTURE.md: no locks are
//! held (or needed) across frames. Background consumers work on
//! [`Buffer::snapshot`]s obtained from [`Editor::snapshot`].
//!
//! # Example
//!
//! ```
//! use kestrel_editor::{Buffer, Editor, EditorCommand, Viewport};
//!
//! let mut editor = Editor::new(Buffer::from_text("hello world"));
//! editor
//!     .handle(EditorCommand::InsertText("say: ".to_owned()))
//!     .unwrap();
//! assert_eq!(editor.buffer().text(), "say: hello world");
//!
//! // One undo reverts the whole insertion (and restores the cursor).
//! editor.handle(EditorCommand::Undo).unwrap();
//! assert_eq!(editor.buffer().text(), "hello world");
//!
//! let frame = editor.frame(&Viewport::new(0, 1, 400.0));
//! assert!(!frame.primitives.is_empty());
//! ```

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::time::Instant;

use kestrel_syntax::indent::IndentOptions;
use kestrel_syntax::{FoldRange, Language};
use kestrel_text::layout::{sanitize_font_size, LayoutCache, MonospaceShaper};
use kestrel_text::wrap::{MonospaceWidth, WrapConfig, WrapMap};

use crate::dirty::{fingerprint_buffer, ExternalChange, SavedFingerprint};
use crate::edit;
use crate::find::{FindError, FindMatch, FindOptions};
use crate::fold::{FoldAction, FoldKey, FoldState, InstalledFold};
use crate::frame::HighlightSpan;
use crate::movement::{apply_motion, apply_motion_folded, Motion};
use crate::undo::{RecordOptions, UndoConfig, UndoTree};
use crate::{Buffer, EditError, Selection, SelectionSet};

/// The undo tree type backing [`Editor`]: multi-cursor transactions in,
/// selection sets out. One node is one [`Editor::handle`] edit operation
/// (consecutive typing transactions may group into one node).
pub type EditorUndoTree = UndoTree<edit::Transaction, SelectionSet>;

/// Default editor font size in points.
pub const DEFAULT_EDITOR_FONT_SIZE: f32 = 14.0;

/// Configuration for an [`Editor`].
#[derive(Debug, Clone)]
pub struct EditorConfig {
    /// Undo history limits and typing-group window.
    pub undo: UndoConfig,
    /// Whether soft wrapping is active. Wrapping needs a wrap map over
    /// the whole document; it is built lazily on the first frame (or
    /// rebuilt when the viewport text width changes) and then updated
    /// incrementally per edit, so the per-keystroke path never re-wraps
    /// the document.
    pub wrap_enabled: bool,
    /// Font size in points for shaping. Non-finite or non-positive
    /// values are sanitized to the text crate's default size.
    pub font_size: f32,
    /// Tab stop width in display columns (minimum 1).
    pub tab_width: usize,
    /// Capacity of the line-layout cache, in lines. The default covers a
    /// 60-line viewport plus scroll-back history.
    pub layout_cache_capacity: usize,
    /// Whether frames include the line-number gutter.
    pub show_gutter: bool,
    /// Whether gutter numbers are absolute line numbers (Vim
    /// `number`): the cursor line shows its absolute number even
    /// when [`Self::relative_line_numbers`] is on.
    pub absolute_line_numbers: bool,
    /// Whether gutter numbers are relative distances from the
    /// cursor line (Vim `relativenumber`): other lines show their
    /// distance, and the cursor line shows its absolute number
    /// ([`Self::absolute_line_numbers`]) or `0` when absolute
    /// numbers are off.
    pub relative_line_numbers: bool,
}

impl Default for EditorConfig {
    fn default() -> Self {
        Self {
            undo: UndoConfig::default(),
            wrap_enabled: false,
            font_size: DEFAULT_EDITOR_FONT_SIZE,
            tab_width: kestrel_text::layout::DEFAULT_TAB_WIDTH,
            layout_cache_capacity: kestrel_text::layout::DEFAULT_LAYOUT_CACHE_CAPACITY,
            show_gutter: true,
            absolute_line_numbers: true,
            relative_line_numbers: false,
        }
    }
}

/// One command to [`Editor::handle`].
///
/// Text-editing commands apply at every selection as a single
/// transaction (one undo step). Movement commands move every
/// selection's head and collapse it to a cursor there.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorCommand {
    /// Replace every selection with the given text (typing or IME commit).
    InsertText(String),
    /// Paste clipboard text at every selection (line-distributed across
    /// cursors when the clipboard line count matches; see
    /// [`crate::edit::paste`]). Always its own undo step.
    Paste(String),
    /// Delete each selection, or the grapheme before each cursor.
    Backspace,
    /// Delete each selection, or the grapheme after each cursor.
    DeleteForward,
    /// Insert a newline plus the current line's indentation at every
    /// selection. Always its own undo step.
    InsertNewline,
    /// Move every selection's head by this motion, collapsing it to a
    /// cursor. Vertical motions preserve the goal column across
    /// consecutive commands.
    Move(Motion),
    /// Undo one transaction (a typing burst counts as one).
    Undo,
    /// Redo the most recently undone transaction.
    Redo,
    /// Replace the selection set (e.g. from a click or drag in the
    /// shell). Offsets clamp into the buffer instead of erroring, so
    /// stale UI coordinates are safe.
    SetSelections(SelectionSet),
}

/// What [`Editor::handle`] did, for the shell's bookkeeping (e.g.
/// clearing a dirty flag only when the buffer actually changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleOutcome {
    /// Selections to display after the command.
    pub selections: SelectionSet,
    /// The edit transaction applied, when the command changed text.
    /// `None` for movement, selection changes, undo/redo (whose applied
    /// transaction is handed back through the undo tree) and no-ops.
    pub transaction: Option<edit::Transaction>,
    /// Whether the buffer text changed.
    pub buffer_changed: bool,
}

/// Which per-selection ranges a text command plans (see
/// `Editor::planned_span`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    /// Replace each selection (`start..end`): insert, paste, newline.
    Replace,
    /// Selection or the char before each cursor: backspace.
    Backspace,
    /// Selection or the char after each cursor: delete-forward.
    DeleteForward,
}

/// The editor view: buffer + selections + undo + layout, producing
/// viewport frames via [`Editor::frame`](crate::frame) (see that
/// module). Construct with [`Editor::new`] or [`Editor::from_text`].
pub struct Editor {
    pub(crate) buffer: Buffer,
    selections: SelectionSet,
    undo: EditorUndoTree,
    config: EditorConfig,
    pub(crate) shaper: MonospaceShaper,
    pub(crate) cache: LayoutCache,
    pub(crate) wrap_map: Option<WrapMap<MonospaceWidth>>,
    /// Text width (points, excluding gutter) the wrap map was built at.
    wrap_text_width: f32,
    /// Bumped only when the wrap configuration/map is rebuilt, resized,
    /// dropped or reseeded (not on ordinary per-edit `resync_wrap`
    /// splices). Keys the display-map's wrapped row-total cache (issue
    /// #741, slice 3).
    pub(crate) wrap_generation: u64,
    /// Display-row map cache and last-frame metadata (issue #741, slice 3).
    pub(crate) display: crate::display::DisplayState,
    /// Installed highlight spans, consumed by
    /// [`Editor::frame`](crate::frame::Editor::frame). Sorted by start
    /// via `set_highlights`.
    pub(crate) highlights: Vec<HighlightSpan>,
    /// Language-aware newline indent (issue #36): when set,
    /// `InsertNewline` asks `kestrel_syntax::indent::suggest_indent`
    /// for the indentation instead of copying the current line's.
    /// `None` (the default) preserves the plain copy behaviour.
    indent_language: Option<(Language, IndentOptions)>,
    /// Whole-document text cached for `apply_move` (#328): motions
    /// are pure over `&str`, and materializing it per move command
    /// made every arrow key O(document). Keyed by
    /// `Buffer::version` (bumps on every mutation), so held-arrow
    /// repeats — no edits between moves — reuse it; the first move
    /// after an edit re-materializes once.
    text_cache: Option<(u64, String)>,
    /// Saved-state identity for dirty tracking (issue #450): the
    /// serialized-content fingerprint and buffer version captured at
    /// construction, [`Editor::mark_saved`], or [`Editor::reseed`].
    /// See the [`crate::dirty`] module.
    saved_fingerprint: SavedFingerprint,
    /// Current-content fingerprint cache keyed by buffer version:
    /// computing it is O(document), so a dirty verdict reuses it
    /// until the next edit (issue #450).
    current_fingerprint_cache: RefCell<Option<SavedFingerprint>>,
    /// Monotonic counter bumped on every [`Editor::reseed`] (issue
    /// #565): a fresh buffer restarts its version at 0, so version
    /// equality alone cannot distinguish "same buffer, unedited"
    /// from "swapped buffer, coincidentally also at version 0".
    /// Consumers that key fast paths on buffer version (the Vim
    /// bridge's sync) pair it with this epoch.
    buffer_epoch: u64,
    goal_column: Option<usize>,
    moved_since_edit: bool,
    /// Editor-owned fold state (issue #741, slice 2): installed ranges,
    /// manual open/closed overrides, foldlevel and foldenable.
    pub(crate) fold_state: FoldState,
    started: Instant,
}

impl Editor {
    /// Creates an editor over `buffer` with [`EditorConfig::default`]
    /// and a single cursor at offset 0.
    pub fn new(buffer: Buffer) -> Self {
        Self::with_config(buffer, EditorConfig::default())
    }

    /// Creates an editor over `buffer` with the given config and a
    /// single cursor at offset 0.
    pub fn with_config(buffer: Buffer, config: EditorConfig) -> Self {
        let mut selections = SelectionSet::default();
        selections.add(Selection::cursor(0));
        let shaper = MonospaceShaper::new().with_tab_width(config.tab_width);
        let cache = LayoutCache::with_capacity(config.layout_cache_capacity);
        // A freshly constructed editor is clean by definition (it wraps
        // the just-opened file text), so capture its fingerprint now —
        // it cannot be recomputed after the first edit (#450).
        let (hash, byte_len) = fingerprint_buffer(&buffer);
        let saved_fingerprint = SavedFingerprint {
            hash,
            byte_len,
            buffer_version: buffer.version(),
        };
        Self {
            undo: UndoTree::with_config(selections.clone(), config.undo),
            buffer,
            selections,
            config,
            shaper,
            cache,
            wrap_map: None,
            wrap_text_width: 0.0,
            wrap_generation: 0,
            display: crate::display::DisplayState::default(),
            highlights: Vec::new(),
            indent_language: None,
            text_cache: None,
            saved_fingerprint,
            current_fingerprint_cache: RefCell::new(None),
            buffer_epoch: 0,
            goal_column: None,
            moved_since_edit: false,
            fold_state: FoldState::new(),
            started: Instant::now(),
        }
    }

    /// Creates an editor holding `text`, cursor at offset 0.
    ///
    /// ```
    /// use kestrel_editor::{Editor, EditorCommand};
    ///
    /// let mut editor = Editor::from_text("abc");
    /// editor.handle(EditorCommand::InsertText("x".to_owned())).unwrap();
    /// assert_eq!(editor.buffer().text(), "xabc");
    /// ```
    pub fn from_text(text: &str) -> Self {
        Self::new(Buffer::from_text(text))
    }

    /// The buffer being edited.
    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// How many times the buffer has been swapped wholesale by
    /// [`Editor::reseed`] (issue #565). Pair with
    /// [`Buffer::version`](crate::Buffer::version) when keying a
    /// fast path on "the editor text is unchanged since I last
    /// looked": a fresh buffer restarts its version at 0, so a
    /// version match across a reseed proves nothing.
    pub fn buffer_epoch(&self) -> u64 {
        self.buffer_epoch
    }

    /// The editor-owned fold state (issue #741): installed ranges,
    /// manual open/closed overrides, foldlevel and foldenable.
    pub fn fold_state(&self) -> &FoldState {
        &self.fold_state
    }

    /// The currently installed fold ranges, laminar and outermost-first.
    pub fn fold_ranges(&self) -> &[InstalledFold] {
        self.fold_state.ranges()
    }

    /// Applies one `z…` fold action at `line` (clamped to the buffer).
    /// A line hidden by a closed fold targets that fold's header line,
    /// matching the selection invariant; selections left on a newly
    /// hidden line snap to the enclosing closed fold's header.
    pub fn apply_fold_action(
        &mut self,
        action: FoldAction,
        line: usize,
        count: Option<NonZeroUsize>,
    ) {
        let line = line.min(self.buffer.line_count().saturating_sub(1));
        let line = self.hidden_header_for_line(line).unwrap_or(line);
        self.fold_state.apply_action(action, line, count);
        self.snap_selections();
    }

    /// Installs fold ranges from their byte anchors, normalizing against
    /// the current buffer: byte endpoints are clamped to char
    /// coordinates and rows recomputed from the bytes (never trusted from
    /// stale caller rows). Empty or single-line ranges are dropped,
    /// ranges sorted/deduped/laminarized, levels recomputed, and manual
    /// overrides reconciled by exact key (see [`FoldState::install`]).
    pub fn set_fold_ranges(&mut self, ranges: &[FoldRange]) {
        let normalized: Vec<FoldRange> = ranges
            .iter()
            .map(|range| {
                let start_char = self.buffer.byte_to_char(range.start_byte);
                let end_char = self.buffer.byte_to_char(range.end_byte);
                FoldRange {
                    start_byte: self.buffer.char_to_byte(start_char),
                    end_byte: self.buffer.char_to_byte(end_char),
                    start_row: self.buffer.line_of_char(start_char),
                    end_row: self.buffer.line_of_char(end_char),
                }
            })
            .collect();
        self.fold_state.install(&normalized);
        self.snap_selections();
    }

    /// Clears all installed fold ranges and manual overrides, preserving
    /// `foldlevel`/`foldenable`.
    pub fn clear_fold_ranges(&mut self) {
        self.fold_state.clear_ranges();
        self.snap_selections();
    }

    /// Sets `foldenable`; while false no lines are hidden but stored fold
    /// state is retained for re-enabling. Re-enabling snaps selections
    /// that would be hidden onto their enclosing fold's header.
    pub fn set_fold_enabled(&mut self, enabled: bool) {
        self.fold_state.set_enabled(enabled);
        self.snap_selections();
    }

    /// Sets `foldlevel` (clamped to `0..=FOLD_LEVEL_ALL_OPEN`) and clears
    /// manual overrides, matching `:set foldlevel`.
    pub fn set_foldlevel(&mut self, level: i32) {
        self.fold_state.set_foldlevel_clear_manual(level);
        self.snap_selections();
    }

    /// Manual-opens every closed fold enclosing `line` (`zv` at `line`).
    pub fn reveal_line(&mut self, line: usize) {
        let line = line.min(self.buffer.line_count().saturating_sub(1));
        self.fold_state.reveal_line(line);
        self.snap_selections();
    }

    /// Bridge write-back: intersects `manual` with the installed keys,
    /// applies `foldlevel`/`enabled`, and snaps any selection endpoint
    /// left on a now-hidden line to its enclosing fold's header.
    pub fn adopt_fold_closed_state(
        &mut self,
        manual: BTreeMap<FoldKey, bool>,
        foldlevel: i32,
        enabled: bool,
    ) {
        self.fold_state
            .adopt_fold_closed_state(manual, foldlevel, enabled);
        self.snap_selections();
    }

    /// The current (sorted, merged) selection set. Never empty unless
    /// the shell explicitly set an empty set.
    pub fn selections(&self) -> &SelectionSet {
        &self.selections
    }

    /// The editor configuration.
    pub fn config(&self) -> &EditorConfig {
        &self.config
    }

    /// Enables language-aware auto-indent for `InsertNewline` with
    /// per-language default indent units (issue #36). Pass `None` to
    /// restore the plain copy-the-line's-indent behaviour.
    pub fn set_indent_language(&mut self, language: Option<Language>) {
        self.indent_language = language.map(|l| (l, IndentOptions::for_language(l)));
    }

    /// Like [`Editor::set_indent_language`] with explicit indent
    /// options (e.g. from the user's tab settings).
    pub fn set_indent_options(&mut self, language: Language, options: IndentOptions) {
        self.indent_language = Some((language, options));
    }

    /// The language `InsertNewline` auto-indents for, if any.
    pub fn indent_language(&self) -> Option<Language> {
        self.indent_language.as_ref().map(|(language, _)| *language)
    }

    /// The retained undo history (read-only introspection for tests and
    /// history UI; mutate it only through [`Editor::handle`], which
    /// keeps buffer and tree in sync).
    pub fn undo_tree(&self) -> &EditorUndoTree {
        &self.undo
    }

    /// Whether [`EditorCommand::Undo`] would do something (a pending
    /// typing group counts).
    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    /// Whether [`EditorCommand::Redo`] would do something.
    pub fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    /// Commits any pending typing group as one undo step (e.g. on focus
    /// loss). Returns the new node id when a group was committed.
    pub fn flush_undo_group(&mut self) -> Option<crate::undo::NodeId> {
        self.undo.flush_pending()
    }

    /// A cheap snapshot of the buffer for background consumers
    /// (highlighting, search, git). See [`Buffer::snapshot`].
    pub fn snapshot(&self) -> Buffer {
        self.buffer.snapshot()
    }

    /// Replaces the whole buffer with `buffer` — the external-edit
    /// path (issue #342): the file changed on disk while open, so the
    /// shell reseeds the editor instead of closing and reopening it.
    ///
    /// Selections carry over clamped into the new text (a cursor past
    /// the new end lands at the new end; selections that collide
    /// merge), the indent language stays as configured for the file,
    /// and everything derived from the old text is invalidated:
    /// undo history is reset (there is no meaningful undo across a
    /// reseed boundary), installed highlights are dropped, and the
    /// wrap map is rebuilt on the next frame. The layout cache is
    /// content-hash keyed, so its entries stay valid. Buffer load
    /// metadata (encoding, BOM, line endings) becomes the new
    /// buffer's — saving after a reseed writes the new encoding.
    ///
    /// Returns whether the text changed (encoding-only reseeds with
    /// identical text return `false` but still swap the metadata).
    ///
    /// ```
    /// use kestrel_buffer::Buffer;
    /// use kestrel_editor::{Editor, Selection, SelectionSet};
    ///
    /// let mut editor = Editor::from_text("hello world");
    /// let mut set = SelectionSet::default();
    /// set.add(Selection::cursor(8));
    /// editor.handle(kestrel_editor::EditorCommand::SetSelections(set)).unwrap();
    /// assert!(editor.reseed(Buffer::from_text("hi")));
    /// assert_eq!(editor.buffer().text(), "hi");
    /// assert_eq!(editor.selections().as_slice()[0].head, 2);
    /// ```
    pub fn reseed(&mut self, buffer: Buffer) -> bool {
        let changed = self.buffer.text() != buffer.text();
        self.buffer = buffer;
        // The fresh buffer restarts its version counter at 0, which
        // may equal the pre-reseed version: bump the epoch so
        // version-keyed consumers (the Vim bridge) can tell the
        // swap apart from "unedited", and drop caches keyed by the
        // old buffer's version (#565).
        self.buffer_epoch = self.buffer_epoch.wrapping_add(1);
        self.text_cache = None;
        // The reseeded content *is* the on-disk content, so the editor
        // is clean from here on (issue #450).
        self.capture_saved_fingerprint();
        let existing = self.selections.clone();
        self.fold_state.clear();
        self.selections = self.clamped(existing);
        self.undo = UndoTree::with_config(self.selections.clone(), self.config.undo);
        self.highlights.clear();
        self.wrap_map = None;
        self.wrap_generation = self.wrap_generation.wrapping_add(1);
        self.goal_column = None;
        self.moved_since_edit = true;
        changed
    }

    /// Records the current buffer content as the saved state
    /// (issue #450): call after the shell has durably written
    /// [`Buffer::to_bytes`] output (or after a successful
    /// `kestrel_editor_save_to_path`, which calls it for you).
    /// Afterwards [`Editor::is_dirty`] reports clean until the
    /// content diverges again.
    pub fn mark_saved(&mut self) {
        self.capture_saved_fingerprint();
    }

    /// The fingerprint captured at the last save (or construction /
    /// reseed): the identity [`Editor::is_dirty`] compares against.
    pub fn saved_fingerprint(&self) -> SavedFingerprint {
        self.saved_fingerprint
    }

    /// Fingerprints the live buffer content (issue #450).
    ///
    /// Fast path: at the saved buffer version the saved fingerprint
    /// is returned as-is. Otherwise the content is hashed once per
    /// buffer version and cached, so repeated calls between edits
    /// do not re-hash the document.
    pub fn current_fingerprint(&self) -> SavedFingerprint {
        let version = self.buffer.version();
        if version == self.saved_fingerprint.buffer_version {
            return self.saved_fingerprint;
        }
        if let Some(cached) = *self.current_fingerprint_cache.borrow() {
            if cached.buffer_version == version {
                return cached;
            }
        }
        let (hash, byte_len) = fingerprint_buffer(&self.buffer);
        let fingerprint = SavedFingerprint {
            hash,
            byte_len,
            buffer_version: version,
        };
        *self.current_fingerprint_cache.borrow_mut() = Some(fingerprint);
        fingerprint
    }

    /// Whether the buffer content differs from the saved state
    /// (issue #450): the tab's dirty dot, the close-without-saving
    /// prompt, and the "including undo that lands back on the saved
    /// content" case (clean again — see the [`crate::dirty`] module
    /// for the version + hash model).
    ///
    /// Large files (issue #570) skip the content-hash fallback: once
    /// the version has moved they read dirty by version alone, so a
    /// per-keystroke dirty poll never re-hashes megabytes. The price
    /// is false-dirty on huge files only (undo/edit back to the
    /// exact saved bytes still reads dirty until the next save,
    /// which rewrites identical bytes harmlessly). Explicit
    /// classification via [`Self::check_external_change`] /
    /// [`Self::current_fingerprint`] still hashes in full.
    pub fn is_dirty(&self) -> bool {
        if self.buffer.version() == self.saved_fingerprint.buffer_version {
            return false;
        }
        if self.buffer.is_large_file() {
            return true;
        }
        !self
            .current_fingerprint()
            .matches_content(&self.saved_fingerprint)
    }

    /// Classifies the file on disk against the saved state and the
    /// live buffer (issue #450): pass the current on-disk bytes, or
    /// `None` when the file is missing/deleted. The shell acts on
    /// the verdict (safe reload, plain save, or prompt on conflict);
    /// core only classifies — there is deliberately no merge here.
    pub fn check_external_change(&self, disk_bytes: Option<&[u8]>) -> ExternalChange {
        let Some(disk_bytes) = disk_bytes else {
            return ExternalChange::Deleted;
        };
        let disk = SavedFingerprint::from_disk_bytes(disk_bytes);
        let current = self.current_fingerprint();
        if disk.matches_content(&current) {
            // Untouched, or both sides converged on the same content.
            return ExternalChange::Unchanged;
        }
        let local_dirty = !current.matches_content(&self.saved_fingerprint);
        match (disk.matches_content(&self.saved_fingerprint), local_dirty) {
            (true, true) => ExternalChange::LocalOnly,
            (false, false) => ExternalChange::ExternalOnly,
            (false, true) => ExternalChange::Conflict,
            // Unreachable given the checks above (disk == saved and a
            // clean buffer imply disk == current), kept total.
            (true, false) => ExternalChange::Unchanged,
        }
    }

    /// Re-captures the saved fingerprint from the live buffer and
    /// drops the current-content cache.
    fn capture_saved_fingerprint(&mut self) {
        let (hash, byte_len) = fingerprint_buffer(&self.buffer);
        self.saved_fingerprint = SavedFingerprint {
            hash,
            byte_len,
            buffer_version: self.buffer.version(),
        };
        *self.current_fingerprint_cache.borrow_mut() = None;
    }

    /// Applies one command: edits at all cursors as a single undoable
    /// transaction, movement per selection, or undo/redo.
    ///
    /// # Errors
    ///
    /// Returns [`EditError`] only when a text edit's selections are out
    /// of bounds — unreachable through the editor's own selection
    /// handling (which clamps), but preserved from the edit layer. On
    /// error nothing changes.
    pub fn handle(&mut self, command: EditorCommand) -> Result<HandleOutcome, EditError> {
        match command {
            EditorCommand::InsertText(text) => {
                let groupable = text.chars().count() == 1;
                let span = self.planned_span(SpanKind::Replace);
                self.apply_edit(
                    move |buf, sels| edit::insert_text(buf, sels, &text),
                    groupable,
                    span,
                )
            }
            EditorCommand::Paste(text) => {
                let span = self.planned_span(SpanKind::Replace);
                self.apply_edit(move |buf, sels| edit::paste(buf, sels, &text), false, span)
            }
            EditorCommand::Backspace => {
                let span = self.planned_span(SpanKind::Backspace);
                self.apply_edit(edit::backspace, true, span)
            }
            EditorCommand::DeleteForward => {
                let span = self.planned_span(SpanKind::DeleteForward);
                self.apply_edit(edit::delete_forward, true, span)
            }
            EditorCommand::InsertNewline => {
                let span = self.planned_span(SpanKind::Replace);
                match self.indent_language.clone() {
                    None => self.apply_edit(edit::insert_newline, false, span),
                    Some((language, options)) => {
                        if language == Language::Python {
                            // Python keeps the whole-document path:
                            // suggest_indent builds a BracketIndex
                            // prefix over the source, whose lexical
                            // state (strings/comments) at a window
                            // boundary need not match the document's.
                            let text = self.buffer.text();
                            let byte_of_char: Vec<usize> = text
                                .char_indices()
                                .map(|(byte, _)| byte)
                                .chain(std::iter::once(text.len()))
                                .collect();
                            return self.apply_edit(
                                move |buffer, selections| {
                                    edit::insert_newline_with_hook(buffer, selections, |ctx| {
                                        let byte = byte_of_char
                                            .get(ctx.offset)
                                            .copied()
                                            .unwrap_or(text.len());
                                        kestrel_syntax::indent::suggest_indent(
                                            &text, byte, language, &options,
                                        )
                                    })
                                },
                                false,
                                span,
                            );
                        }
                        // Non-Python (#328): suggest_indent reads
                        // only the cursor line and the previous
                        // non-blank line, so per-selection windows
                        // (cursor line ±2) are exact — unless the
                        // search for a non-blank line would run past
                        // the window, which falls back to the
                        // whole-document snapshot for that selection.
                        let mut plans: Vec<(usize, Option<(String, usize)>)> =
                            Vec::with_capacity(self.selections.as_slice().len());
                        let mut needs_full = false;
                        for sel in self.selections.as_slice() {
                            let offset = sel.start();
                            let line_idx = self.buffer.line_of_char(offset);
                            let start_line = line_idx.saturating_sub(2);
                            let win_start = self.buffer.line_start_char(start_line);
                            let win_end = if line_idx + 1 < self.buffer.line_count() {
                                self.buffer.line_start_char(line_idx + 1)
                            } else {
                                self.buffer.len_chars()
                            };
                            let fragment = self
                                .buffer
                                .slice(self.buffer.line_start_char(line_idx)..offset);
                            let prev_nonblank_in_window = (start_line..line_idx)
                                .any(|l| !self.buffer.line(l).trim().is_empty());
                            if fragment.trim().is_empty() && !prev_nonblank_in_window {
                                needs_full = true;
                                plans.push((offset, None));
                                continue;
                            }
                            let window = self.buffer.slice(win_start..win_end);
                            let byte = self.buffer.char_to_byte(offset)
                                - self.buffer.char_to_byte(win_start);
                            plans.push((offset, Some((window, byte))));
                        }
                        let full: Option<(String, Vec<usize>)> = if needs_full {
                            let text = self.buffer.text();
                            let byte_of_char: Vec<usize> = text
                                .char_indices()
                                .map(|(byte, _)| byte)
                                .chain(std::iter::once(text.len()))
                                .collect();
                            Some((text, byte_of_char))
                        } else {
                            None
                        };
                        self.apply_edit(
                            move |buffer, selections| {
                                edit::insert_newline_with_hook(buffer, selections, |ctx| {
                                    if let Some(Some((window, byte))) = plans
                                        .iter()
                                        .find(|(o, _)| *o == ctx.offset)
                                        .map(|(_, plan)| plan)
                                    {
                                        return kestrel_syntax::indent::suggest_indent(
                                            window, *byte, language, &options,
                                        );
                                    }
                                    match &full {
                                        Some((text, byte_of_char)) => {
                                            let byte = byte_of_char
                                                .get(ctx.offset)
                                                .copied()
                                                .unwrap_or(text.len());
                                            kestrel_syntax::indent::suggest_indent(
                                                text, byte, language, &options,
                                            )
                                        }
                                        None => String::new(),
                                    }
                                })
                            },
                            false,
                            span,
                        )
                    }
                }
            }
            EditorCommand::Move(motion) => Ok(self.apply_move(motion)),
            EditorCommand::Undo => Ok(self.apply_undo()),
            EditorCommand::Redo => Ok(self.apply_redo()),
            EditorCommand::SetSelections(set) => {
                self.selections = self.clamped(set);
                self.moved_since_edit = true;
                self.goal_column = None;
                Ok(HandleOutcome {
                    selections: self.selections.clone(),
                    transaction: None,
                    buffer_changed: false,
                })
            }
        }
    }

    /// Replaces the char `range` with `text` as one transaction and
    /// installs `selections_after` (issue #205).
    ///
    /// The bridge entry point for engines that own their own text
    /// model (the Vim replay engine in `kestrel-vim`): the caller
    /// diffs its text against the buffer and replaces the changed
    /// region in a single undo step whose restore selections are the
    /// ones in effect now — no staged selection is recorded. With
    /// `groupable_typing`, consecutive single-char insertions group
    /// into one undo step like typed input (insert-mode typing fed
    /// key by key); otherwise the edit is standalone (one feed = one
    /// undo step, e.g. an operator, dot-repeat or macro playback).
    ///
    /// # Errors
    ///
    /// [`EditError`] when `range` is reversed or past the buffer end;
    /// on error nothing changes.
    pub fn apply_replace_range(
        &mut self,
        range: std::ops::Range<usize>,
        text: &str,
        selections_after: SelectionSet,
        groupable_typing: bool,
    ) -> Result<HandleOutcome, EditError> {
        let len = self.buffer.len_chars();
        // A reversed range is rejected by `replace_range`; keep the
        // resync span ordered so the pre-validation line math cannot
        // underflow on a malformed cross-line range.
        let start = range.start.min(len);
        let end = range.end.min(len);
        let span = (start.min(end), start.max(end));
        let owned = text.to_owned();
        self.apply_edit(
            move |buf, sels| {
                edit::replace_range(buf, range.clone(), &owned, sels, selections_after.clone())
            },
            groupable_typing,
            span,
        )
    }

    /// Replaces multiple disjoint hunks (ascending, non-overlapping
    /// pre-edit char ranges) as one undoable transaction and installs
    /// `selections_after`. This is the multi-hunk bridge entry point
    /// (issue #741): every hunk is remapped/opened against fold state as
    /// its own edit, never as one coarse span.
    ///
    /// # Errors
    ///
    /// [`EditError`] when any hunk is reversed, out of bounds, or
    /// unordered/overlapping; on error nothing changes.
    pub fn apply_replace_hunks(
        &mut self,
        hunks: &[edit::Edit],
        selections_after: SelectionSet,
        groupable_typing: bool,
    ) -> Result<HandleOutcome, EditError> {
        let len = self.buffer.len_chars();
        let mut span = (len, 0usize);
        for hunk in hunks {
            let start = hunk.range.start.min(len);
            let end = hunk.range.end.min(len);
            span.0 = span.0.min(start.min(end));
            span.1 = span.1.max(start.max(end));
        }
        if hunks.is_empty() {
            span = (0, 0);
        }
        self.apply_edit(
            move |buf, sels| {
                edit::replace_hunks(buf, hunks, sels.clone(), selections_after.clone())
            },
            groupable_typing,
            span,
        )
    }

    /// The first selection, if the shell left any (the search origin
    /// for the find methods below).
    pub(crate) fn primary_selection(&self) -> Option<Selection> {
        self.selections.as_slice().first().copied()
    }

    /// Counts the matches of `pattern` in the buffer under `options`
    /// (issue #468), without moving any selection or touching the
    /// buffer. The scan is the find engine's windowed one; the
    /// matches themselves are not retained.
    ///
    /// # Errors
    ///
    /// [`FindError::EmptyQuery`] for an empty pattern and
    /// [`FindError::InvalidRegex`] for a pattern that does not
    /// compile with `options.regex` set.
    pub fn find_match_count(
        &self,
        pattern: &str,
        options: &FindOptions,
    ) -> Result<usize, FindError> {
        Ok(crate::find::find_iter(&self.buffer, pattern, options)?.count())
    }

    /// Finds the next match of `pattern` at or after the primary
    /// selection's head and selects it (issue #468), returning it.
    /// Searching from the head means a selection that already covers
    /// a match advances to the following one, while a collapsed
    /// cursor at a match's start selects that match. With `wrap`,
    /// the search continues from the top of the buffer. Returns
    /// `None` — selection untouched — when there is no match.
    ///
    /// # Errors
    ///
    /// As [`Editor::find_match_count`].
    pub fn find_next_match(
        &mut self,
        pattern: &str,
        options: &FindOptions,
        wrap: bool,
    ) -> Result<Option<FindMatch>, FindError> {
        let from = self.primary_selection().map_or(0, |sel| sel.head);
        let Some(found) = crate::find::find_next(&self.buffer, pattern, options, from, wrap)?
        else {
            return Ok(None);
        };
        self.select_found_match(&found)?;
        Ok(Some(found))
    }

    /// Finds the last match of `pattern` starting before the primary
    /// selection's start and selects it (issue #468), returning it —
    /// the mirror of [`Editor::find_next_match`]: a selection that
    /// already covers a match steps to the previous one, and a
    /// collapsed cursor steps to the match containing or before it.
    /// With `wrap`, the search continues from the end of the buffer.
    /// Returns `None` — selection untouched — when there is no match.
    ///
    /// # Errors
    ///
    /// As [`Editor::find_match_count`].
    pub fn find_prev_match(
        &mut self,
        pattern: &str,
        options: &FindOptions,
        wrap: bool,
    ) -> Result<Option<FindMatch>, FindError> {
        let from = self.primary_selection().map_or(0, |sel| sel.start());
        let Some(found) = crate::find::find_prev(&self.buffer, pattern, options, from, wrap)?
        else {
            return Ok(None);
        };
        self.select_found_match(&found)?;
        Ok(Some(found))
    }

    /// Selects exactly `found` (forward range), replacing every
    /// current selection. Find landings are class B (`foldopen=search`):
    /// folds enclosing the match line open before the selection is
    /// installed (`docs/vim-folds.md` §4.3).
    fn select_found_match(&mut self, found: &FindMatch) -> Result<(), FindError> {
        let match_line = self.buffer.line_of_char(found.start());
        self.reveal_line(match_line);
        let mut set = SelectionSet::default();
        set.add(Selection {
            anchor: found.start(),
            head: found.end(),
        });
        self.handle(EditorCommand::SetSelections(set))?;
        Ok(())
    }

    /// Replaces the next occurrence of `pattern` at or after the
    /// primary selection's start (wrapping when `wrap` is set) with
    /// `replacement`, as one undoable transaction recorded in the
    /// editor's undo tree (issue #468), and returns how many matches
    /// were replaced: 1 when one was found, 0 when none was (buffer
    /// and selections then untouched). Searching from the start
    /// means a selection left on a match by
    /// [`Editor::find_next_match`] is itself replaced (the usual
    /// find-then-replace flow); the cursor then lands just past the
    /// inserted text, so repeating the call replaces successive
    /// occurrences. For regex patterns `replacement` supports
    /// capture expansion (`$1`, `${name}`, `$$`), as in
    /// [`crate::find::replace_next`]. Undoing restores the text and
    /// the selections from before the replace.
    ///
    /// A zero-length match replaced with empty text counts as a
    /// replacement but changes no text and records no undo step;
    /// because the cursor does not advance, a caller looping on it
    /// must advance its own search (the find engine's semantics).
    ///
    /// # Errors
    ///
    /// As [`Editor::find_match_count`]; on error nothing changes.
    pub fn replace_next_match(
        &mut self,
        pattern: &str,
        options: &FindOptions,
        replacement: &str,
        wrap: bool,
    ) -> Result<usize, FindError> {
        let from = self.primary_selection().map_or(0, |sel| sel.start());
        let Some(found) = crate::find::find_next(&self.buffer, pattern, options, from, wrap)?
        else {
            return Ok(0);
        };
        // Replace-next is a moving find landing (class B): reveal the
        // match line's folds before applying the replacement, so the
        // landing is never hidden (`docs/vim-folds.md` §4.3).
        let match_line = self.buffer.line_of_char(found.start());
        self.reveal_line(match_line);
        let span = (found.start(), found.end());
        let pattern = pattern.to_owned();
        let replacement = replacement.to_owned();
        let options = *options;
        self.apply_edit(
            move |buf, sels| {
                let before = sels.clone();
                let mut outcome = crate::find::replace_matches(
                    buf,
                    std::slice::from_ref(&found),
                    &pattern,
                    &options,
                    &replacement,
                )
                .map_err(|error| match error {
                    FindError::Edit(edit_error) => edit_error,
                    // Unreachable: the pattern compiled and matched
                    // in the pre-scan above; keep a defined error
                    // instead of panicking across the edit closure.
                    FindError::EmptyQuery | FindError::InvalidRegex(_) => {
                        EditError::SelectionOutOfBounds {
                            offset: span.1,
                            len_chars: buf.len_chars(),
                        }
                    }
                })?;
                edit::set_before_selections(&mut outcome.outcome, before);
                Ok(outcome.outcome)
            },
            false,
            span,
        )?;
        Ok(1)
    }

    /// Replaces every occurrence of `pattern` with `replacement` as
    /// one undoable transaction (issue #468; the
    /// [`Editor::replace_next_match`] semantics for expansion,
    /// cursor placement — one collapsed cursor just past each
    /// inserted text — and errors apply), returning how many matches
    /// were replaced. With no matches nothing changes: no undo step
    /// is recorded and the selections stay as they were. One undo
    /// restores the whole pre-replace text and selections.
    pub fn replace_all_matches(
        &mut self,
        pattern: &str,
        options: &FindOptions,
        replacement: &str,
    ) -> Result<usize, FindError> {
        let matches = crate::find::find_all(&self.buffer, pattern, options)?;
        let Some((first, last)) = matches.first().zip(matches.last()) else {
            return Ok(0);
        };
        let span = (first.start(), last.end());
        let replacements = matches.len();
        let pattern = pattern.to_owned();
        let replacement = replacement.to_owned();
        let options = *options;
        self.apply_edit(
            move |buf, sels| {
                let before = sels.clone();
                let mut outcome =
                    crate::find::replace_matches(buf, &matches, &pattern, &options, &replacement)
                        .map_err(|error| match error {
                        FindError::Edit(edit_error) => edit_error,
                        // Unreachable: the pattern compiled and matched
                        // in the pre-scan above; keep a defined error
                        // instead of panicking across the edit closure.
                        FindError::EmptyQuery | FindError::InvalidRegex(_) => {
                            EditError::SelectionOutOfBounds {
                                offset: span.1,
                                len_chars: buf.len_chars(),
                            }
                        }
                    })?;
                edit::set_before_selections(&mut outcome.outcome, before);
                Ok(outcome.outcome)
            },
            false,
            span,
        )?;
        Ok(replacements)
    }

    fn apply_edit<F>(
        &mut self,
        op: F,
        groupable: bool,
        span: (usize, usize),
    ) -> Result<HandleOutcome, EditError>
    where
        F: FnOnce(&mut Buffer, &SelectionSet) -> Result<edit::EditOutcome, EditError>,
    {
        // `span` is the exact pre-edit char range this command will
        // touch (see planned_span). Its line span tells resync_wrap how
        // many pre-edit logical lines the splice removes; slack here
        // would desync the wrap map (e.g. widening past a line end
        // counts the next line as removed when an insert leaves it
        // untouched).
        let (lo, hi) = span;
        let first_line_pre = self.buffer.line_of_char(lo);
        let last_line_pre = self.buffer.line_of_char(hi);
        let removed_lines_pre = last_line_pre + 1 - first_line_pre;

        let mut outcome = if self.fold_state.ranges().is_empty() {
            // No folds installed: the no-fold hot path is byte-for-byte
            // the original direct edit.
            op(&mut self.buffer, &self.selections)?
        } else {
            // Run the operation against a cheap rope-sharing snapshot
            // first so its exact edit hunks are known before any real
            // buffer mutation: hidden-text edits must open their folds
            // first, and fold anchors remap per hunk in application
            // order against the intermediate buffer.
            let mut preview = self.buffer.snapshot();
            let outcome = op(&mut preview, &self.selections)?;
            self.open_folds_for_edits(outcome.transaction.edits());
            self.after_transaction(&outcome.transaction);
            outcome
        };
        let snapped = self.clamped(outcome.selections.clone());
        if snapped != outcome.selections {
            edit::set_selections_after(&mut outcome, snapped.clone());
        }
        self.selections = snapped;
        let transaction = outcome.transaction;
        let changed = !transaction.is_empty();
        if changed {
            let now = self.now_ms();
            let options = if groupable {
                if self.moved_since_edit {
                    RecordOptions::typing_after_jump()
                } else {
                    RecordOptions::typing()
                }
            } else {
                RecordOptions::standalone()
            };
            let tx_for_tree = transaction.clone();
            // Recording cannot fail here (no explicit transaction is
            // ever left open by the editor); ignore the node id.
            let _ = self.undo.record(
                tx_for_tree,
                transaction.selections_before().clone(),
                transaction.selections_after().clone(),
                now,
                options,
            );
            self.moved_since_edit = false;
            self.goal_column = None;
            self.resync_wrap(
                first_line_pre,
                removed_lines_pre,
                transaction
                    .inverse_edits()
                    .last()
                    .map(|e| e.range.end)
                    .unwrap_or(hi),
            );
        }
        Ok(HandleOutcome {
            selections: self.selections.clone(),
            transaction: if changed { Some(transaction) } else { None },
            buffer_changed: changed,
        })
    }

    /// Opens every effectively closed fold whose hidden lines intersect
    /// any edit hunk: records manual-open overrides before the buffer is
    /// mutated so no edit can be invisible. Edits on a closed fold's
    /// visible header line do not open it; edits touching hidden lines
    /// (including nested closed folds) open every covering fold.
    fn open_folds_for_edits(&mut self, edits: &[edit::Edit]) {
        let ranges: Vec<std::ops::Range<usize>> =
            edits.iter().map(|edit| edit.range.clone()).collect();
        self.open_folds_for_edit_ranges(&ranges);
    }

    /// Records manual-open overrides for every effectively closed fold
    /// whose hidden lines intersect any of `ranges` (char ranges in the
    /// current buffer), before applying the edit. The Vim bridge also
    /// calls this with the post-edit hunk ranges after its closed-state
    /// write-back so a Vim snapshot can never re-close a fold an edit
    /// opened (`docs/vim-folds.md` §3.4/§4.2).
    pub fn open_folds_for_edit_ranges(&mut self, ranges: &[std::ops::Range<usize>]) {
        if self.fold_state.hidden_lines().is_empty() || ranges.is_empty() {
            return;
        }
        let len = self.buffer.len_chars();
        let mut targets: Vec<usize> = Vec::new();
        for range in ranges {
            let (first_line, last_line) = {
                let buffer = &self.buffer;
                let start = range.start.min(len);
                let end = range.end.min(len).max(start);
                if start == end {
                    let line = buffer.line_of_char(start);
                    (line, line)
                } else {
                    (
                        buffer.line_of_char(start),
                        buffer.line_of_char(end.min(len)),
                    )
                }
            };
            for fold in self.fold_state.ranges() {
                if fold.end_row <= fold.start_row || !self.fold_state.is_effective_closed(fold) {
                    continue;
                }
                let hidden_first = fold.start_row + 1;
                let hidden_last = fold.end_row;
                let lo = first_line.max(hidden_first);
                let hi = last_line.min(hidden_last);
                if lo <= hi {
                    targets.push(lo);
                }
            }
        }
        for line in targets {
            self.fold_state.reveal_line(line);
        }
    }

    /// Applies one already-recorded transaction to the real buffer while
    /// keeping fold state in current coordinates: each hunk is applied in
    /// the edit layer's reverse order and remapped immediately against
    /// the intermediate buffer (`line_of_byte` over that state), so
    /// multi-hunk transactions never remap across untouched text.
    fn after_transaction(&mut self, transaction: &edit::Transaction) {
        if self.fold_state.ranges().is_empty() {
            transaction.apply(&mut self.buffer);
            return;
        }
        for edit in transaction.edits().iter().rev() {
            let range = edit.range.clone();
            let replaced_bytes =
                self.buffer.char_to_byte(range.start)..self.buffer.char_to_byte(range.end);
            let old_line_count = self.buffer.line_count();
            self.buffer.replace(range, &edit.text);
            let line_delta = self.buffer.line_count() as isize - old_line_count as isize;
            let new_byte_len = edit.text.len();
            let buffer = &self.buffer;
            self.fold_state
                .remap_edit(replaced_bytes, new_byte_len, line_delta, &|byte| {
                    buffer.line_of_char(buffer.byte_to_char(byte))
                });
        }
    }

    /// The header row of the outermost closed fold hiding `line`, if any.
    fn hidden_header_for_line(&self, line: usize) -> Option<usize> {
        let hidden = self.fold_state.hidden_lines();
        let index = hidden.partition_point(|range| range.end <= line);
        hidden
            .get(index)
            .filter(|range| range.start <= line && line < range.end)
            .map(|range| range.start.saturating_sub(1))
    }

    /// Clamps a char offset into the buffer and snaps it to the header
    /// line start when it lands on a hidden line.
    fn snap_offset(&self, offset: usize) -> usize {
        let offset = offset.min(self.buffer.len_chars());
        let line = self.buffer.line_of_char(offset);
        match self.hidden_header_for_line(line) {
            Some(header) => self.buffer.line_start_char(header),
            None => offset,
        }
    }

    /// Re-snaps the current selections after a fold visibility change.
    fn snap_selections(&mut self) {
        if self.fold_state.hidden_lines().is_empty() {
            return;
        }
        let current = std::mem::take(&mut self.selections);
        self.selections = self.clamped(current);
    }

    /// Exact min/max char offsets the next edit of `kind` will touch,
    /// mirroring the per-selection ranges the edit layer plans
    /// (backspace extends a collapsed cursor one char left,
    /// delete-forward one char right). Used only to locate the wrap
    /// splice's removed-line count; the edit layer recomputes the
    /// authoritative ranges itself, and resync derives the inserted
    /// line count from the transaction's post-edit inverse ranges.
    /// Exactness matters at line boundaries: an insert at a line end
    /// must not count the next line as removed, while a
    /// delete-forward of the newline must.
    fn planned_span(&self, kind: SpanKind) -> (usize, usize) {
        let len = self.buffer.len_chars();
        let (mut lo, mut hi) = (len, 0usize);
        for sel in self.selections.as_slice() {
            let range = match kind {
                SpanKind::Replace => sel.start()..sel.end(),
                SpanKind::Backspace => {
                    if sel.start() < sel.end() {
                        sel.start()..sel.end()
                    } else if sel.start() > 0 {
                        sel.start() - 1..sel.start()
                    } else {
                        sel.start()..sel.start()
                    }
                }
                SpanKind::DeleteForward => {
                    if sel.start() < sel.end() {
                        sel.start()..sel.end()
                    } else if sel.start() < len {
                        sel.start()..sel.start() + 1
                    } else {
                        sel.start()..sel.start()
                    }
                }
            };
            lo = lo.min(range.start.min(len));
            hi = hi.max(range.end.min(len));
        }
        if self.selections.is_empty() {
            (0, 0)
        } else {
            (lo, hi)
        }
    }

    fn apply_move(&mut self, motion: Motion) -> HandleOutcome {
        // Movement functions are pure over &str and O(distance) after
        // one char<->byte conversion from the window start; the editor
        // passes the whole document. The text is cached by buffer
        // version (#328) so repeated moves (held arrow keys) don't
        // re-materialize it per command; the first move after an
        // edit pays one whole-document copy.
        let version = self.buffer.version();
        let text: &str = match &self.text_cache {
            Some((cached_version, cached)) if *cached_version == version => cached.as_str(),
            _ => {
                let fresh = self.buffer.text();
                self.text_cache = Some((version, fresh));
                &self.text_cache.as_ref().expect("just stored").1
            }
        };
        let len_chars = self.buffer.len_chars();
        let incoming_goal = self.goal_column;
        let hidden = self.fold_state.hidden_lines();
        let has_hidden = !hidden.is_empty();
        let mut set = SelectionSet::default();
        let mut goal = incoming_goal;
        for sel in self.selections.as_slice() {
            let (pos, new_goal) = if has_hidden {
                apply_motion_folded(text, sel.head, motion, incoming_goal, hidden)
            } else {
                apply_motion(text, sel.head, motion, incoming_goal)
            };
            goal = new_goal;
            set.add(Selection::cursor(pos.min(len_chars)));
        }
        if set.is_empty() {
            set.add(Selection::cursor(0));
        }
        self.goal_column = goal;
        // Fold visibility invariant (§3.4): with folds closed,
        // `apply_motion_folded` already stepped visible lines and
        // snapped class-C landings; `clamped` is the belt-and-braces
        // guard for any remaining endpoint. The no-fold path stays
        // exactly today's behaviour.
        self.selections = if has_hidden { self.clamped(set) } else { set };
        self.moved_since_edit = true;
        HandleOutcome {
            selections: self.selections.clone(),
            transaction: None,
            buffer_changed: false,
        }
    }

    fn apply_undo(&mut self) -> HandleOutcome {
        match self.undo.undo() {
            Some(step) => {
                self.apply_step(&step);
                HandleOutcome {
                    selections: self.selections.clone(),
                    transaction: None,
                    buffer_changed: true,
                }
            }
            None => HandleOutcome {
                selections: self.selections.clone(),
                transaction: None,
                buffer_changed: false,
            },
        }
    }

    fn apply_redo(&mut self) -> HandleOutcome {
        match self.undo.redo() {
            Some(step) => {
                self.apply_step(&step);
                HandleOutcome {
                    selections: self.selections.clone(),
                    transaction: None,
                    buffer_changed: true,
                }
            }
            None => HandleOutcome {
                selections: self.selections.clone(),
                transaction: None,
                buffer_changed: false,
            },
        }
    }

    /// Applies an undo-tree step's transactions to the buffer and
    /// restores its selection. Single-transaction steps (undo/redo)
    /// resync the wrap map with an exact splice; anything larger falls
    /// back to re-wrapping the suffix from the first touched line.
    fn apply_step(&mut self, step: &crate::undo::Step<edit::Transaction, SelectionSet>) {
        let first_edit = step.edits.first().and_then(|tx| tx.edits().first());
        let (first_line_pre, removed_lines_pre) = match first_edit {
            Some(first) => {
                // Union span over every edit in the step, not the
                // first/last endpoints: a grouped node lists its
                // transactions in application order, and grouped
                // backspaces delete at *decreasing* positions, so
                // the last edit can end before the first one starts
                // (across lines) — the endpoint form underflowed
                // `last_line + 1 - first_line` (#392).
                let len = self.buffer.len_chars();
                let mut lo = first.range.start.min(len);
                let mut hi = first.range.end.min(len);
                for tx in &step.edits {
                    for e in tx.edits() {
                        lo = lo.min(e.range.start.min(len));
                        hi = hi.max(e.range.end.min(len));
                    }
                }
                let first_line = self.buffer.line_of_char(lo);
                let last_line = self.buffer.line_of_char(hi);
                (first_line, last_line + 1 - first_line)
            }
            None => (0, 0),
        };
        let single_tx = step.edits.len() == 1;
        for tx in &step.edits {
            self.open_folds_for_edits(tx.edits());
            self.after_transaction(tx);
        }
        self.selections = self.clamped(step.selection.clone());
        self.moved_since_edit = true;
        self.goal_column = None;
        if self.wrap_map.is_some() {
            if single_tx {
                let post_end = step
                    .edits
                    .first()
                    .and_then(|tx| tx.inverse_edits().last())
                    .map_or(0, |e| e.range.end);
                self.resync_wrap(first_line_pre, removed_lines_pre, post_end);
            } else {
                // Multi-transaction jump: re-wrap from the first
                // touched line to the end of the document.
                let map_lines = self.wrap_map.as_ref().map_or(0, |m| m.line_count());
                let removed = map_lines.saturating_sub(first_line_pre);
                let new_lines = self.collect_lines(first_line_pre, self.buffer.line_count());
                if let Some(map) = &mut self.wrap_map {
                    map.apply_edit(
                        first_line_pre.min(map.line_count()),
                        removed.min(map.line_count().saturating_sub(first_line_pre)),
                        new_lines.iter().map(String::as_str),
                    );
                }
            }
        }
    }

    /// Splices `removed_lines_pre` pre-edit logical lines starting at
    /// `first_line_pre` out of the wrap map, replacing them with the
    /// post-edit lines up to the line containing `post_end_char`.
    /// No-op when wrapping is off or the map has not been built yet
    /// (the next frame rebuilds it from the buffer).
    fn resync_wrap(
        &mut self,
        first_line_pre: usize,
        removed_lines_pre: usize,
        post_end_char: usize,
    ) {
        if self.wrap_map.is_none() {
            return;
        }
        let end_char = post_end_char.min(self.buffer.len_chars());
        let last_line_post = self.buffer.line_of_char(end_char);
        let new_lines = self.collect_lines(first_line_pre, last_line_post + 1);
        if let Some(map) = &mut self.wrap_map {
            let first = first_line_pre.min(map.line_count());
            let removed = removed_lines_pre.min(map.line_count() - first);
            map.apply_edit(first, removed, new_lines.iter().map(String::as_str));
        }
    }

    /// Logical lines `first..end` (with terminators; the wrap map
    /// strips them) as owned strings. Only called for the lines an edit
    /// touched, plus the cold suffix fallback.
    pub(crate) fn collect_lines(&self, first: usize, end: usize) -> Vec<String> {
        let end = end.min(self.buffer.line_count());
        let first = first.min(end);
        // One streaming pass instead of a rope seek + allocation per
        // line (the cold wrap-map build collects the whole buffer).
        let mut lines = Vec::with_capacity(end.saturating_sub(first));
        self.buffer
            .for_each_line_in_range(first..end, |line| lines.push(line.to_owned()));
        lines
    }

    /// (Re)builds the wrap map at `text_width` points (the viewport
    /// text width excluding the gutter) if wrapping is enabled and the
    /// map is missing, stale-width, or line-count-desynced. Called by
    /// [`Editor::frame`](crate::frame) — this is the only O(document)
    /// wrap cost, paid on enable/resize, never per keystroke.
    pub(crate) fn ensure_wrap_map(&mut self, text_width: f32) {
        if !self.config.wrap_enabled {
            if self.wrap_map.take().is_some() {
                self.wrap_generation = self.wrap_generation.wrapping_add(1);
            }
            return;
        }
        let fresh = self.wrap_map.as_ref().is_some_and(|map| {
            self.wrap_text_width.to_bits() == text_width.to_bits()
                && map.line_count() == self.buffer.line_count()
        });
        if fresh {
            return;
        }
        let char_advance = self.shaper.char_advance(self.config.font_size);
        let provider = MonospaceWidth::new(
            f64::from(char_advance),
            f64::from(self.config.tab_width as f32 * char_advance),
        );
        let lines = self.collect_lines(0, self.buffer.line_count());
        self.wrap_map = Some(WrapMap::new(
            WrapConfig::new(f64::from(text_width.max(0.0)), provider),
            lines.iter().map(String::as_str),
        ));
        self.wrap_text_width = text_width;
        self.wrap_generation = self.wrap_generation.wrapping_add(1);
    }

    /// Whether soft wrapping is enabled.
    pub fn wrap_enabled(&self) -> bool {
        self.config.wrap_enabled
    }

    /// Enables or disables soft wrapping. Enabling takes effect on the
    /// next frame (which builds the map at that viewport's width);
    /// disabling drops the map immediately.
    pub fn set_wrap_enabled(&mut self, enabled: bool) {
        let mut changed = false;
        if self.config.wrap_enabled != enabled {
            self.config.wrap_enabled = enabled;
            changed = true;
        }
        if !enabled && self.wrap_map.take().is_some() {
            changed = true;
        }
        if changed {
            self.wrap_generation = self.wrap_generation.wrapping_add(1);
        }
    }

    /// Shows or hides the line-number gutter (Vim `number` /
    /// `relativenumber` presence). Takes effect on the next frame;
    /// the text origin shifts by the gutter width.
    pub fn set_show_gutter(&mut self, show: bool) {
        self.config.show_gutter = show;
    }

    /// Whether gutter numbers are absolute (see
    /// [`EditorConfig::absolute_line_numbers`]).
    pub fn set_absolute_line_numbers(&mut self, absolute: bool) {
        self.config.absolute_line_numbers = absolute;
    }

    /// Whether gutter numbers are relative distances from the
    /// cursor line (see [`EditorConfig::relative_line_numbers`]).
    pub fn set_relative_line_numbers(&mut self, relative: bool) {
        self.config.relative_line_numbers = relative;
    }

    /// Current font size in points (sanitized).
    pub fn font_size(&self) -> f32 {
        sanitize_font_size(self.config.font_size)
    }

    /// Sets the font size in points. Non-finite/non-positive values
    /// sanitize to the default size. The layout cache is keyed by size,
    /// so entries for the old size simply stop being hit; the wrap map
    /// is dropped and rebuilt on the next frame.
    pub fn set_font_size(&mut self, size: f32) {
        let size = sanitize_font_size(size);
        let changed = self.config.font_size.to_bits() != size.to_bits();
        self.config.font_size = size;
        if self.wrap_map.take().is_some() || changed {
            self.wrap_generation = self.wrap_generation.wrapping_add(1);
        }
    }

    /// Lifetime layout-cache counters, for diagnostics and tests
    /// proving only visible lines are shaped.
    pub fn layout_cache_stats(&self) -> kestrel_text::layout::CacheStats {
        self.cache.stats()
    }

    /// The monospace shaper (frame path only).
    pub(crate) fn shaper(&self) -> &MonospaceShaper {
        &self.shaper
    }

    fn clamped(&self, set: SelectionSet) -> SelectionSet {
        let len = self.buffer.len_chars();
        let has_hidden = !self.fold_state.hidden_lines().is_empty();
        let mut out = SelectionSet::default();
        for sel in set.as_slice() {
            let anchor = sel.anchor.min(len);
            let head = sel.head.min(len);
            out.add(Selection {
                anchor: if has_hidden {
                    self.snap_offset(anchor)
                } else {
                    anchor
                },
                head: if has_hidden {
                    self.snap_offset(head)
                } else {
                    head
                },
            });
        }
        out
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movement::Motion;

    fn cursors(editor: &Editor) -> Vec<usize> {
        editor
            .selections()
            .as_slice()
            .iter()
            .map(|s| s.head)
            .collect()
    }

    #[test]
    fn insert_at_every_cursor_is_one_undo_step() {
        let mut editor = Editor::from_text("a b c");
        editor
            .handle(EditorCommand::SetSelections({
                let mut set = SelectionSet::default();
                for at in [0, 2, 4] {
                    set.add(Selection::cursor(at));
                }
                set
            }))
            .unwrap();
        let outcome = editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "xa xb xc");
        assert!(outcome.buffer_changed);
        assert_eq!(
            outcome.transaction.as_ref().unwrap().edits().len(),
            3,
            "one edit per cursor, one transaction"
        );
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 1);

        // A single undo reverts all three cursors at once.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "a b c");
        assert_eq!(cursors(&editor), vec![0, 2, 4]);
        assert!(!editor.can_undo());
        assert!(editor.can_redo());

        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().text(), "xa xb xc");
        assert_eq!(cursors(&editor), vec![1, 4, 7]);
    }

    #[test]
    fn grouped_backspaces_across_lines_undo_and_redo() {
        // Regression (#392): consecutive backspaces group into one
        // undo node whose transactions delete at decreasing
        // positions. Redoing that node must not underflow the
        // pre-edit line span in `apply_step` when the deletions
        // cross line boundaries (wrap on, so a wrap map is live).
        let config = EditorConfig {
            wrap_enabled: true,
            ..EditorConfig::default()
        };
        let mut editor = Editor::with_config(Buffer::from_text("\n\na"), config);
        let _ = editor.frame(&crate::Viewport::new(0, 8, 120.0));
        for cmd in [
            EditorCommand::InsertText("a".to_owned()),
            EditorCommand::Move(Motion::WordEnd(crate::movement::WordKind::Word)),
            EditorCommand::Move(Motion::GraphemeRight),
            EditorCommand::Backspace,
            EditorCommand::Backspace,
            EditorCommand::Backspace,
            EditorCommand::Backspace,
            EditorCommand::InsertText(String::new()),
        ] {
            editor.handle(cmd).unwrap();
            let _ = editor.frame(&crate::Viewport::new(0, 6, 90.0));
        }
        let final_text = editor.buffer().text();
        editor.flush_undo_group();
        while editor.can_undo() {
            editor.handle(EditorCommand::Undo).unwrap();
        }
        assert_eq!(editor.buffer().text(), "\n\na");
        while editor.can_redo() {
            editor.handle(EditorCommand::Redo).unwrap();
        }
        assert_eq!(editor.buffer().text(), final_text);
    }

    #[test]
    fn typing_burst_groups_until_flushed() {
        let mut editor = Editor::from_text("");
        for ch in ["a", "b", "c"] {
            editor
                .handle(EditorCommand::InsertText(ch.to_owned()))
                .unwrap();
        }
        assert_eq!(editor.buffer().text(), "abc");
        // Within the group window the burst is one pending group: one
        // undo reverts all three keystrokes.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "");
        assert!(!editor.can_undo());

        // After a flush, each burst is its own step.
        editor.handle(EditorCommand::Redo).unwrap();
        editor.flush_undo_group();
        editor
            .handle(EditorCommand::InsertText("d".to_owned()))
            .unwrap();
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 2);
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "abc");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "");
    }

    #[test]
    fn paste_and_newline_are_standalone_steps() {
        let mut editor = Editor::from_text("ab");
        editor
            .handle(EditorCommand::SetSelections({
                let mut set = SelectionSet::default();
                set.add(Selection::cursor(1));
                set
            }))
            .unwrap();
        editor
            .handle(EditorCommand::Paste("XY".to_owned()))
            .unwrap();
        editor.handle(EditorCommand::InsertNewline).unwrap();
        assert_eq!(editor.buffer().text(), "aXY\nb");
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 2);
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "aXYb");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "ab");
    }

    #[test]
    fn backspace_and_delete_forward_edit_all_cursors() {
        let mut editor = Editor::from_text("abcd");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(2));
        set.add(Selection::cursor(4));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.handle(EditorCommand::Backspace).unwrap();
        assert_eq!(editor.buffer().text(), "ac");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "abcd");

        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        set.add(Selection::cursor(3));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.handle(EditorCommand::DeleteForward).unwrap();
        assert_eq!(editor.buffer().text(), "bc");
    }

    #[test]
    fn noop_edits_are_not_recorded() {
        let mut editor = Editor::from_text("ab");
        // Cursor at 0: backspace deletes nothing.
        let outcome = editor.handle(EditorCommand::Backspace).unwrap();
        assert!(!outcome.buffer_changed);
        assert!(outcome.transaction.is_none());
        assert!(!editor.can_undo());
        assert_eq!(editor.undo_tree().transaction_count(), 0);
        // Undo/redo at the ends are harmless no-ops.
        assert!(!editor.handle(EditorCommand::Undo).unwrap().buffer_changed);
        assert!(!editor.handle(EditorCommand::Redo).unwrap().buffer_changed);
    }

    #[test]
    fn movement_moves_heads_collapses_and_keeps_goal() {
        let mut editor = Editor::from_text("long line here\nx\nanother line");
        editor
            .handle(EditorCommand::SetSelections({
                let mut set = SelectionSet::default();
                set.add(Selection { anchor: 0, head: 4 });
                set
            }))
            .unwrap();
        // Right collapses the selection to head+1 grapheme.
        editor
            .handle(EditorCommand::Move(Motion::GraphemeRight))
            .unwrap();
        assert_eq!(cursors(&editor), vec![5]);
        // Down preserves goal column 5 (after the move right) across
        // the short line: line 2 starts at 17, column 5 lands at 22.
        editor.handle(EditorCommand::Move(Motion::Down)).unwrap();
        editor.handle(EditorCommand::Move(Motion::Down)).unwrap();
        assert_eq!(cursors(&editor), vec![22]);
        // A horizontal motion resets the goal.
        editor
            .handle(EditorCommand::Move(Motion::DocumentStart))
            .unwrap();
        assert_eq!(cursors(&editor), vec![0]);
    }

    #[test]
    fn set_selections_clamps_stale_offsets() {
        let mut editor = Editor::from_text("abc");
        let mut set = SelectionSet::default();
        set.add(Selection {
            anchor: 999,
            head: 500,
        });
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        assert_eq!(cursors(&editor), vec![3]);
        assert_eq!(editor.selections().as_slice()[0].anchor, 3);
    }

    #[test]
    fn undo_after_movement_restores_pre_edit_selections() {
        let mut editor = Editor::from_text("hello");
        editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert_eq!(cursors(&editor), vec![1]);
        editor
            .handle(EditorCommand::Move(Motion::DocumentEnd))
            .unwrap();
        assert_eq!(cursors(&editor), vec![6]);
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "hello");
        assert_eq!(cursors(&editor), vec![0]);
    }

    #[test]
    fn edit_after_undo_branches_instead_of_losing_redo() {
        let mut editor = Editor::from_text("");
        editor.handle(EditorCommand::Paste("a".to_owned())).unwrap();
        editor.handle(EditorCommand::Undo).unwrap();
        editor.handle(EditorCommand::Paste("b".to_owned())).unwrap();
        // Both branches retained; redo follows the newest.
        assert_eq!(editor.undo_tree().transaction_count(), 2);
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "");
        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().text(), "b");
    }

    #[test]
    fn newline_auto_indents_when_language_set() {
        // Rust: newline after `{` indents one level (issue #36);
        // without a language it would copy the (empty) line indent.
        let mut editor = Editor::from_text("fn main() {");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.handle(EditorCommand::InsertNewline).unwrap();
        assert_eq!(editor.buffer().text(), "fn main() {\n");

        // With Rust set, newline after `{` indents one level and
        // the cursor lands after the new indentation.
        let mut editor = Editor::from_text("fn main() {");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.set_indent_language(Some(Language::Rust));
        assert_eq!(editor.indent_language(), Some(Language::Rust));
        editor.handle(EditorCommand::InsertNewline).unwrap();
        assert_eq!(editor.buffer().text(), "fn main() {\n    ");
        assert_eq!(cursors(&editor), vec![editor.buffer().len_chars()]);

        // Clearing the language restores copy-indent behaviour
        // (asserted structurally: the getter reports None).
        editor.set_indent_language(None);
        assert_eq!(editor.indent_language(), None);

        // Python colon blocks indent too.
        let mut editor = Editor::from_text("def main():");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.set_indent_language(Some(Language::Python));
        editor.handle(EditorCommand::InsertNewline).unwrap();
        assert_eq!(editor.buffer().text(), "def main():\n    ");
    }

    #[test]
    fn reseed_clamps_selections_resets_undo_and_keeps_indent_language() {
        // Regression (#342): external edits had no reseed path short
        // of close/reopen (losing undo, cursor and indent config).
        let mut editor = Editor::from_text("hello world\nsecond line\n");
        editor.set_indent_language(Some(Language::Java));
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        assert!(editor.can_undo());
        editor.set_highlights(vec![crate::frame::HighlightSpan::new(0..5, 0xFF00_00FF)]);

        // External edit shrinks the file and changes its ending style.
        let changed = editor.reseed(Buffer::from_text("hi\r\n"));
        assert!(changed);
        assert_eq!(editor.buffer().text(), "hi\r\n");
        assert_eq!(
            editor.buffer().line_ending(),
            kestrel_buffer::LineEnding::Crlf
        );
        // Cursor clamped to the new end, undo history gone.
        assert_eq!(
            editor.selections().as_slice()[0].head,
            editor.buffer().len_chars()
        );
        assert!(!editor.can_undo());
        assert!(!editor.can_redo());
        assert!(editor.highlights.is_empty());
        // Indent language survives: Enter after `{` still indents.
        assert_eq!(editor.indent_language(), Some(Language::Java));

        // Identical text: reports no change (metadata still swaps).
        assert!(!editor.reseed(Buffer::from_text("hi\r\n")));
    }

    #[test]
    fn apply_replace_range_is_one_transaction_restoring_selections() {
        let mut editor = Editor::from_text("hello world");
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));
        let outcome = editor
            .apply_replace_range(0..6, "bye ", after, false)
            .unwrap();
        assert!(outcome.buffer_changed);
        assert_eq!(editor.buffer().text(), "bye world");
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 1);
        // Undo restores the pre-edit cursor (0), not a staged range.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "hello world");
        assert_eq!(cursors(&editor), vec![0]);

        // Out-of-bounds and reversed ranges change nothing.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        assert!(editor
            .apply_replace_range(50..60, "x", set.clone(), false)
            .is_err());
        let reversed = std::ops::Range { start: 3, end: 1 };
        assert!(editor
            .apply_replace_range(reversed, "x", set.clone(), false)
            .is_err());
        assert_eq!(editor.buffer().text(), "hello world");

        // A reversed range spanning lines must also return an error, not
        // panic in the pre-validation line-span math.
        let mut multiline = Editor::from_text("a\nb\nc\nd\n");
        let reversed_multiline = std::ops::Range { start: 8, end: 0 };
        assert!(multiline
            .apply_replace_range(reversed_multiline, "x", set, false)
            .is_err());
        assert_eq!(multiline.buffer().text(), "a\nb\nc\nd\n");
    }

    #[test]
    fn apply_replace_range_with_multi_selection_restores_all_cursors() {
        // Regression (#265): a multi-selection editor (block visual)
        // used to trip execute's before/planned pairing assert.
        let mut editor = Editor::from_text("aaaa\nbbbb");
        let mut before = SelectionSet::default();
        before.add(Selection::cursor(0));
        before.add(Selection::cursor(5));
        editor
            .handle(EditorCommand::SetSelections(before.clone()))
            .unwrap();
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(1));
        let outcome = editor.apply_replace_range(0..1, "X", after, false).unwrap();
        assert!(outcome.buffer_changed);
        assert_eq!(editor.buffer().text(), "Xaaa\nbbbb");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "aaaa\nbbbb");
        assert_eq!(editor.selections(), &before);
    }

    #[test]
    fn apply_replace_range_groupable_typing_groups() {
        let mut editor = Editor::from_text("");
        for (i, ch) in ["a", "b", "c"].iter().enumerate() {
            let mut after = SelectionSet::default();
            after.add(Selection::cursor(i + 1));
            editor.apply_replace_range(i..i, ch, after, true).unwrap();
        }
        assert_eq!(editor.buffer().text(), "abc");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "");
    }

    #[test]
    fn move_text_cache_invalidates_on_edit() {
        // #328: the cached whole-document text for motions must not
        // go stale across an edit between moves.
        let mut editor = Editor::from_text("ab cd");
        editor
            .handle(EditorCommand::Move(Motion::GraphemeRight))
            .unwrap();
        assert_eq!(cursors(&editor), vec![1]);
        // Edit at the cursor bumps the buffer version: the next
        // move re-materializes and lands after the inserted text.
        editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "axb cd");
        editor
            .handle(EditorCommand::Move(Motion::GraphemeRight))
            .unwrap();
        assert_eq!(cursors(&editor), vec![3]);
        // Repeated moves with no edit between them stay correct.
        editor
            .handle(EditorCommand::Move(Motion::WordForward(
                crate::movement::WordKind::Word,
            )))
            .unwrap();
        assert_eq!(cursors(&editor), vec![4]);
    }

    #[test]
    fn newline_indent_window_falls_back_past_blank_run() {
        // #328: with only blank lines above the cursor, the
        // windowed path must fall back to the whole document so
        // suggest_indent still finds `class A {` two blank lines up
        // and indents one level.
        let mut editor = Editor::from_text("class A {\n\n\n");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.set_indent_language(Some(Language::Java));
        editor.handle(EditorCommand::InsertNewline).unwrap();
        assert_eq!(editor.buffer().text(), "class A {\n\n\n\n    ");
    }

    #[test]
    fn move_after_same_version_reseed_uses_new_text() {
        // Regression (#565): a fresh Buffer restarts at version 0, so
        // the motion text cache keyed by version must not survive a
        // reseed — motions after it run on the new text.
        let mut editor = Editor::from_text("aaa bbb");
        editor
            .handle(EditorCommand::Move(Motion::GraphemeRight))
            .unwrap();
        assert_eq!(cursors(&editor), vec![1]);
        assert!(editor.reseed(Buffer::from_text("xyzzy plugh")));
        assert_eq!(
            editor.buffer().version(),
            0,
            "fresh buffer restarts version"
        );

        let mut expected = Editor::from_text("xyzzy plugh");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(1));
        expected.handle(EditorCommand::SetSelections(set)).unwrap();
        expected
            .handle(EditorCommand::Move(Motion::WordForward(
                crate::movement::WordKind::Word,
            )))
            .unwrap();

        editor
            .handle(EditorCommand::Move(Motion::WordForward(
                crate::movement::WordKind::Word,
            )))
            .unwrap();
        assert_eq!(cursors(&editor), cursors(&expected));
    }

    #[test]
    fn snapshot_is_independent_and_cheap() {
        let mut editor = Editor::from_text("abc");
        for _ in 0..10 {
            let at = editor.buffer().len_chars();
            let mut set = SelectionSet::default();
            set.add(Selection::cursor(at));
            editor.handle(EditorCommand::SetSelections(set)).unwrap();
            editor
                .handle(EditorCommand::InsertText("x".to_owned()))
                .unwrap();
        }
        let snap = editor.snapshot();
        assert_eq!(snap.edit_log_len(), 0);
        assert_eq!(snap.text(), editor.buffer().text());
        editor
            .handle(EditorCommand::InsertText("y".to_owned()))
            .unwrap();
        assert_ne!(snap.text(), editor.buffer().text());
    }

    #[test]
    fn find_next_and_prev_move_the_selection_and_wrap() {
        let options = FindOptions::default();
        let mut editor = Editor::from_text("one two one three one");
        // Collapsed cursor at 0: the match at 0 is selected first.
        let found = editor.find_next_match("one", &options, false).unwrap();
        assert_eq!(found.unwrap().range, 0..3);
        assert_eq!(
            editor.selections().as_slice()[0],
            Selection { anchor: 0, head: 3 }
        );
        // A covering selection advances to the following match.
        let found = editor.find_next_match("one", &options, false).unwrap();
        assert_eq!(found.unwrap().range, 8..11);
        // Back to the previous match, then before the first: no wrap
        // leaves the selection alone, wrap lands on the last match.
        let found = editor.find_prev_match("one", &options, false).unwrap();
        assert_eq!(found.unwrap().range, 0..3);
        assert_eq!(
            editor.find_prev_match("one", &options, false).unwrap(),
            None
        );
        assert_eq!(
            editor.selections().as_slice()[0],
            Selection { anchor: 0, head: 3 }
        );
        let found = editor.find_prev_match("one", &options, true).unwrap();
        assert_eq!(found.unwrap().range, 18..21);
        // Forward wrap from the last match returns to the first.
        let found = editor.find_next_match("one", &options, true).unwrap();
        assert_eq!(found.unwrap().range, 0..3);
        // No match at all: None, selection untouched, either direction.
        assert_eq!(
            editor.find_next_match("four", &options, true).unwrap(),
            None
        );
        assert_eq!(
            editor.selections().as_slice()[0],
            Selection { anchor: 0, head: 3 }
        );
    }

    #[test]
    fn find_match_count_honours_case_whole_word_and_regex_flags() {
        let editor = Editor::from_text("Cat cat scatter CAT");
        let sensitive = FindOptions::default();
        let insensitive = FindOptions::default().with_case_sensitive(false);
        let whole = insensitive.with_whole_word(true);
        let regex = insensitive.with_regex(true);
        assert_eq!(editor.find_match_count("cat", &sensitive).unwrap(), 2);
        assert_eq!(editor.find_match_count("cat", &insensitive).unwrap(), 4);
        assert_eq!(editor.find_match_count("cat", &whole).unwrap(), 3);
        assert_eq!(editor.find_match_count("c.t", &regex).unwrap(), 4);
        assert_eq!(editor.find_match_count("dog", &insensitive).unwrap(), 0);
        // Counting never moves the selection.
        assert_eq!(cursors(&editor), vec![0]);
    }

    #[test]
    fn find_errors_leave_buffer_and_selection_untouched() {
        let mut editor = Editor::from_text("hello");
        editor
            .handle(EditorCommand::Move(Motion::GraphemeRight))
            .unwrap();
        let before = editor.selections().clone();
        let regex = FindOptions::default().with_regex(true);
        assert!(matches!(
            editor.find_next_match("(", &regex, true),
            Err(FindError::InvalidRegex(_))
        ));
        assert_eq!(
            editor.find_match_count("", &FindOptions::default()),
            Err(FindError::EmptyQuery)
        );
        assert!(matches!(
            editor.replace_all_matches("(", &regex, "x"),
            Err(FindError::InvalidRegex(_))
        ));
        assert_eq!(
            editor.replace_next_match("", &FindOptions::default(), "x", true),
            Err(FindError::EmptyQuery)
        );
        assert_eq!(editor.buffer().text(), "hello");
        assert_eq!(editor.selections(), &before);
        assert!(!editor.can_undo());
    }

    #[test]
    fn replace_next_match_is_one_undo_step_restoring_selections() {
        let options = FindOptions::default();
        let mut editor = Editor::from_text("hello world hello");
        // Pre-replace cursor at 6 (on "world").
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(6));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();

        // First replace takes the occurrence at 0? No: from the head
        // at 6 the next occurrence is the second "hello".
        assert_eq!(
            editor
                .replace_next_match("hello", &options, "hi", false)
                .unwrap(),
            1
        );
        assert_eq!(editor.buffer().text(), "hello world hi");
        assert_eq!(cursors(&editor), vec![14]);

        // One undo restores text and the pre-replace cursor.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "hello world hello");
        assert_eq!(cursors(&editor), vec![6]);

        // From the end of the buffer, a wrapping replace finds the
        // first occurrence (wrap only kicks in past the last match).
        let mut at_end = SelectionSet::default();
        at_end.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(at_end)).unwrap();
        assert_eq!(
            editor
                .replace_next_match("hello", &options, "hi", true)
                .unwrap(),
            1
        );
        assert_eq!(editor.buffer().text(), "hi world hello");
        assert_eq!(cursors(&editor), vec![2]);

        // No (further) match without wrap: 0, text untouched.
        let mut at_end = SelectionSet::default();
        at_end.add(Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(at_end)).unwrap();
        assert_eq!(
            editor
                .replace_next_match("hello", &options, "bye", false)
                .unwrap(),
            0
        );
        assert_eq!(editor.buffer().text(), "hi world hello");

        // The find-then-replace flow: a selection covering a match
        // (left there by find_next_match) is itself replaced, not
        // skipped for the following occurrence.
        let mut covering = SelectionSet::default();
        covering.add(Selection {
            anchor: 9,
            head: 14,
        });
        editor
            .handle(EditorCommand::SetSelections(covering))
            .unwrap();
        assert_eq!(
            editor
                .replace_next_match("hello", &options, "bye", false)
                .unwrap(),
            1
        );
        assert_eq!(editor.buffer().text(), "hi world bye");
        assert_eq!(cursors(&editor), vec![12]);
    }

    #[test]
    fn replace_all_matches_is_one_undo_step_with_regex_expansion() {
        let options = FindOptions::default().with_regex(true);
        let mut editor = Editor::from_text("k1 = v22; k3 = v4;");
        assert_eq!(
            editor
                .replace_all_matches(r"([a-z])([0-9]+)", &options, "$2$1")
                .unwrap(),
            4
        );
        assert_eq!(editor.buffer().text(), "1k = 22v; 3k = 4v;");
        // One cursor just past each replacement (engine semantics).
        assert_eq!(cursors(&editor), vec![2, 8, 12, 17]);

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "k1 = v22; k3 = v4;");
        assert_eq!(cursors(&editor), vec![0]);

        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().text(), "1k = 22v; 3k = 4v;");
    }

    #[test]
    fn replace_all_with_no_matches_records_no_undo_step() {
        let mut editor = Editor::from_text("abc");
        assert_eq!(
            editor
                .replace_all_matches("zzz", &FindOptions::default(), "x")
                .unwrap(),
            0
        );
        assert_eq!(editor.buffer().text(), "abc");
        assert_eq!(cursors(&editor), vec![0]);
        assert!(!editor.can_undo());
    }

    // ---- Editor fold ownership, lifecycle and cursor invariant ----
    // (issue #741 slice 2)

    const FOLD_TEXT: &str = "fn a() {\n  one\n  two\n}\nfn b() {\n  three\n}\n";

    fn fold_lines(text: &str, start_row: usize, end_row: usize) -> FoldRange {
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
        FoldRange {
            start_byte,
            end_byte,
            start_row: 0,
            end_row: 0,
        }
    }

    fn fold_editor() -> Editor {
        let mut editor = Editor::from_text(FOLD_TEXT);
        editor.set_fold_ranges(&[fold_lines(FOLD_TEXT, 0, 3), fold_lines(FOLD_TEXT, 4, 6)]);
        editor
    }

    fn hidden_lines(editor: &Editor) -> Vec<(usize, usize)> {
        editor
            .fold_state()
            .hidden_lines()
            .iter()
            .map(|range| (range.start, range.end))
            .collect()
    }

    fn assert_cursors_visible(editor: &Editor) {
        let hidden = editor.fold_state().hidden_lines();
        for sel in editor.selections().as_slice() {
            for offset in [sel.anchor, sel.head] {
                assert!(offset <= editor.buffer().len_chars());
                let line = editor.buffer().line_of_char(offset);
                assert!(
                    !hidden
                        .iter()
                        .any(|range| range.start <= line && line < range.end),
                    "selection endpoint {offset} on hidden line {line} (hidden {hidden:?})"
                );
            }
        }
    }

    #[test]
    fn set_fold_ranges_recomputes_rows_clamps_and_installs_laminar() {
        let mut editor = Editor::from_text(FOLD_TEXT);
        editor.set_fold_ranges(&[
            // Wrong caller rows must be recomputed from byte anchors.
            FoldRange {
                start_byte: 0,
                end_byte: 22,
                start_row: 77,
                end_row: 88,
            },
            // Crosses the outer range: dropped by laminarization.
            FoldRange {
                start_byte: 20,
                end_byte: 30,
                start_row: 0,
                end_row: 0,
            },
            FoldRange {
                start_byte: 23,
                end_byte: 41,
                start_row: 99,
                end_row: 99,
            },
            // Stale past-end anchors clamp to the end and drop.
            FoldRange {
                start_byte: 1000,
                end_byte: 2000,
                start_row: 1,
                end_row: 2,
            },
            // Single-line after row recomputation: dropped.
            FoldRange {
                start_byte: 9,
                end_byte: 14,
                start_row: 0,
                end_row: 5,
            },
        ]);
        let ranges = editor.fold_ranges();
        assert_eq!(ranges.len(), 2);
        assert_eq!(
            ranges[0].key,
            FoldKey {
                start_byte: 0,
                end_byte: 22
            }
        );
        assert_eq!(
            (ranges[0].start_row, ranges[0].end_row, ranges[0].level),
            (0, 3, 1)
        );
        assert_eq!(
            ranges[1].key,
            FoldKey {
                start_byte: 23,
                end_byte: 41
            }
        );
        assert_eq!(
            (ranges[1].start_row, ranges[1].end_row, ranges[1].level),
            (4, 6, 1)
        );
        assert!(editor.fold_state().hidden_lines().is_empty());
    }

    #[test]
    fn fold_action_snaps_selection_and_hidden_line_targets_enclosing_header() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(17)); // hidden line 2 once folded
        editor.handle(EditorCommand::SetSelections(set)).unwrap();

        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&true));
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);
        assert_cursors_visible(&editor);

        editor.apply_fold_action(FoldAction::Close, 5, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4), (5, 7)]);

        // Opening from a hidden line targets its enclosing closed header.
        editor.apply_fold_action(FoldAction::Open, 5, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        // Toggling from a hidden line opens its enclosing closed fold.
        editor.apply_fold_action(FoldAction::Toggle, 2, None);
        assert!(editor.fold_state().hidden_lines().is_empty());
    }

    #[test]
    fn external_selections_and_outcome_selections_snap_to_header() {
        let mut editor = fold_editor();
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        // Selection from hidden line 1 to visible line 4.
        let mut span = SelectionSet::default();
        span.add(Selection {
            anchor: 11,
            head: 23,
        });
        editor.handle(EditorCommand::SetSelections(span)).unwrap();
        assert_eq!(
            editor.selections().as_slice(),
            &[Selection {
                anchor: 0,
                head: 23
            }]
        );
        assert_cursors_visible(&editor);

        // Both endpoints hidden collapse onto the header cursor.
        let mut both = SelectionSet::default();
        both.add(Selection {
            anchor: 17,
            head: 15,
        });
        editor.handle(EditorCommand::SetSelections(both)).unwrap();
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);

        // apply_edit outcome selections bypass SetSelections: snap too.
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(17));
        let outcome = editor
            .apply_replace_range(0..4, "fn z", after, false)
            .unwrap();
        assert!(outcome.buffer_changed);
        assert!(editor.buffer().text().starts_with("fn z() {"));
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);
        assert_eq!(outcome.selections, *editor.selections());
    }

    #[test]
    fn hidden_line_edits_open_covering_folds_before_applying() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        editor.apply_fold_action(FoldAction::Close, 2, None);

        // Editing the visible header keeps the fold closed.
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));
        editor
            .apply_replace_range(0..4, "fn z", after.clone(), false)
            .unwrap();
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&true));

        // Editing a hidden line opens it first (replace-range path).
        editor
            .apply_replace_range(17..20, "TWO", after.clone(), false)
            .unwrap();
        assert_eq!(editor.buffer().line(2), "  TWO\n");
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&false));

        // replace-all hunks hidden across the fold open it first too.
        let mut editor = fold_editor();
        editor.apply_fold_action(FoldAction::Close, 2, None);
        let replaced = editor
            .replace_all_matches("o", &FindOptions::default(), "0")
            .unwrap();
        assert_eq!(replaced, 2);
        assert_eq!(editor.buffer().line(1), "  0ne\n");
        assert_eq!(editor.buffer().line(2), "  tw0\n");
        assert!(editor.fold_state().hidden_lines().is_empty());
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), FOLD_TEXT);
        assert!(editor.fold_state().hidden_lines().is_empty());
    }

    #[test]
    fn nested_closed_folds_both_open_for_a_hidden_edit() {
        let mut editor = Editor::from_text(FOLD_TEXT);
        editor.set_fold_ranges(&[fold_lines(FOLD_TEXT, 0, 3), fold_lines(FOLD_TEXT, 1, 2)]);
        let key_outer = editor.fold_ranges()[0].key;
        let key_inner = editor.fold_ranges()[1].key;
        editor.apply_fold_action(FoldAction::Close, 2, None); // inner
        editor.apply_fold_action(FoldAction::Close, 1, None); // outer
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key_outer), Some(&true));
        assert_eq!(editor.fold_state().manual().get(&key_inner), Some(&true));

        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));
        editor
            .apply_replace_range(17..20, "TWO", after, false)
            .unwrap();
        assert_eq!(editor.buffer().line(2), "  TWO\n");
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_outer), Some(&false));
        assert_eq!(editor.fold_state().manual().get(&key_inner), Some(&false));
    }

    #[test]
    fn undo_and_redo_of_hidden_text_open_the_fold_first() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(9)); // line 1 start, visible before folding
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("X".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().line(1), "X  one\n");
        let inserted_key = editor.fold_ranges()[0].key;
        assert_eq!(
            inserted_key,
            FoldKey {
                start_byte: 0,
                end_byte: 23
            }
        );

        editor.apply_fold_action(FoldAction::Close, 1, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.fold_state().manual().get(&inserted_key), Some(&true));
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);

        // Undo deletes text inside the closed fold: opens it first.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), FOLD_TEXT);
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_ranges()[0].key, key_a);
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&false));

        // Close again, then redo inserts inside the fold: opens first.
        editor.apply_fold_action(FoldAction::Close, 1, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().line(1), "X  one\n");
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(
            editor.fold_state().manual().get(&inserted_key),
            Some(&false)
        );
    }

    #[test]
    fn handle_edit_and_undo_redo_remap_fold_anchors_and_rows() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        let key_b = editor.fold_ranges()[1].key;
        editor.apply_fold_action(FoldAction::Close, 5, None);
        assert_eq!(hidden_lines(&editor), vec![(5, 7)]);

        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("\n".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), format!("\n{FOLD_TEXT}"));
        let ranges = editor.fold_ranges();
        assert_eq!(
            ranges[0].key,
            FoldKey {
                start_byte: 1,
                end_byte: 23
            }
        );
        assert_eq!((ranges[0].start_row, ranges[0].end_row), (1, 4));
        assert_eq!(
            ranges[1].key,
            FoldKey {
                start_byte: 24,
                end_byte: 42
            }
        );
        assert_eq!((ranges[1].start_row, ranges[1].end_row), (5, 7));
        assert_eq!(hidden_lines(&editor), vec![(6, 8)]);
        let moved_b = FoldKey {
            start_byte: 24,
            end_byte: 42,
        };
        assert_eq!(editor.fold_state().manual().get(&moved_b), Some(&true));
        assert_eq!(editor.fold_state().manual().len(), 1);

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), FOLD_TEXT);
        assert_eq!(editor.fold_ranges()[0].key, key_a);
        assert_eq!(editor.fold_ranges()[1].key, key_b);
        assert_eq!(
            (
                editor.fold_ranges()[1].start_row,
                editor.fold_ranges()[1].end_row
            ),
            (4, 6)
        );
        assert_eq!(hidden_lines(&editor), vec![(5, 7)]);
        assert_eq!(editor.fold_state().manual().get(&key_b), Some(&true));

        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().text(), format!("\n{FOLD_TEXT}"));
        assert_eq!(editor.fold_ranges()[1].key, moved_b);
        assert_eq!(hidden_lines(&editor), vec![(6, 8)]);
    }

    #[test]
    fn multi_hunk_replace_remaps_per_hunk_and_preserves_fold_between() {
        let text = "aa\nfn x() {\n  body\n}\nzz\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 1, 3)]);
        let key = editor.fold_ranges()[0].key;
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(2, 4)]);
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));

        editor
            .apply_replace_hunks(
                &[edit::Edit::new(0..2, "AA"), edit::Edit::new(21..23, "ZZ")],
                after.clone(),
                false,
            )
            .unwrap();
        assert_eq!(editor.buffer().text(), "AA\nfn x() {\n  body\n}\nZZ\n");
        assert_eq!(editor.fold_ranges()[0].key, key);
        assert_eq!(
            (
                editor.fold_ranges()[0].start_row,
                editor.fold_ranges()[0].end_row
            ),
            (1, 3)
        );
        assert_eq!(hidden_lines(&editor), vec![(2, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key), Some(&true));

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), text);
        assert_eq!(editor.fold_ranges()[0].key, key);
        assert_eq!(editor.fold_state().manual().get(&key), Some(&true));

        // Two hunks with a newline before the fold and a replacement after
        // it: the fold shifts once, not across the untouched middle.
        editor
            .apply_replace_hunks(
                &[
                    edit::Edit::new(0..0, "X\n"),
                    edit::Edit::new(21..23, "ZZZZ"),
                ],
                after,
                false,
            )
            .unwrap();
        assert_eq!(editor.buffer().text(), "X\naa\nfn x() {\n  body\n}\nZZZZ\n");
        assert_eq!(
            editor.fold_ranges()[0].key,
            FoldKey {
                start_byte: 5,
                end_byte: 22
            }
        );
        assert_eq!(
            (
                editor.fold_ranges()[0].start_row,
                editor.fold_ranges()[0].end_row
            ),
            (2, 4)
        );
        assert_eq!(hidden_lines(&editor), vec![(3, 5)]);
        let moved = FoldKey {
            start_byte: 5,
            end_byte: 22,
        };
        assert_eq!(editor.fold_state().manual().get(&moved), Some(&true));
        assert_eq!(editor.fold_state().manual().len(), 1);
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn multi_hunk_hitting_hidden_line_opens_fold_and_invalid_hunks_do_nothing() {
        let text = "aa\nfn x() {\n  body\n}\nzz\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 1, 3)]);
        let key = editor.fold_ranges()[0].key;
        editor.apply_fold_action(FoldAction::Close, 2, None);
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));
        editor
            .apply_replace_hunks(
                &[edit::Edit::new(0..2, "AA"), edit::Edit::new(14..18, "BODY")],
                after.clone(),
                false,
            )
            .unwrap();
        assert_eq!(editor.buffer().text(), "AA\nfn x() {\n  BODY\n}\nzz\n");
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));

        let before = editor.buffer().text();
        let sels = editor.selections().clone();
        // Reversed (including a reversed range spanning lines, whose
        // unnormalised line span used to underflow), out-of-bounds, and
        // overlapping hunks fail atomically.
        assert!(editor
            .apply_replace_hunks(&[edit::Edit::new(10..5, "x")], after.clone(), false)
            .is_err());
        assert!(editor
            .apply_replace_hunks(&[edit::Edit::new(20..0, "x")], after.clone(), false)
            .is_err());
        assert!(editor
            .apply_replace_hunks(&[edit::Edit::new(0..999, "x")], after.clone(), false)
            .is_err());
        assert!(editor
            .apply_replace_hunks(
                &[edit::Edit::new(0..4, "x"), edit::Edit::new(2..5, "y")],
                after,
                false,
            )
            .is_err());
        assert_eq!(editor.buffer().text(), before);
        assert_eq!(editor.selections(), &sels);
    }

    #[test]
    fn disabled_hides_nothing_but_reenable_snaps_and_reseed_clears() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        editor.set_fold_enabled(false);
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&true));
        // While disabled, line 2 is visible and may hold the cursor.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(17));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(17)]);
        editor.set_fold_enabled(true);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);
        assert_cursors_visible(&editor);

        // Reseed clears ranges, manual overrides, foldlevel and foldenable.
        editor.set_foldlevel(5);
        editor.set_fold_enabled(false);
        editor.reseed(Buffer::from_text("fresh\ntext"));
        assert!(editor.fold_ranges().is_empty());
        assert!(editor.fold_state().manual().is_empty());
        assert_eq!(editor.fold_state().foldlevel(), 99);
        assert!(editor.fold_state().enabled());
        assert!(editor.fold_state().hidden_lines().is_empty());
    }

    #[test]
    fn move_landing_on_hidden_line_snaps_to_header() {
        let mut editor = fold_editor();
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        // Slice 4: Down from a closed header steps to the next visible
        // line after the fold (never onto hidden text).
        let mut at_header = SelectionSet::default();
        at_header.add(Selection::cursor(0));
        editor
            .handle(EditorCommand::SetSelections(at_header))
            .unwrap();
        editor.handle(EditorCommand::Move(Motion::Down)).unwrap();
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(23)]);
        assert_cursors_visible(&editor);

        // Up from just below the fold steps back onto its header.
        let mut below = SelectionSet::default();
        below.add(Selection::cursor(23)); // line 4 start, just below fold A
        editor.handle(EditorCommand::SetSelections(below)).unwrap();
        editor.handle(EditorCommand::Move(Motion::Up)).unwrap();
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);
        assert_cursors_visible(&editor);
    }

    #[test]
    fn reversed_cross_line_hunk_errors_without_panicking() {
        let mut editor = Editor::from_text("a\nb\nc\nd\n");
        let mut after = SelectionSet::default();
        after.add(Selection::cursor(0));
        let reversed = std::ops::Range { start: 8, end: 0 };
        assert!(editor
            .apply_replace_hunks(&[edit::Edit::new(reversed, "x")], after, false)
            .is_err());
        assert_eq!(editor.buffer().text(), "a\nb\nc\nd\n");
    }

    #[test]
    fn set_foldlevel_adopt_and_clear_lifecycle_snap_selections() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(32)); // line 5, inner of fold B
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.apply_fold_action(FoldAction::Close, 2, None); // manual A
        assert_eq!(editor.fold_state().manual().len(), 1);

        // :set foldlevel clears manual and level-closes both folds; cursor
        // in fold B snaps to B's header (line 4 start char 23).
        editor.set_foldlevel(0);
        assert!(editor.fold_state().manual().is_empty());
        assert_eq!(hidden_lines(&editor), vec![(1, 4), (5, 7)]);
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(23)]);
        assert_cursors_visible(&editor);
        editor.set_foldlevel(99);
        assert!(editor.fold_state().hidden_lines().is_empty());

        // adopt intersects manual with installed keys and snaps.
        let mut manual = BTreeMap::new();
        manual.insert(key_a, true);
        let stale = FoldKey {
            start_byte: 7,
            end_byte: 8,
        };
        manual.insert(stale, true);
        let mut inner = SelectionSet::default();
        inner.add(Selection::cursor(17));
        editor.handle(EditorCommand::SetSelections(inner)).unwrap();
        editor.adopt_fold_closed_state(manual, 99, true);
        assert_eq!(editor.fold_state().manual().len(), 1);
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&true));
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(editor.selections().as_slice(), &[Selection::cursor(0)]);

        editor.clear_fold_ranges();
        assert!(editor.fold_ranges().is_empty());
        assert!(editor.fold_state().manual().is_empty());
        assert!(editor.fold_state().hidden_lines().is_empty());
    }

    #[test]
    fn handle_command_spanning_hidden_fold_opens_it_before_editing() {
        let mut editor = fold_editor();
        editor.apply_fold_action(FoldAction::Close, 2, None);
        // Endpoints are visible (header start and line 4 start) but the
        // selection spans the hidden lines in between.
        let mut spanning = SelectionSet::default();
        spanning.add(Selection {
            anchor: 0,
            head: 23,
        });
        editor
            .handle(EditorCommand::SetSelections(spanning))
            .unwrap();
        assert_eq!(
            editor.selections().as_slice(),
            &[Selection {
                anchor: 0,
                head: 23
            }]
        );
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        editor.handle(EditorCommand::Backspace).unwrap();
        assert!(editor.buffer().text().starts_with("fn b() {"));
        assert!(editor.fold_state().hidden_lines().is_empty());
        // Deleting the whole fold span collapses its key to 0..0 (empty
        // keys are dropped at the next reconcile); the manual-open state
        // survives on the remapped key.
        assert_eq!(
            editor.fold_state().manual().get(&FoldKey {
                start_byte: 0,
                end_byte: 0
            }),
            Some(&false)
        );
        assert_cursors_visible(&editor);
    }

    #[test]
    fn multibyte_byte_anchors_normalize_and_remap_by_bytes() {
        let text = "é\nline2\nline3\nend\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[FoldRange {
            start_byte: 3,
            end_byte: 14,
            start_row: 99,
            end_row: 99,
        }]);
        let key = FoldKey {
            start_byte: 3,
            end_byte: 14,
        };
        assert_eq!(editor.fold_ranges()[0].key, key);
        assert_eq!(
            (
                editor.fold_ranges()[0].start_row,
                editor.fold_ranges()[0].end_row
            ),
            (1, 2)
        );
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(hidden_lines(&editor), vec![(2, 3)]);

        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("é".to_owned()))
            .unwrap();
        // Two UTF-8 bytes inserted before the fold shift both anchors
        // by 2, while one char was inserted.
        assert_eq!(editor.buffer().text(), format!("é{text}"));
        assert_eq!(
            editor.fold_ranges()[0].key,
            FoldKey {
                start_byte: 5,
                end_byte: 16
            }
        );
        assert_eq!(hidden_lines(&editor), vec![(2, 3)]);
        let moved = FoldKey {
            start_byte: 5,
            end_byte: 16,
        };
        assert_eq!(editor.fold_state().manual().get(&moved), Some(&true));

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), text);
        assert_eq!(editor.fold_ranges()[0].key, key);
        assert_eq!(editor.fold_state().manual().get(&key), Some(&true));
    }

    #[test]
    fn no_fold_edit_path_leaves_fold_state_untouched() {
        let mut editor = Editor::from_text("abc");
        editor
            .handle(EditorCommand::InsertText("X".to_owned()))
            .unwrap();
        editor.handle(EditorCommand::Undo).unwrap();
        editor.handle(EditorCommand::Redo).unwrap();
        assert_eq!(editor.buffer().text(), "Xabc");
        assert_eq!(editor.fold_state().version(), 0);
        assert!(editor.fold_ranges().is_empty());
    }

    #[test]
    fn editor_movement_steps_visible_lines_and_preserves_goal() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        let key_b = editor.fold_ranges()[1].key;
        editor.apply_fold_action(FoldAction::Close, 0, None);
        editor.apply_fold_action(FoldAction::Close, 4, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4), (5, 7)]);
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&true));
        assert_eq!(editor.fold_state().manual().get(&key_b), Some(&true));

        let mut set = SelectionSet::default();
        set.add(Selection::cursor(5)); // line 0, column 5
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let down = editor.handle(EditorCommand::Move(Motion::Down)).unwrap();
        assert_eq!(down.selections.as_slice(), &[Selection::cursor(28)]); // line 4 col 5
        assert_eq!(editor.goal_column, Some(5));
        let down = editor.handle(EditorCommand::Move(Motion::Down)).unwrap();
        // Line 7 is the empty line after the trailing newline.
        assert_eq!(down.selections.as_slice(), &[Selection::cursor(42)]);
        let up = editor.handle(EditorCommand::Move(Motion::Up)).unwrap();
        assert_eq!(up.selections.as_slice(), &[Selection::cursor(28)]);
        let up = editor.handle(EditorCommand::Move(Motion::Up)).unwrap();
        assert_eq!(up.selections.as_slice(), &[Selection::cursor(5)]);
        let up = editor.handle(EditorCommand::Move(Motion::Up)).unwrap();
        assert_eq!(up.selections.as_slice(), &[Selection::cursor(0)]);
        assert_cursors_visible(&editor);
        // Folds stay closed through visible-line stepping.
        assert_eq!(hidden_lines(&editor), vec![(1, 4), (5, 7)]);

        // Class C: logical DocumentEnd lands on a hidden last line and
        // snaps to the enclosing fold's header line start.
        let mut logical = Editor::from_text("ab\ncd\nef\ngh");
        logical.set_fold_ranges(&[fold_lines("ab\ncd\nef\ngh", 0, 3)]);
        logical.apply_fold_action(FoldAction::Close, 0, None);
        assert_eq!(hidden_lines(&logical), vec![(1, 4)]);
        let outcome = logical
            .handle(EditorCommand::Move(Motion::DocumentEnd))
            .unwrap();
        assert_eq!(outcome.selections.as_slice(), &[Selection::cursor(0)]);
        assert_cursors_visible(&logical);
    }

    #[test]
    fn editor_find_reveals_folds_on_moving_landings() {
        let mut editor = fold_editor();
        let key_a = editor.fold_ranges()[0].key;
        editor.apply_fold_action(FoldAction::Close, 1, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        // Count/all-style queries are non-moving: they never reveal.
        assert_eq!(
            editor
                .find_match_count("one", &FindOptions::default())
                .unwrap(),
            1
        );
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        // A failed find leaves folds untouched too.
        assert!(editor
            .find_next_match("zzz", &FindOptions::default(), false)
            .unwrap()
            .is_none());
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);

        // find-next lands in the hidden fold: reveals it before selecting.
        let found = editor
            .find_next_match("one", &FindOptions::default(), false)
            .unwrap()
            .expect("match on hidden line");
        assert_eq!((found.start(), found.end()), (11, 14));
        assert!(hidden_lines(&editor).is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&false));
        assert_eq!(
            editor.selections().as_slice(),
            &[Selection {
                anchor: 11,
                head: 14
            }]
        );
        assert_cursors_visible(&editor);

        // find-prev (wrapping) likewise reveals a hidden match line.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.apply_fold_action(FoldAction::Close, 1, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        let found = editor
            .find_prev_match("two", &FindOptions::default(), true)
            .unwrap()
            .expect("wrapped match on hidden line");
        assert_eq!((found.start(), found.end()), (17, 20));
        assert!(hidden_lines(&editor).is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&false));
        assert_eq!(
            editor.selections().as_slice(),
            &[Selection {
                anchor: 17,
                head: 20
            }]
        );
        assert_cursors_visible(&editor);

        // replace-next reveals its hidden match line before replacing.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.apply_fold_action(FoldAction::Close, 1, None);
        assert_eq!(hidden_lines(&editor), vec![(1, 4)]);
        assert_eq!(
            editor
                .replace_next_match("two", &FindOptions::default(), "TWO", false)
                .unwrap(),
            1
        );
        assert!(editor.buffer().line(2).contains("TWO"));
        assert!(hidden_lines(&editor).is_empty());
        assert_eq!(editor.fold_state().manual().get(&key_a), Some(&false));
        assert_cursors_visible(&editor);
    }

    mod proptest_folds {
        use super::*;
        use tear_pbt::prelude::*;

        type FoldOpCase = (String, Vec<(usize, usize)>, Vec<(u8, usize, usize, i8)>);

        fn line_text() -> Gen<String> {
            gens::vec(gens::string_of(gens::char_range('a'..='z'), 0..=5), 1..8)
                .map(|lines| lines.join("\n"))
        }

        fn visible(editor: &Editor) -> bool {
            let hidden = editor.fold_state().hidden_lines();
            for sel in editor.selections().as_slice() {
                for offset in [sel.anchor, sel.head] {
                    if offset > editor.buffer().len_chars() {
                        return false;
                    }
                    let line = editor.buffer().line_of_char(offset);
                    if hidden.iter().any(|r| r.start <= line && line < r.end) {
                        return false;
                    }
                }
            }
            true
        }

        fn invariants(editor: &Editor) -> Result<(), String> {
            prop_assert!(visible(editor));
            let hidden = editor.fold_state().hidden_lines();
            for range in hidden {
                prop_assert!(range.start < range.end);
                prop_assert!(range.end <= editor.buffer().line_count());
            }
            for pair in hidden.windows(2) {
                prop_assert!(pair[0].end <= pair[1].start);
            }
            let len_bytes = editor.buffer().len_bytes();
            let last_line = editor.buffer().line_count().saturating_sub(1);
            let ranges = editor.fold_ranges();
            for fold in ranges {
                prop_assert!(fold.key.start_byte <= fold.key.end_byte);
                prop_assert!(fold.key.end_byte <= len_bytes);
                prop_assert!(fold.start_row <= fold.end_row);
                prop_assert!(fold.end_row <= last_line);
                prop_assert!(fold.level >= 1 && fold.level <= 99);
            }
            for key in editor.fold_state().manual().keys() {
                prop_assert!(ranges.iter().any(|fold| fold.key == *key));
            }
            Ok(())
        }

        #[test]
        fn random_fold_operations_keep_cursor_visible_and_anchors_current() {
            property(
                gens::tuple((
                    line_text(),
                    gens::vec(
                        gens::tuple((gens::usize_range(0..=6), gens::usize_range(0..=6))),
                        0..5,
                    ),
                    gens::vec(
                        gens::tuple((
                            gens::u8_range(0..=6),
                            gens::usize_range(0..=12),
                            gens::usize_range(0..=3),
                            gens::i8_range(0..=3),
                        )),
                        0..30,
                    ),
                )),
                |_cx, (text, raw_folds, ops): FoldOpCase| -> Result<(), String> {
                    let mut editor = Editor::from_text(&text);
                    let line_count = editor.buffer().line_count();
                    let ranges: Vec<FoldRange> = raw_folds
                        .into_iter()
                        .filter_map(|(a, b)| {
                            let s = a % line_count;
                            let e = b % line_count;
                            if s >= e {
                                return None;
                            }
                            let start_char = editor.buffer().line_start_char(s);
                            let end_char = if e + 1 < line_count {
                                editor.buffer().line_start_char(e + 1).saturating_sub(1)
                            } else {
                                editor.buffer().len_chars()
                            };
                            Some(FoldRange {
                                start_byte: editor.buffer().char_to_byte(start_char),
                                end_byte: editor.buffer().char_to_byte(end_char),
                                start_row: 0,
                                end_row: 0,
                            })
                        })
                        .collect();
                    editor.set_fold_ranges(&ranges);
                    invariants(&editor)?;

                    let actions = [
                        FoldAction::Close,
                        FoldAction::Open,
                        FoldAction::Toggle,
                        FoldAction::CloseRecursive,
                        FoldAction::OpenRecursive,
                        FoldAction::ToggleRecursive,
                        FoldAction::OpenAtCursor,
                        FoldAction::Update,
                        FoldAction::Reset,
                        FoldAction::FoldMore,
                        FoldAction::FoldLess,
                        FoldAction::CloseAll,
                        FoldAction::OpenAll,
                    ];
                    for (kind, a, b, delta) in ops {
                        let len = editor.buffer().len_chars();
                        match kind {
                            0 => {
                                let action = actions[a % actions.len()];
                                let line = b % editor.buffer().line_count();
                                let count = if a % 2 == 0 {
                                    None
                                } else {
                                    NonZeroUsize::new((b % 4) + 1)
                                };
                                editor.apply_fold_action(action, line, count);
                            }
                            1 => editor.set_fold_enabled(a % 2 == 0),
                            2 => editor.set_foldlevel(i32::from(delta)),
                            3 => {
                                let mut set = SelectionSet::default();
                                let count = (b % 3) + 1;
                                for k in 0..count {
                                    let off = (b * 7 + k * 3 + a) % (len + 1);
                                    set.add(Selection::cursor(off));
                                }
                                editor.handle(EditorCommand::SetSelections(set)).unwrap();
                            }
                            4 => {
                                let text = ["a", "\n", "é"][b % 3];
                                editor
                                    .handle(EditorCommand::InsertText(text.to_owned()))
                                    .unwrap();
                            }
                            5 => {
                                if b % 2 == 0 {
                                    editor.handle(EditorCommand::Undo).unwrap();
                                } else {
                                    editor.handle(EditorCommand::Redo).unwrap();
                                }
                            }
                            _ => {
                                let range = 0..0;
                                let mut after = SelectionSet::default();
                                after.add(Selection::cursor(0));
                                editor
                                    .apply_replace_range(range, ["x", "\n"][b % 2], after, false)
                                    .unwrap();
                            }
                        }
                        invariants(&editor)?;
                    }
                    Ok(())
                },
            )
            .runs(96)
            .failure_dir("none")
            .check();
        }
    }
}
