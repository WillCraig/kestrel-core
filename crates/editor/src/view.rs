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

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::time::Instant;

use kestrel_syntax::indent::IndentOptions;
use kestrel_syntax::Language;
use kestrel_text::layout::{sanitize_font_size, LayoutCache, MonospaceShaper};
use kestrel_text::wrap::{MonospaceWidth, WrapConfig, WrapMap};

use crate::edit;
use crate::frame::HighlightSpan;
use crate::movement::{apply_motion, Motion};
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

/// How the file on disk relates to this editor's saved baseline and
/// current text, as classified by [`Editor::check_external`]
/// (issue #450). The shell watches the file (see
/// `kestrel-project::fs`) and, on an event, asks the editor which
/// case it is in *before* deciding: reload-in-place for
/// [`ExternalOnly`](ExternalChange::ExternalOnly), prompt for
/// [`Conflict`](ExternalChange::Conflict), proceed silently
/// otherwise. Core classifies; the shell owns the prompt UX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalChange {
    /// Disk bytes still match the saved baseline and the buffer is
    /// unmodified since: nothing to do.
    Unchanged,
    /// Disk bytes diverged from the saved baseline but the buffer
    /// has no unsaved edits: safe to reload in place (reseed).
    ExternalOnly,
    /// The buffer has unsaved edits; disk still matches the saved
    /// baseline: safe to save over it.
    LocalOnly,
    /// Both sides diverged from the saved baseline: saving would
    /// destroy the on-disk edit, reloading would destroy the local
    /// one. The shell must ask (or merge) — never pick silently.
    Conflict,
    /// The file no longer exists on disk. Reported regardless of
    /// local dirtiness; pair with [`Editor::is_dirty`] to decide
    /// between "recreate on save" and "forget the tab".
    Deleted,
}

/// Fingerprint of a byte string (see [`Editor::check_external`]):
/// FNV-free SipHash via the std hasher, compared only against
/// fingerprints computed the same way in this process. Never
/// persisted.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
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
    buffer: Buffer,
    selections: SelectionSet,
    undo: EditorUndoTree,
    config: EditorConfig,
    pub(crate) shaper: MonospaceShaper,
    pub(crate) cache: LayoutCache,
    wrap_map: Option<WrapMap<MonospaceWidth>>,
    /// Text width (points, excluding gutter) the wrap map was built at.
    wrap_text_width: f32,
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
    /// Saved-baseline identity for dirty/external tracking
    /// (issue #450): the buffer version and content fingerprint at
    /// the last [`mark_saved`](Editor::mark_saved) (construction
    /// counts as saved), plus the fingerprint of the encoded bytes
    /// (`Buffer::to_bytes`) saved baseline, which
    /// [`check_external`](Editor::check_external) compares disk
    /// bytes against. In-memory only; never persisted.
    saved_version: u64,
    saved_hash: u64,
    saved_bytes_hash: u64,
    goal_column: Option<usize>,
    moved_since_edit: bool,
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
        // Opening state is the saved baseline: construction starts
        // clean (issue #450). The bytes fingerprint costs one
        // `to_bytes` materialization at open — the same O(n) the
        // load already paid.
        let saved_version = buffer.version();
        let saved_hash = buffer.content_hash();
        let saved_bytes_hash = hash_bytes(&buffer.to_bytes());
        Self {
            undo: UndoTree::with_config(selections.clone(), config.undo),
            buffer,
            selections,
            config,
            shaper,
            cache,
            wrap_map: None,
            wrap_text_width: 0.0,
            highlights: Vec::new(),
            indent_language: None,
            text_cache: None,
            goal_column: None,
            moved_since_edit: false,
            saved_version,
            saved_hash,
            saved_bytes_hash,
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

    /// Whether the buffer text differs from the saved baseline
    /// (issue #450): false on a freshly opened or just-saved editor,
    /// true after any edit away from the saved text — including
    /// edits made through the Vim bridge. Undoing (or manually
    /// editing) back to the exact saved text reads clean again.
    ///
    /// Fast path: an unchanged buffer version short-circuits to
    /// clean; past that, a content fingerprint compare decides, so
    /// the version bump undo itself causes cannot strand the editor
    /// dirty. The fingerprint pass is O(text) — call on save-state
    /// transitions (tab bar, close prompt), not per frame.
    pub fn is_dirty(&self) -> bool {
        if self.buffer.version() == self.saved_version {
            return false;
        }
        self.buffer.content_hash() != self.saved_hash
    }

    /// Records the current buffer state as the saved baseline
    /// (issue #450). Call only after the encoded bytes are durable
    /// (an atomic save completed); from then on [`is_dirty`] and
    /// [`check_external`](Editor::check_external) measure against
    /// this state. Costs one `to_bytes` materialization + hash —
    /// save paths only, never the frame path.
    pub fn mark_saved(&mut self) {
        self.saved_version = self.buffer.version();
        self.saved_hash = self.buffer.content_hash();
        self.saved_bytes_hash = hash_bytes(&self.buffer.to_bytes());
    }

    /// Fingerprint of the encoded bytes at the saved baseline
    /// (compare against [`hash_bytes`]-equivalent disk fingerprints
    /// computed in-process; see [`check_external`](Editor::check_external)
    /// for the ready-made classification).
    pub fn saved_bytes_hash(&self) -> u64 {
        self.saved_bytes_hash
    }

    /// Classifies the on-disk file against this editor (issue #450):
    /// pass the file's current bytes (`None` when it no longer
    /// exists) and get back an [`ExternalChange`]. Comparison is on
    /// the encoded-byte fingerprint of the saved baseline, so it is
    /// encoding/BOM aware without the editor needing to know the
    /// shell's watcher setup. Reading the whole file per watch event
    /// is the shell's cost; events are infrequent.
    pub fn check_external(&self, disk_bytes: Option<&[u8]>) -> ExternalChange {
        let Some(disk_bytes) = disk_bytes else {
            return ExternalChange::Deleted;
        };
        let disk_changed = hash_bytes(disk_bytes) != self.saved_bytes_hash;
        match (disk_changed, self.is_dirty()) {
            (false, false) => ExternalChange::Unchanged,
            (true, false) => ExternalChange::ExternalOnly,
            (false, true) => ExternalChange::LocalOnly,
            (true, true) => ExternalChange::Conflict,
        }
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
    /// The adopted state becomes the new saved baseline
    /// ([`is_dirty`](Editor::is_dirty) reads clean, and
    /// [`check_external`](Editor::check_external) measures future
    /// disk edits against it): reseed means "the shell decided this
    /// disk state wins", never a silent merge.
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
        let existing = self.selections.clone();
        self.selections = self.clamped(existing);
        self.undo = UndoTree::with_config(self.selections.clone(), self.config.undo);
        self.highlights.clear();
        self.wrap_map = None;
        self.goal_column = None;
        self.moved_since_edit = true;
        self.mark_saved();
        changed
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
        let span = (range.start.min(len), range.end.min(len));
        let owned = text.to_owned();
        self.apply_edit(
            move |buf, sels| {
                edit::replace_range(buf, range.clone(), &owned, sels, selections_after.clone())
            },
            groupable_typing,
            span,
        )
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

        let outcome = op(&mut self.buffer, &self.selections)?;
        self.selections = outcome.selections;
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
        let mut set = SelectionSet::default();
        let mut goal = incoming_goal;
        for sel in self.selections.as_slice() {
            let (pos, new_goal) = apply_motion(text, sel.head, motion, incoming_goal);
            goal = new_goal;
            set.add(Selection::cursor(pos.min(len_chars)));
        }
        if set.is_empty() {
            set.add(Selection::cursor(0));
        }
        self.goal_column = goal;
        self.selections = set;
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
            tx.apply(&mut self.buffer);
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
            self.wrap_map = None;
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
    }

    /// The wrap map, when wrapping is enabled and built.
    pub(crate) fn wrap_map(&self) -> Option<&WrapMap<MonospaceWidth>> {
        self.wrap_map.as_ref()
    }

    /// Whether soft wrapping is enabled.
    pub fn wrap_enabled(&self) -> bool {
        self.config.wrap_enabled
    }

    /// Enables or disables soft wrapping. Enabling takes effect on the
    /// next frame (which builds the map at that viewport's width);
    /// disabling drops the map immediately.
    pub fn set_wrap_enabled(&mut self, enabled: bool) {
        self.config.wrap_enabled = enabled;
        if !enabled {
            self.wrap_map = None;
        }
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
        self.config.font_size = sanitize_font_size(size);
        self.wrap_map = None;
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
        let mut out = SelectionSet::default();
        for sel in set.as_slice() {
            out.add(Selection {
                anchor: sel.anchor.min(len),
                head: sel.head.min(len),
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
    fn dirty_lifecycle_save_undo_and_edit_back() {
        // Issue #450: no dirty tracking existed — the shell could
        // not prompt on close or tell undo-to-saved from divergent.
        let mut editor = Editor::from_text("hello\n");
        assert!(!editor.is_dirty(), "freshly opened is clean");

        editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert!(editor.is_dirty(), "edit diverges from saved baseline");

        editor.mark_saved();
        assert!(!editor.is_dirty(), "mark_saved re-baselines");

        // Undo past the save, then redo back onto it: clean again
        // only at the exact saved text (hash path — undo bumped the
        // buffer version past saved_version).
        editor.handle(EditorCommand::Undo).unwrap();
        assert!(editor.is_dirty(), "undone-away text differs from saved");
        editor.handle(EditorCommand::Redo).unwrap();
        assert!(!editor.is_dirty(), "redo onto saved text is clean");

        // Manual edit-back without undo also reads clean.
        editor
            .handle(EditorCommand::InsertText("y".to_owned()))
            .unwrap();
        assert!(editor.is_dirty());
        editor.handle(EditorCommand::Backspace).unwrap();
        assert!(!editor.is_dirty(), "edited back to saved text");
    }

    #[test]
    fn check_external_classifies_all_five_cases() {
        let mut editor = Editor::from_text("a\n");
        let saved_disk: &[u8] = b"a\n";
        assert_eq!(
            editor.check_external(Some(saved_disk)),
            ExternalChange::Unchanged
        );
        assert_eq!(
            editor.check_external(Some(b"b\n")),
            ExternalChange::ExternalOnly
        );
        assert_eq!(editor.check_external(None), ExternalChange::Deleted);

        editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert_eq!(
            editor.check_external(Some(saved_disk)),
            ExternalChange::LocalOnly
        );
        assert_eq!(
            editor.check_external(Some(b"b\n")),
            ExternalChange::Conflict,
            "both sides diverged: shell must prompt, never auto-pick"
        );
        assert_eq!(
            editor.check_external(None),
            ExternalChange::Deleted,
            "deletion reports Deleted even when dirty (pair with is_dirty)"
        );

        // Saving the local text re-baselines: same disk is Unchanged,
        // the old disk bytes now read as an external edit.
        let saved_now = editor.buffer().to_bytes();
        editor.mark_saved();
        assert_eq!(
            editor.check_external(Some(&saved_now)),
            ExternalChange::Unchanged
        );
        assert_eq!(
            editor.check_external(Some(saved_disk)),
            ExternalChange::ExternalOnly
        );
    }

    #[test]
    fn reseed_rebaselines_saved_state() {
        let mut editor = Editor::from_text("hello\n");
        editor
            .handle(EditorCommand::InsertText("x".to_owned()))
            .unwrap();
        assert!(editor.is_dirty());

        // Adopting the external state is clean by definition, and
        // future disk edits measure against the new baseline.
        assert!(editor.reseed(Buffer::from_text("hello external\n")));
        assert!(!editor.is_dirty());
        assert_eq!(
            editor.check_external(Some(b"hello external\n")),
            ExternalChange::Unchanged
        );
        assert_eq!(
            editor.check_external(Some(b"hello\n")),
            ExternalChange::ExternalOnly
        );
    }

    #[test]
    fn check_external_is_encoding_aware_for_utf16_saved_baseline() {
        use std::io::Cursor;
        // UTF-16LE with BOM: the saved fingerprint covers the encoded
        // bytes, so the original file bytes read Unchanged and any
        // re-encoded divergence reads ExternalOnly.
        let mut disk = vec![0xFF, 0xFE];
        for unit in "hi\n".encode_utf16() {
            disk.extend_from_slice(&unit.to_le_bytes());
        }
        let buffer = Buffer::load(Cursor::new(&disk)).unwrap();
        assert_eq!(buffer.encoding(), kestrel_buffer::Encoding::Utf16Le);
        let editor = Editor::new(buffer);
        assert!(!editor.is_dirty());
        assert_eq!(
            editor.check_external(Some(&disk)),
            ExternalChange::Unchanged
        );
        // Same text as UTF-8 on disk: bytes differ from the saved
        // baseline, so it is an external change (re-encode), not a
        // silent no-op.
        assert_eq!(
            editor.check_external(Some(b"hi\n")),
            ExternalChange::ExternalOnly
        );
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
            .apply_replace_range(reversed, "x", set, false)
            .is_err());
        assert_eq!(editor.buffer().text(), "hello world");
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
}
