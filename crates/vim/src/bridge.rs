//! Vim ↔ Editor bridge (issue #205).
//!
//! [`VimState`](crate::state::VimState) is a standalone replay engine
//! over a `String` + char offsets; [`Editor`](kestrel_editor::Editor)
//! owns the production buffer, multi-cursor selections and the undo
//! tree. This module is the translation between them:
//!
//! * [`VimBridge::feed`] feeds one notation sequence (the same strings
//!   [`VimState::feed`](crate::state::VimState::feed) accepts) through
//!   the Vim engine and applies the resulting text change to the
//!   editor as **one undo transaction per feed** — the diff between
//!   the old and new text is replaced in a single edit, so a
//!   `dw`, a dot-repeat `.`, a macro playback or a `:%s/…/…/` fed as
//!   one sequence is exactly one editor undo step. Pure single-char
//!   insertions (insert-mode typing fed key by key) go through the
//!   editor's groupable typing path, so a typing burst still groups
//!   into one undo step the way plain editor typing does.
//! * Selections are taken from
//!   [`VimState::visual_selections`](crate::state::VimState::visual_selections):
//!   one editor selection per visual segment (blockwise selections
//!   become per-line multi-cursors), with the segment containing the
//!   Vim cursor carrying it as its head. Outside visual modes the
//!   selection is a single cursor at the Vim cursor.
//! * [`VimBridge::sync_from_editor`] reconciles external editor
//!   changes (touch selection moves, IME commits): cursor-only moves
//!   are adopted in place; a text change made outside the bridge
//!   reseeds the Vim state from the editor text (registers, search
//!   history and dot-repeat history reset; the applied ideavimrc
//!   config, filename/commentstring, indent/view settings and the
//!   installed clipboard backend are carried over, issues #305/#350). While Vim mode is on,
//!   route edits through the bridge and undo through Vim (`u`) so the
//!   two undo histories stay in step — an editor-side undo of a
//!   bridged edit is reconciled by the next [`feed`](VimBridge::feed)
//!   via the reseed path.
//!
//! Effects ([`VimEffect`](crate::state::VimEffect)) produced by a feed
//! (`:w`, messages, shell commands) are returned to the caller; the
//! bridge itself only applies text + selections to the editor.
//!
//! # Example
//!
//! ```
//! use kestrel_editor::Editor;
//! use kestrel_vim::bridge::VimBridge;
//!
//! let mut editor = Editor::from_text("hello world");
//! let mut bridge = VimBridge::new(&editor);
//! bridge.feed(&mut editor, "dw");
//! assert_eq!(editor.buffer().text(), "world");
//!
//! // The whole `dw` is one editor undo step.
//! editor.handle(kestrel_editor::EditorCommand::Undo).unwrap();
//! assert_eq!(editor.buffer().text(), "hello world");
//! ```

use kestrel_editor::{edit, Editor, EditorCommand, FoldKey, Selection, SelectionSet};

use crate::state::{Key, VimEffect, VimState};
use crate::Mode;

/// Stateful translation between one [`Editor`] and one [`VimState`].
///
/// Construct with [`VimBridge::new`] from the editor's current text
/// and primary cursor, then drive every Vim key sequence through
/// [`feed`](Self::feed) with the same editor handle.
pub struct VimBridge {
    vim: VimState,
    /// `Buffer::version` of the editor at the last successful sync
    /// (editor text == Vim text at that point). The version bumps on
    /// every buffer mutation, so equality on the next feed proves
    /// the editor text is unchanged and the whole-document compare
    /// in `sync_from_editor` can be skipped (#326).
    synced_version: u64,
    /// `VimState::text_version` at that same sync (issue #410).
    /// Equality on the next apply — together with
    /// `synced_version` — proves the Vim text cannot have changed
    /// either, so motion-only feeds install selections only and
    /// never materialize the editor document.
    synced_text_version: u64,
    /// `Editor::buffer_epoch` at that same sync (issue #565): a
    /// reseeded buffer restarts its version at 0, so version
    /// equality across a reseed is coincidence, not proof of
    /// unchanged text. The fast paths require an epoch match too.
    synced_epoch: u64,
    /// The editor's primary selection head at that same sync
    /// (issue #600): cursor adoption keys on whether the editor
    /// cursor moved since the sync, so a divergence built on the
    /// Vim side (a `vim_mut()` motion) is never clobbered by the
    /// editor's stale cursor.
    synced_editor_head: usize,
    /// `FoldState::version` shared by the editor and the Vim fold
    /// snapshot at the last fold sync (issue #741, slice 7). Both
    /// sides bump their own version on a fold change; comparing either
    /// against this records which side changed and keeps the two
    /// snapshots in lockstep without cloning on motion-only feeds.
    synced_fold_version: u64,
}

impl VimBridge {
    /// Seeds the bridge from `editor`'s current text and primary
    /// cursor (an editor with no selections seeds cursor 0).
    /// The engine's `modified` flag seeds from
    /// [`Editor::is_dirty`](kestrel_editor::Editor::is_dirty): a
    /// bridge created over an already-dirty editor must not let
    /// `:q` quit clean over unsaved changes (issue #729).
    pub fn new(editor: &Editor) -> Self {
        let head = editor.selections().as_slice().first().map_or(0, |s| s.head);
        let mut vim = VimState::new(&editor.buffer().text());
        vim.set_fold_state(editor.fold_state().clone());
        vim.set_cursor(head);
        if editor.is_dirty() {
            vim.mark_modified();
        }
        let synced_text_version = vim.text_version();
        Self {
            vim,
            synced_version: editor.buffer().version(),
            synced_text_version,
            synced_epoch: editor.buffer_epoch(),
            synced_editor_head: head,
            synced_fold_version: editor.fold_state().version(),
        }
    }

    /// Wraps an existing [`VimState`] (e.g. one the shell has already
    /// configured with options/mappings). The next feed or
    /// [`sync_to_editor`](Self::sync_to_editor) applies its text to
    /// the editor being driven.
    pub fn from_vim(vim: VimState) -> Self {
        // No editor yet, so no version can match: the first sync
        // takes the slow (compare/reseed) path and records the
        // editor's version.
        Self {
            vim,
            synced_version: u64::MAX,
            synced_text_version: u64::MAX,
            synced_epoch: u64::MAX,
            synced_editor_head: usize::MAX,
            synced_fold_version: u64::MAX,
        }
    }

    /// The wrapped Vim engine (mode/cursor/registers for the shell's
    /// status line).
    pub fn vim(&self) -> &VimState {
        &self.vim
    }

    /// Mutable access to the wrapped engine (options, mappings,
    /// registers). Text changes made here directly are applied by
    /// the next [`sync_to_editor`](Self::sync_to_editor).
    pub fn vim_mut(&mut self) -> &mut VimState {
        &mut self.vim
    }

    /// The current Vim mode.
    pub fn mode(&self) -> Mode {
        self.vim.mode()
    }

    /// The key most recently dispatched by the engine without being
    /// consumed (issue #352; see
    /// [`VimState::last_unconsumed_key`]). The same keys also ride
    /// the [`VimEffect::UnconsumedKey`] effects returned by
    /// [`feed`](Self::feed); this accessor lets polling callers
    /// (the C API status return) check without draining effects.
    pub fn last_unconsumed_key(&self) -> Option<Key> {
        self.vim.last_unconsumed_key()
    }

    /// Reconciles external editor changes into the Vim state.
    ///
    /// When the buffer version is unchanged since the last sync
    /// the editor text provably matches, so only the cursor is
    /// adopted and no text is materialized (#326 fast path).
    /// Same text: only the primary cursor is adopted (touch taps,
    /// IME caret moves). Different text: the Vim state is reseeded
    /// from the editor text + primary cursor — the previous
    /// registers/search/dot-repeat history is discarded, because the
    /// engine's snapshot history no longer describes the buffer.
    /// The applied ideavimrc config (mappings), the live options
    /// (interactive `:set` toggles included), filename,
    /// commentstring, shiftwidth, page lines, wrap width, sneak
    /// gate and easymotion overlay opt-in carry over (#305, #473,
    /// #600): they are configuration, not buffer history, so an
    /// external edit must not silently revert the editor to Vim
    /// defaults. Insert/Replace mode carries over too (#600), so
    /// typing continues in mode after an IME/touch edit; Visual
    /// and Select anchors do not survive the fresh state. The
    /// `modified` flag instead re-seeds from the editor's saved
    /// fingerprint on either slow path (#729), so `:q` E37s
    /// exactly while the editor is dirty.
    pub fn sync_from_editor(&mut self, editor: &Editor) {
        let head = editor.selections().as_slice().first().map_or(0, |s| s.head);
        let fold_version = editor.fold_state().version();
        if editor.buffer().version() == self.synced_version
            && editor.buffer_epoch() == self.synced_epoch
        {
            // Fast path (#326): the buffer version bumps on every
            // mutation, so the editor text is exactly what it was
            // at the last sync — only a cursor move can be new.
            // The epoch check (#565) keeps a reseed — whose fresh
            // buffer restarts the version at 0 — off this path.
            // A Vim-side divergence built through
            // [`vim_mut`](Self::vim_mut) is preserved for
            // `sync_to_editor`, not reseeded away.
            //
            // Fold-only fast path (#741, slice 7): a fold change does
            // not bump the buffer version, so compare the fold-state
            // counter after the text checks and install the editor's
            // authoritative snapshot (ranges + closed state).
            if fold_version != self.synced_fold_version {
                self.vim.set_fold_state(editor.fold_state().clone());
                reclamp_vim_cursor(&mut self.vim);
            }
            self.adopt_external_cursor(editor, head);
            self.record_editor_head(editor);
            self.synced_fold_version = fold_version;
            return;
        }
        let text = editor.buffer().text();
        if text == self.vim.text() {
            if fold_version != self.synced_fold_version {
                self.vim.set_fold_state(editor.fold_state().clone());
                reclamp_vim_cursor(&mut self.vim);
            }
            self.adopt_external_cursor(editor, head);
            // The texts agree again (e.g. an editor-side undo
            // landed back on the Vim text): the editor's saved
            // fingerprint is the ground truth for `modified`, so
            // a stale flag from before the divergence must not
            // survive into `:q`/`:x` (issue #729).
            self.sync_modified_from_editor(editor);
        } else {
            // Collect carried configuration first, then move the
            // clipboard backend out of the old registers (#350):
            // an installed shell-pasteboard bridge is configuration,
            // not buffer history, so a reseed must not silently
            // revert yanks to the in-memory clipboard.
            let carried = {
                let old = &self.vim;
                (
                    old.applied_config().cloned(),
                    old.filename().map(str::to_owned),
                    old.commentstring_is_explicit()
                        .then(|| old.commentstring().to_owned()),
                    old.shiftwidth(),
                    old.page_lines(),
                    old.wrap_width(),
                    old.sneak_enabled(),
                    old.easymotion_overlay_enabled(),
                    old.options().clone(),
                    old.mode(),
                )
            };
            let clipboard = self.vim.registers_mut().take_clipboard();
            let mut vim = VimState::new(&text);
            if let Some(config) = carried.0 {
                vim.apply_config(config);
            }
            if let Some(name) = carried.1 {
                vim.set_filename(name);
            }
            if let Some(cs) = carried.2 {
                vim.set_commentstring(cs);
            }
            vim.set_shiftwidth(carried.3);
            vim.set_page_lines(carried.4);
            vim.set_wrap_width(carried.5);
            vim.set_sneak(carried.6);
            vim.set_easymotion_overlay(carried.7);
            vim.registers_mut().set_clipboard(clipboard);
            // Live options win over the config file's: an
            // interactive `:set` toggle never wrote back into
            // `applied_config`, so reapplying the config alone
            // would silently revert it (issue #600).
            vim.set_options(carried.8);
            // Insert/Replace survive the reseed so in-flight
            // typing continues in mode (issue #600); Visual and
            // Select anchors cannot outlive the fresh state.
            if matches!(carried.9, Mode::Insert | Mode::Replace) {
                vim.set_mode(carried.9);
            }
            // Fold ranges are editor-authoritative (#741, slice 7):
            // install the editor's current snapshot after carrying
            // the Vim configuration/options over, so a fresh engine
            // on an external text edit knows the remapped folds.
            vim.set_fold_state(editor.fold_state().clone());
            // `modified` does not carry either: the fresh state
            // starts clean, so seed it from the editor's saved
            // fingerprint — an external edit may have dirtied
            // (touch typing) or restored (external undo) the
            // saved bytes, and `:q` must E37 exactly when the
            // editor is dirty (issue #729).
            if editor.is_dirty() {
                vim.mark_modified();
            }
            set_vim_cursor(&mut vim, head);
            self.vim = vim;
        }
        // Both slow-path branches leave editor text == Vim text.
        self.synced_version = editor.buffer().version();
        self.synced_text_version = self.vim.text_version();
        self.synced_epoch = editor.buffer_epoch();
        self.synced_fold_version = fold_version;
        self.record_editor_head(editor);
    }

    /// Reconciles the engine's `modified` flag with the editor's
    /// saved fingerprint (issue #729): call after the shell saves
    /// or reseeds the editor outside the bridge (C API
    /// `mark_saved` / `save_to_path` / `replace_bytes`), so the
    /// status JSON and `:q` agree with the editor's dirty state.
    /// The fast-path sync deliberately does not do this on every
    /// feed: a `:w` effect clears the flag before the shell's
    /// write lands, and re-deriving it from a not-yet-saved
    /// editor on the next motion feed would flip it back.
    pub fn sync_modified_from_editor(&mut self, editor: &Editor) {
        if editor.is_dirty() {
            self.vim.mark_modified();
        } else {
            self.vim.mark_saved();
        }
    }

    /// Records the editor's primary selection head as the sync
    /// baseline for [`Self::adopt_external_cursor`] (issue #600).
    fn record_editor_head(&mut self, editor: &Editor) {
        self.synced_editor_head = editor.selections().as_slice().first().map_or(0, |s| s.head);
    }

    /// Adopts an external cursor move (touch tap, IME caret move)
    /// unless some editor selection already carries the Vim cursor
    /// (the bridge-installed containing segment, including one
    /// segment of a block selection) — then the Vim state stays
    /// untouched so goal-column/motion state survives key-by-key
    /// feeds.
    fn adopt_external_cursor(&mut self, editor: &Editor, head: usize) {
        // The editor cursor has not moved since the last sync:
        // any divergence is Vim-side (a `vim_mut()` motion built
        // ahead of `sync_to_editor`), which owns the cursor
        // until it applies (issue #600). The `from_vim` MAX
        // sentinel (no baseline recorded yet, issue #789) takes
        // the same branch: the wrapped VimState was built ahead
        // of the bridge, so its cursor wins the first sync and
        // the caller records the editor head as the baseline
        // for genuine external moves from here on.
        if head == self.synced_editor_head {
            return;
        }
        if self.synced_editor_head == usize::MAX {
            // First sync after `from_vim` (issue #789): preserve
            // the wrapped state's cursor, but re-clamp it once.
            // A state built ahead of the bridge may carry a
            // shell-placed cursor (`set_cursor_exact` /
            // `replace_text`) that sits past the last content
            // char, on a `'\n'`, or between a CRLF pair —
            // preserved verbatim, the first feed would act on
            // (or delete) the line ending (issue #639). The
            // re-clamp is a no-op for an already-valid cursor,
            // so goal-column state (`$`'s end-of-line goal)
            // survives the first sync untouched.
            reclamp_vim_cursor(&mut self.vim);
            return;
        }
        let in_sync = editor
            .selections()
            .as_slice()
            .iter()
            .any(|s| s.head == self.vim.cursor());
        if !in_sync {
            set_vim_cursor(&mut self.vim, head);
        }
    }

    /// Syncs the editor's display configuration (soft wrap, gutter
    /// presence, absolute/relative line numbers) from the Vim
    /// options (`wrap`, `number`, `relativenumber` — issue #519).
    /// Called on every apply and after ideavimrc loads, so
    /// `<leader>uw` / `<leader>ul` / `<leader>uL` and `:set` toggles
    /// change what the next frame renders, not just the options
    /// record. The toggle *command effects* still go to the shell
    /// as before.
    pub fn sync_display_options(&self, editor: &mut Editor) {
        sync_display_options(editor, self.vim.options());
    }

    /// Applies the Vim state's current text + selections to `editor`
    /// as at most one undo transaction. Returns whether the buffer
    /// text changed.
    ///
    /// The changed region is the minimal common-prefix/suffix diff,
    /// replaced in a single edit: single-char pure insertions take
    /// the editor's groupable typing path, everything else is a
    /// standalone (ungrouped) paste — so one call is one undo step,
    /// except that consecutive single-char insert-mode feeds group
    /// with each other exactly like typed editor input.
    pub fn sync_to_editor(&mut self, editor: &mut Editor) -> bool {
        self.apply_to_editor(editor)
    }

    /// Applies the Vim text + selections to `editor` (see
    /// [`sync_to_editor`](Self::sync_to_editor); returns whether
    /// the buffer text changed).
    ///
    /// Fast path (issue #410): when the editor buffer version and
    /// the Vim `text_version` both still match the last sync, the
    /// texts are provably identical — the Vim side can only have
    /// bumped its version by mutating, and any direct `vim_mut()`
    /// edit bumps it too — so selections are installed directly
    /// and the editor document is never materialized. Motion-only
    /// feeds (the overwhelmingly common case) take this path. Any
    /// mismatch falls back to the hunk-diffing apply path below.
    fn apply_to_editor(&mut self, editor: &mut Editor) -> bool {
        // Display options first: an options-only feed (`<leader>uw`)
        // takes the fast path below without touching the text.
        self.sync_display_options(editor);
        if editor.buffer().version() == self.synced_version
            && editor.buffer_epoch() == self.synced_epoch
            && self.vim.text_version() == self.synced_text_version
        {
            let _ = editor.handle(EditorCommand::SetSelections(selections_for(&self.vim)));
            self.sync_folds_after_fast_apply(editor);
            self.record_editor_head(editor);
            return false;
        }
        let old_text = editor.buffer().text();
        let new_text = self.vim.text();
        let before_folds = editor.fold_state().clone();
        let changed = apply_vim_text_body(editor, &self.vim, &old_text, new_text);
        // Two-way fold sync (issue #741, slice 7): write the Vim
        // snapshot's closed state back (adopt intersects manual keys
        // with the editor's installed ranges), preserving any fold the
        // applied edit opened, then make the editor's authoritative
        // ranges/keys the shared snapshot.
        let opened = edit_opened_fold_keys(&before_folds, editor.fold_state(), &old_text, new_text);
        self.write_back_fold_closed_state(editor, &opened);
        self.vim.set_fold_state(editor.fold_state().clone());
        reclamp_vim_cursor(&mut self.vim);
        self.synced_fold_version = editor.fold_state().version();
        self.synced_version = editor.buffer().version();
        self.synced_text_version = self.vim.text_version();
        self.synced_epoch = editor.buffer_epoch();
        self.record_editor_head(editor);
        changed
    }

    /// Writes the Vim snapshot's closed state (manual map + foldlevel +
    /// foldenable) back into the editor when it differs, through
    /// `Editor::adopt_fold_closed_state` (which intersects manual keys
    /// with the editor's installed ranges). `force_open` keys are the
    /// folds the applied edit opened; they stay manually open even if
    /// the Vim snapshot still had them closed.
    fn write_back_fold_closed_state(&mut self, editor: &mut Editor, force_open: &[FoldKey]) {
        let vim_fold = self.vim.fold_state();
        let manual = manual_with_forced_opens(editor, vim_fold.manual(), force_open);
        let foldlevel = vim_fold.foldlevel();
        let enabled = vim_fold.enabled();
        let differs = {
            let editor_fold = editor.fold_state();
            &manual != editor_fold.manual()
                || foldlevel != editor_fold.foldlevel()
                || enabled != editor_fold.enabled()
        };
        if differs {
            editor.adopt_fold_closed_state(manual, foldlevel, enabled);
        }
    }

    /// Fold half of the unchanged-text fast path (issue #741, slice 7):
    /// sync an editor-side fold change into Vim if that is the side
    /// that moved, otherwise write Vim's `z…`/option closed-state change
    /// back and refresh the shared snapshot. Motion-only feeds have
    /// both versions equal to `synced_fold_version` and return before
    /// any clone.
    fn sync_folds_after_fast_apply(&mut self, editor: &mut Editor) {
        let editor_fold_version = editor.fold_state().version();
        if editor_fold_version != self.synced_fold_version
            && self.vim.fold_state().version() == self.synced_fold_version
        {
            self.vim.set_fold_state(editor.fold_state().clone());
            reclamp_vim_cursor(&mut self.vim);
            self.synced_fold_version = editor_fold_version;
            return;
        }
        if self.vim.fold_state().version() == self.synced_fold_version
            && editor_fold_version == self.synced_fold_version
        {
            return;
        }
        self.write_back_fold_closed_state(editor, &[]);
        self.vim.set_fold_state(editor.fold_state().clone());
        reclamp_vim_cursor(&mut self.vim);
        self.synced_fold_version = editor.fold_state().version();
    }

    /// Feeds one notation sequence (e.g. `"dw"`, `"ciwbye<Esc>"`,
    /// `"."` for dot-repeat) through the Vim engine and applies the
    /// result to `editor`. Returns the effects the sequence produced
    /// (`:w`, messages, …) for the shell to act on.
    pub fn feed(&mut self, editor: &mut Editor, notation: &str) -> Vec<VimEffect> {
        self.sync_from_editor(editor);
        let effects = self.vim.feed(notation);
        self.apply_to_editor(editor);
        effects
    }

    /// Like [`feed`](Self::feed), but sets the engine clock to
    /// `at_ms` first, so mapping timeouts (`timeoutlen`, e.g. the
    /// Insert-mode `jj` escape window) apply (#307). The shell
    /// passes its monotonic input timestamp.
    pub fn feed_at(&mut self, editor: &mut Editor, notation: &str, at_ms: u64) -> Vec<VimEffect> {
        self.sync_from_editor(editor);
        let effects = self.vim.feed_at(notation, at_ms);
        self.apply_to_editor(editor);
        effects
    }

    /// Advances the engine clock to `at_ms`, expiring a pending
    /// mapping whose `timeoutlen` elapsed (a lone buffered Insert
    /// `j` lands as text; an exact mapping fires), and applies any
    /// resulting text change to `editor` (#307). Returns the
    /// effects produced.
    pub fn poll_at(&mut self, editor: &mut Editor, at_ms: u64) -> Vec<VimEffect> {
        self.sync_from_editor(editor);
        let effects = self.vim.poll_at(at_ms);
        self.apply_to_editor(editor);
        effects
    }
}

/// Copies the Vim display options onto `editor` (see
/// [`VimBridge::sync_display_options`]): the gutter is present when
/// Places the Vim cursor at an externally supplied position,
/// honouring the mode's clamp (issue #600): Insert/Replace may
/// sit after the last character of a line (`set_cursor_exact`);
/// Normal/Visual clamp onto a character (`set_cursor`).
fn set_vim_cursor(vim: &mut VimState, pos: usize) {
    if matches!(vim.mode(), Mode::Insert | Mode::Replace) {
        vim.set_cursor_exact(pos);
    } else {
        vim.set_cursor(pos);
    }
}

/// Re-clamps `vim`'s own cursor in place, but only when it is
/// not already valid for its mode — a valid cursor (including
/// its goal column) is left untouched. Normal/Visual use the
/// CRLF-aware onto-a-character clamp (issue #639), so a cursor
/// on a `'\n'` or past the last content char steps back onto
/// that char, while the resting position of an empty CRLF line
/// (offset of its `'\r'`) stays. Insert/Replace clamp to the
/// buffer end and to their line's content end: there is no
/// insert position between a `'\r'` and its `'\n'`, so such a
/// cursor steps back before the `'\r'` instead of splitting
/// the pair on the next typed char.
fn reclamp_vim_cursor(vim: &mut VimState) {
    let cursor = vim.cursor();
    let clamped = if matches!(vim.mode(), Mode::Insert | Mode::Replace) {
        let text = vim.text();
        let pos = cursor.min(crate::text::char_len(text));
        pos.min(crate::text::line_end_char_content(text, pos))
    } else {
        crate::text::clamp_normal_cursor_str(vim.text(), cursor)
    };
    // Fold cursor invariant (issue #741 §3.4/§4.2): a hidden landing
    // (only Normal/Visual can hide the cursor) snaps to its fold header.
    let clamped = if matches!(vim.mode(), Mode::Insert | Mode::Replace) {
        clamped
    } else {
        vim.snap_hidden_cursor(clamped)
    };
    if clamped != cursor {
        set_vim_cursor(vim, clamped);
    }
}

/// `number` or `relativenumber` is set (Vim shows the number column
/// for either), and its numbering mode follows the two toggles.
fn sync_display_options(editor: &mut Editor, options: &crate::options::VimOptions) {
    editor.set_wrap_enabled(options.wrap);
    editor.set_show_gutter(options.number || options.relativenumber);
    editor.set_absolute_line_numbers(options.number);
    editor.set_relative_line_numbers(options.relativenumber);
}

/// Applies the Vim state's text and selections to `editor` (see
/// [`apply_vim_to_editor`]), returning whether the buffer text changed.
fn apply_vim_text_body(
    editor: &mut Editor,
    vim: &VimState,
    old_text: &str,
    new_text: &str,
) -> bool {
    if old_text == new_text {
        let _ = editor.handle(EditorCommand::SetSelections(selections_for(vim)));
        return false;
    }
    // Hunk-level diff (#741, slice 7): separated changes become separate
    // edits in one undo transaction, so fold remap and edit-opens-fold
    // see each changed span and folds between them keep their identity.
    let hunks = edit::diff_hunks(old_text, new_text);
    let edits: Vec<edit::Edit> = hunks
        .iter()
        .map(|hunk| {
            let old_range = editor.buffer().byte_to_char(hunk.old.start)
                ..editor.buffer().byte_to_char(hunk.old.end);
            edit::Edit::new(old_range, &new_text[hunk.new.clone()])
        })
        .collect();
    // One feed is one undo step: the hunks are replaced via
    // `apply_replace_hunks` (standalone), except single-char pure
    // insertions, which group like typed input so an insert-mode
    // burst fed key by key is still one Vim undo step. Selections
    // after come from the Vim state (visual segments or cursor).
    let groupable_typing =
        edits.len() == 1 && edits[0].range.is_empty() && edits[0].inserted_chars() == 1;
    match editor.apply_replace_hunks(&edits, selections_for(vim), groupable_typing) {
        Ok(outcome) => outcome.buffer_changed,
        // Unreachable: the hunks came from diffing this buffer.
        Err(_) => false,
    }
}

/// Keys of installed folds the just-applied edit opened: effectively
/// closed before the edit (in post-edit coordinates via the same hunk
/// remap the editor used) and carrying a manual-open override after.
/// Re-asserting these after the Vim snapshot write-back keeps
/// edit-opens-fold intact even when the post-edit hunk range alone no
/// longer intersects the hidden lines (e.g. joining a closed header
/// line with a hidden line).
fn edit_opened_fold_keys(
    before: &kestrel_editor::FoldState,
    after: &kestrel_editor::FoldState,
    old_text: &str,
    new_text: &str,
) -> Vec<FoldKey> {
    if before.ranges().is_empty() || after.manual().is_empty() {
        return Vec::new();
    }
    let mut mapped = before.clone();
    edit::remap_fold_text_change(&mut mapped, old_text, new_text);
    after
        .manual()
        .iter()
        .filter_map(|(&key, &closed)| {
            if closed {
                return None;
            }
            let fold = mapped.ranges().iter().find(|fold| fold.key == key)?;
            mapped.is_effective_closed(fold).then_some(key)
        })
        .collect()
}

/// Copies `base` and forces a manual-open override for each `force_open`
/// key still installed in `editor`.
fn manual_with_forced_opens(
    editor: &Editor,
    base: &std::collections::BTreeMap<FoldKey, bool>,
    force_open: &[FoldKey],
) -> std::collections::BTreeMap<FoldKey, bool> {
    let mut manual = base.clone();
    if force_open.is_empty() {
        return manual;
    }
    let installed = editor.fold_state().ranges();
    for key in force_open {
        if installed.iter().any(|fold| fold.key == *key) {
            manual.insert(*key, false);
        }
    }
    manual
}

/// Applies `vim`'s text + selections to `editor` as at most one undo
/// transaction (see [`VimBridge::sync_to_editor`]). Returns whether
/// the buffer text changed. Stateless counterpart of the bridge for
/// shells that drive a [`VimState`] themselves; without sync state
/// it always materializes the editor text to diff (the bridge's
/// version-tracked fast path is issue #410).
///
/// Always writes the Vim fold snapshot's closed state back into the
/// editor via `Editor::adopt_fold_closed_state` (unconditional, matching
/// this function's always-diff contract; issue #741, slice 7), while
/// preserving any fold the applied edit opened (edit-opens-fold).
pub fn apply_vim_to_editor(editor: &mut Editor, vim: &VimState) -> bool {
    sync_display_options(editor, vim.options());
    // Adopt an external cursor move before diffing, so a pure-motion
    // feed starts from where the shell left the caret. Text changes
    // made outside a bridge cannot be adopted here (they would need
    // a reseed); callers with divergence should use
    // `VimBridge::sync_from_editor` first.
    let old_text = editor.buffer().text();
    let new_text = vim.text();
    let before_folds = editor.fold_state().clone();
    let changed = apply_vim_text_body(editor, vim, &old_text, new_text);
    let opened = edit_opened_fold_keys(&before_folds, editor.fold_state(), &old_text, new_text);
    let fold = vim.fold_state();
    let manual = manual_with_forced_opens(editor, fold.manual(), &opened);
    editor.adopt_fold_closed_state(manual, fold.foldlevel(), fold.enabled());
    changed
}

/// The editor selection set for a Vim state: one selection per visual
/// segment, else a single cursor at the Vim cursor. The segment
/// containing the Vim cursor carries it as its head (the caret the
/// shell draws tracks the Vim cursor exactly); other segments run
/// anchor→head over their range.
fn selections_for(vim: &VimState) -> SelectionSet {
    let mut set = SelectionSet::default();
    let cursor = vim.cursor();
    let ranges = vim.visual_selections();
    if ranges.is_empty() {
        set.add(Selection::cursor(cursor));
        return set;
    }
    for range in &ranges {
        if range.start <= cursor && cursor <= range.end {
            // Containing segment: head is the Vim cursor; anchor is
            // the far end when the cursor sits at the start
            // (backwards selection), else the range start.
            let anchor = if cursor == range.start {
                range.end
            } else {
                range.start
            };
            set.add(Selection {
                anchor,
                head: cursor,
            });
        } else {
            set.add(Selection {
                anchor: range.start,
                head: range.end,
            });
        }
    }
    set
}

/// Common-prefix length in bytes, comparing 8 bytes at a time so
/// the scan runs at memory bandwidth instead of per-byte iterator
/// speed (#326 follow-up measurement: the scalar zip scan over a
/// mid-document edit cost ~200µs on a 10k-line file).
#[cfg(test)]
pub(crate) fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let x = u64::from_le_bytes(a[i..i + 8].try_into().expect("8-byte window"));
        let y = u64::from_le_bytes(b[i..i + 8].try_into().expect("8-byte window"));
        if x != y {
            // First differing byte: lowest nonzero byte of the XOR.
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
#[cfg(test)]
pub(crate) fn common_suffix_len(a: &[u8], b: &[u8]) -> usize {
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
            // Matching bytes from the top of the window are the
            // common suffix tail; the rest of the window differs.
            return k + ((x ^ y).leading_zeros() / 8) as usize;
        }
        k += 8;
    }
    while k < n && a[a.len() - 1 - k] == b[b.len() - 1 - k] {
        k += 1;
    }
    k
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;
    use kestrel_editor::{Buffer, EditorCommand, FoldAction, FoldKey};
    use kestrel_syntax::FoldRange;
    use tear_pbt::prelude::*;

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

    fn set_cursor_at_line(editor: &mut Editor, line: usize) {
        let pos = editor.buffer().line_start_char(line);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(pos));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
    }

    fn hidden_lines(fold_state: &kestrel_editor::FoldState) -> Vec<(usize, usize)> {
        fold_state
            .hidden_lines()
            .iter()
            .map(|range| (range.start, range.end))
            .collect()
    }

    fn assert_fold_snapshots_agree(editor: &Editor, bridge: &VimBridge) {
        assert_eq!(
            bridge.vim().fold_state().manual(),
            editor.fold_state().manual()
        );
        assert_eq!(
            bridge.vim().fold_state().foldlevel(),
            editor.fold_state().foldlevel()
        );
        assert_eq!(
            bridge.vim().fold_state().enabled(),
            editor.fold_state().enabled()
        );
        assert_eq!(bridge.vim().fold_state().ranges(), editor.fold_ranges());
        for (key, closed) in bridge.vim().fold_state().manual() {
            assert!(
                editor.fold_ranges().iter().any(|fold| fold.key == *key),
                "stale manual key {key:?} not installed in editor"
            );
            assert_eq!(editor.fold_state().manual().get(key), Some(closed));
        }
    }

    fn heads(editor: &Editor) -> Vec<usize> {
        editor
            .selections()
            .as_slice()
            .iter()
            .map(|s| s.head)
            .collect()
    }

    #[test]
    fn operator_feed_is_one_undo_step() {
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "world");
        assert_eq!(heads(&editor), vec![0]);
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 1);

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "hello world");
    }

    #[test]
    fn crlf_horizontal_motions_preserve_pairs() {
        // #639: `$` must land on the last content char, not the CR,
        // and `A` must not split the pair; the buffer round-trips
        // CRLF byte-for-byte outside the edited text.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "$");
        assert_eq!(heads(&editor), vec![1]);
        bridge.feed(&mut editor, "A!<Esc>");
        assert_eq!(editor.buffer().text(), "ab!\r\ncd\r\n");
        assert_eq!(heads(&editor), vec![2]);
    }

    #[test]
    fn crlf_operators_preserve_pairs() {
        // #639: `D`/`dw` delete content only (the CRLF survives),
        // `dd` deletes the whole line including its CRLF, and `x`
        // on an empty CRLF line is a no-op rather than eating CR.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "D");
        assert_eq!(editor.buffer().text(), "\r\ncd\r\n");

        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "\r\ncd\r\n");

        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "dd");
        assert_eq!(editor.buffer().text(), "cd\r\n");

        let mut editor = Editor::from_text("\r\nab\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "x");
        assert_eq!(editor.buffer().text(), "\r\nab\r\n");
    }

    #[test]
    fn dot_repeat_is_its_own_undo_step() {
        let mut editor = Editor::from_text("one two three");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "two three");
        bridge.feed(&mut editor, ".");
        assert_eq!(editor.buffer().text(), "three");
        // One undo reverts only the repeated change.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "two three");
    }

    #[test]
    fn subst_feed_is_one_undo_step() {
        let mut editor = Editor::from_text("totl totl");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, ":%s/totl/total/g<CR>");
        assert_eq!(editor.buffer().text(), "total total");
        editor.flush_undo_group();
        assert_eq!(editor.undo_tree().transaction_count(), 1);
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "totl totl");
    }

    #[test]
    fn insert_typing_key_by_key_groups_like_editor_typing() {
        let mut editor = Editor::from_text("ab");
        let mut bridge = VimBridge::new(&editor);
        // Cursor seeded at 0; `i` then typed chars then <Esc>.
        for key in ["i", "x", "y", "<Esc>"] {
            bridge.feed(&mut editor, key);
        }
        assert_eq!(editor.buffer().text(), "xyab");
        assert_eq!(bridge.mode(), Mode::Normal);
        // One undo reverts the whole insert burst.
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "ab");
    }

    #[test]
    fn motion_only_feed_records_no_transaction() {
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "w");
        assert_eq!(editor.buffer().text(), "hello world");
        assert_eq!(heads(&editor), vec![bridge.vim().cursor()]);
        assert!(!editor.can_undo());
    }

    #[test]
    fn visual_selections_map_to_editor_selections() {
        let mut editor = Editor::from_text("abcd");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "vll");
        assert_eq!(bridge.mode(), Mode::Visual);
        let sels = editor.selections().as_slice();
        assert_eq!(sels.len(), 1);
        // Head tracks the Vim cursor (char 2); anchor at the start.
        assert_eq!((sels[0].anchor, sels[0].head), (0, 2));
    }

    #[test]
    fn block_visual_maps_to_multiple_cursors() {
        let mut editor = Editor::from_text("aaaa\nbbbb\ncccc");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "<C-V>jl");
        assert_eq!(bridge.mode(), Mode::VisualBlock);
        // One segment per line: cursor line plus the line below.
        assert_eq!(
            editor.selections().len(),
            2,
            "{:?}",
            editor.selections().as_slice()
        );
        assert!(heads(&editor).contains(&bridge.vim().cursor()));
    }

    #[test]
    fn block_visual_delete_applies_and_undoes_as_one_step() {
        // Regression (#265): the editor holds one selection per block
        // segment here, and the delete feed must not panic the
        // editor's replace_range pairing.
        let mut editor = Editor::from_text("aaaa\nbbbb\ncccc");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "<C-V>jl");
        assert_eq!(editor.selections().len(), 2);
        bridge.feed(&mut editor, "d");
        assert_eq!(editor.buffer().text(), bridge.vim().text());
        assert_eq!(editor.buffer().text(), "aa\nbb\ncccc");
        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), "aaaa\nbbbb\ncccc");
        assert_eq!(editor.selections().len(), 2);
    }

    #[test]
    fn insert_ctrl_w_and_unconsumed_pass_through_bridge() {
        use crate::state::Key;

        // Issue #352: the insert word kill applies to the editor
        // through the bridge, and an unmapped Insert Ctrl key is
        // reported (effect + accessor) instead of swallowed.
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "A<C-w>");
        assert_eq!(editor.buffer().text(), "hello ");
        let fx = bridge.feed(&mut editor, "<C-x>");
        assert_eq!(bridge.last_unconsumed_key(), Some(Key::Ctrl('x')));
        assert!(
            fx.iter()
                .any(|e| matches!(e, VimEffect::UnconsumedKey(Key::Ctrl('x')))),
            "{fx:?}"
        );
        assert_eq!(editor.buffer().text(), "hello ");
        // Consumed keys clear the signal.
        bridge.feed(&mut editor, "!");
        assert_eq!(bridge.last_unconsumed_key(), None);
        assert_eq!(editor.buffer().text(), "hello !");
    }

    #[test]
    fn external_cursor_move_is_adopted() {
        let mut editor = Editor::from_text("one two three");
        let mut bridge = VimBridge::new(&editor);
        // Touch tap: editor cursor moves without the bridge knowing.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(8));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "one two ");
    }

    #[test]
    fn external_text_edit_reseeds_and_feed_still_works() {
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "world");
        // Non-Vim edit lands directly on the editor.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(5));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "world!");
        // The next feed reseeds from the diverged text and applies
        // cleanly on top of it.
        bridge.feed(&mut editor, "D");
        assert_eq!(editor.buffer().text(), "world");
    }

    #[test]
    fn reseed_to_same_version_buffer_reseeds_bridge() {
        // Regression (#565): a fresh Buffer restarts at version 0 —
        // the same version the pre-reseed editor had — so the
        // bridge's version-equality fast path must not skip the
        // reseed, or the next text-changing feed diffs the stale
        // Vim text over the external edit and destroys it.
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        assert_eq!(editor.buffer().version(), 0);
        assert!(editor.reseed(kestrel_editor::Buffer::from_text("brave new world")));
        assert_eq!(
            editor.buffer().version(),
            0,
            "fresh buffer restarts the version counter"
        );
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "new world");
        assert_eq!(bridge.vim().text(), "new world");
    }

    #[test]
    fn external_edit_while_inserting_keeps_insert_mode() {
        // Regression (#600): an external edit (IME commit, touch
        // insert) reseeds the bridge mid-insert; the mode must
        // survive or the next typed keys run as Normal commands.
        let mut editor = Editor::from_text("hello");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "iX");
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        bridge.feed(&mut editor, "y");
        assert_eq!(editor.buffer().text(), "X!yhello");
        assert_eq!(bridge.mode(), Mode::Insert);
    }

    #[test]
    fn tap_at_line_end_while_inserting_is_not_clamped_back() {
        // Regression (#600): a touch tap past the last char while
        // inserting must adopt exactly; the Normal-mode clamp
        // used to shift the insertion point one char left.
        let mut editor = Editor::from_text("ab\ncd");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "i");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(5));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        bridge.feed(&mut editor, "x");
        assert_eq!(editor.buffer().text(), "ab\ncdx");
    }

    #[test]
    fn vim_mut_cursor_divergence_survives_sync_from_editor() {
        // Regression (#600): a cursor moved through vim_mut()
        // (editor untouched) must not be clobbered back to the
        // editor's stale cursor by the next sync.
        let mut editor = Editor::from_text("one two three");
        let mut bridge = VimBridge::new(&editor);
        bridge.vim_mut().feed("w");
        bridge.sync_from_editor(&editor);
        assert_eq!(bridge.vim().cursor(), 4);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "one three");
    }

    #[test]
    fn from_vim_cursor_survives_first_feed_sync() {
        // Regression (#789): a VimState built ahead of the bridge
        // (cursor moved through it) owns the cursor until it
        // applies, exactly like a vim_mut() divergence (#600). The
        // from_vim MAX sentinels must not make the first sync adopt
        // the editor's stale cursor over the Vim state's.
        let mut editor = Editor::from_text("one two three");
        let mut vim = VimState::new("one two three");
        vim.feed("w");
        assert_eq!(vim.cursor(), 4);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "one three");
        // And the recorded baseline now tracks genuine external
        // moves: a touch tap still adopts on the next feed.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        bridge.feed(&mut editor, "dw");
        assert_eq!(editor.buffer().text(), "three");
    }

    #[test]
    fn from_vim_first_sync_reclamps_preserved_cursor() {
        // The preserved cursor is re-clamped on the first sync
        // (#789/#639): a shell-placed exact cursor on the '\n'
        // must step back onto the last content char, not delete
        // the '\r' of the CRLF pair on the first feed.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut vim = VimState::new("ab\r\ncd\r\n");
        vim.set_cursor_exact(3);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "x");
        assert_eq!(editor.buffer().text(), "a\r\ncd\r\n");

        // On the '\r' itself, '~' toggles the last content char.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut vim = VimState::new("ab\r\ncd\r\n");
        vim.set_cursor_exact(2);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "~");
        assert_eq!(editor.buffer().text(), "aB\r\ncd\r\n");

        // Insert between '\r' and '\n' steps back before the
        // pair instead of splitting it on the typed char.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut vim = VimState::new("ab\r\ncd\r\n");
        vim.feed("i");
        vim.set_cursor_exact(3);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "X");
        assert_eq!(editor.buffer().text(), "abX\r\ncd\r\n");

        // An out-of-range exact cursor clamps to the buffer end
        // (the virtual empty line after the trailing CRLF).
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut vim = VimState::new("ab\r\ncd\r\n");
        vim.set_cursor_exact(999);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "x");
        assert_eq!(editor.buffer().text(), "ab\r\ncd\r\n");
    }

    #[test]
    fn from_vim_first_sync_preserves_valid_cursor_and_goal() {
        // Valid preserved cursors are untouched by the re-clamp:
        // an empty CRLF line rests at its '\r' offset, and `$`'s
        // end-of-line goal still carries `j` to the next line's
        // last char on the first bridged feed.
        let mut editor = Editor::from_text("\r\nab\r\n");
        let mut vim = VimState::new("\r\nab\r\n");
        vim.set_cursor(0);
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "A!<Esc>");
        assert_eq!(editor.buffer().text(), "!\r\nab\r\n");

        let mut editor = Editor::from_text("ab\r\nabcd\r\n");
        let mut vim = VimState::new("ab\r\nabcd\r\n");
        vim.feed("$");
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "j");
        assert_eq!(editor.selections().as_slice()[0].head, 7);
    }

    #[test]
    fn interactive_set_toggle_survives_external_edit_reseed() {
        // Regression (#600): interactive :set writes only the
        // live options, so a reseed reapplying the stale config
        // used to revert the toggle.
        let mut editor = Editor::from_text("hello");
        let mut bridge = VimBridge::new(&editor);
        bridge.vim_mut().load_shipped_ideavimrc();
        assert!(bridge.vim().options().number);
        bridge.feed(&mut editor, ":set number!<CR>");
        assert!(!bridge.vim().options().number);
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        bridge.feed(&mut editor, "w");
        assert!(!bridge.vim().options().number);
    }

    #[test]
    fn feed_at_poll_at_honour_jj_timeout() {
        // #307: with the shipped config, a lone Insert `j` lands as
        // text once `timeoutlen` (500 ms) passes; a second `j`
        // inside the window still escapes.
        let mut editor = Editor::from_text("ab");
        let mut vim = VimState::new("ab");
        vim.load_shipped_ideavimrc();
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed_at(&mut editor, "i", 0);
        bridge.feed_at(&mut editor, "j", 0);
        assert_eq!(editor.buffer().text(), "ab", "first j buffered");
        bridge.poll_at(&mut editor, 300);
        assert_eq!(editor.buffer().text(), "ab", "still within timeoutlen");
        bridge.feed_at(&mut editor, "j", 300);
        assert_eq!(bridge.mode(), Mode::Normal, "jj inside window escapes");
        assert_eq!(editor.buffer().text(), "ab");

        let mut editor = Editor::from_text("ab");
        let mut vim = VimState::new("ab");
        vim.load_shipped_ideavimrc();
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed_at(&mut editor, "i", 0);
        bridge.feed_at(&mut editor, "j", 0);
        bridge.poll_at(&mut editor, 600);
        assert_eq!(editor.buffer().text(), "jab", "lone j landed after expiry");
        assert_eq!(bridge.mode(), Mode::Insert);
    }

    #[test]
    fn external_edit_reseed_preserves_applied_config() {
        // #305: a touch/IME edit while Vim is on reseeds the engine
        // snapshot, but the ideavimrc config must survive — leader
        // mappings and smartcase options included.
        use crate::state::VimEffect;
        let mut editor = Editor::from_text("one two");
        let mut vim = VimState::new("one two");
        vim.load_shipped_ideavimrc();
        let mut bridge = VimBridge::from_vim(vim);
        let fx = bridge.feed(&mut editor, " ff");
        assert!(
            fx.iter()
                .any(|e| matches!(e, VimEffect::Command(id) if id == "finder.show")),
            "leader works before the external edit: {fx:?}"
        );
        // External edit (touch typing) diverges the texts.
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "!one two");
        let fx = bridge.feed(&mut editor, " ff");
        assert!(
            fx.iter()
                .any(|e| matches!(e, VimEffect::Command(id) if id == "finder.show")),
            "leader still works after reseed: {fx:?}"
        );
        // Smartcase from the shipped config survived too.
        bridge.feed(&mut editor, "/ONE<CR>");
        assert_eq!(bridge.vim().cursor(), 1, "\"/ONE\" matched \"one\"");
        assert!(bridge.vim().applied_config().is_some());
    }

    #[test]
    fn external_edit_reseed_preserves_filename_commentstring() {
        let mut editor = Editor::from_text("x = 1");
        let mut vim = VimState::new("x = 1");
        vim.load_shipped_ideavimrc();
        vim.set_filename("script.py");
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "gcc");
        assert_eq!(editor.buffer().text(), "# x = 1");
        // A divergent external edit forces a reseed on the next
        // feed; commentary must still use Python's `#` (the
        // filename-derived commentstring survived).
        editor
            .handle(EditorCommand::InsertText("q".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "q# x = 1");
        bridge.feed(&mut editor, "gcc");
        assert_eq!(editor.buffer().text(), "# q# x = 1");
    }

    #[test]
    fn external_edit_reseed_preserves_clipboard_backend() {
        // #350: an installed pasteboard backend is configuration,
        // not buffer history — a reseed must keep routing yanks to
        // it (and unnamed reads must keep preferring it).
        use crate::register::{Clipboard, RegisterContent};
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Clone, Default)]
        struct SharedClipboard(Rc<RefCell<Option<String>>>);
        impl Clipboard for SharedClipboard {
            fn set_text(&mut self, content: &RegisterContent) {
                *self.0.borrow_mut() = Some(content.text.clone());
            }
            fn get_text(&self) -> Option<RegisterContent> {
                self.0
                    .borrow()
                    .as_ref()
                    .map(|t| RegisterContent::charwise(t.clone()))
            }
        }

        let shared = SharedClipboard::default();
        let mut editor = Editor::from_text("hello world");
        let mut vim = VimState::new("hello world");
        vim.load_shipped_ideavimrc();
        vim.registers_mut().set_clipboard(Box::new(shared.clone()));
        let mut bridge = VimBridge::from_vim(vim);
        bridge.feed(&mut editor, "yiw");
        assert_eq!(shared.0.borrow().as_deref(), Some("hello"));

        // External edit diverges the texts; the next feed reseeds.
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        assert_eq!(editor.buffer().text(), "!hello world");
        bridge.feed(&mut editor, "yiw");
        assert_eq!(
            shared.0.borrow().as_deref(),
            Some("hello"),
            "yank after reseed still reaches the installed backend"
        );

        // Unnamed reads prefer the backend after the reseed too:
        // seed new pasteboard text, put it (cursor at `!hello`).
        *shared.0.borrow_mut() = Some("seeded".to_string());
        bridge.feed(&mut editor, "p");
        assert!(
            editor.buffer().text().contains("seeded"),
            "{}",
            editor.buffer().text()
        );
    }

    #[test]
    fn apply_vim_to_editor_stateless() {
        let mut editor = Editor::from_text("hello world");
        let mut vim = VimState::new("hello world");
        vim.feed("dw");
        assert!(apply_vim_to_editor(&mut editor, &vim));
        assert_eq!(editor.buffer().text(), "world");
        // Idempotent once in sync.
        assert!(!apply_vim_to_editor(&mut editor, &vim));
    }

    #[test]
    fn text_version_bumps_only_when_text_changes() {
        // Issue #410 oracle: the bridge's unchanged-text fast path
        // is only sound if every mutation bumps the version and
        // non-mutations (motions, yanks, empty insert sessions)
        // do not.
        let mut vim = VimState::new("hello world");
        let v0 = vim.text_version();
        vim.feed("w");
        assert_eq!(vim.text_version(), v0, "motion must not bump");
        vim.feed("yiw");
        assert_eq!(vim.text_version(), v0, "yank must not bump");
        vim.feed("dw");
        let v1 = vim.text_version();
        assert_ne!(v1, v0, "delete word must bump");
        vim.feed("u");
        assert_ne!(vim.text_version(), v1, "undo must bump");
        assert_eq!(vim.text(), "hello world");
        let v2 = vim.text_version();
        vim.feed("i");
        vim.feed("<Esc>");
        assert_eq!(vim.text_version(), v2, "empty insert session");
        vim.replace_text("hello world", 0);
        assert_eq!(vim.text_version(), v2, "replace_text same text");
        vim.replace_text("changed", 0);
        assert_ne!(vim.text_version(), v2, "replace_text new text");
    }

    #[test]
    fn vim_mut_text_edit_applies_on_next_sync() {
        // #410 contract: a text change made directly through
        // vim_mut() bumps the version, so sync_to_editor takes
        // the diff path instead of the unchanged fast path; once
        // in sync the fast path reports no change.
        let mut editor = Editor::from_text("hello world");
        let mut bridge = VimBridge::new(&editor);
        bridge.vim_mut().feed("dw");
        assert!(bridge.sync_to_editor(&mut editor));
        assert_eq!(editor.buffer().text(), "world");
        assert!(!bridge.sync_to_editor(&mut editor));
        assert_eq!(editor.buffer().text(), "world");
    }

    #[test]
    fn multibyte_replace_char_applies_exactly() {
        // é/è share their lead byte (0xC3): the byte-diff prefix
        // must round down to the char boundary (#326).
        let mut editor = Editor::from_text("café");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(3));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "rè");
        assert_eq!(editor.buffer().text(), "cafè");
        assert_eq!(editor.buffer().text(), bridge.vim().text());
    }

    #[test]
    fn multibyte_feeds_keep_texts_equal() {
        let mut editor = Editor::from_text("héllo wörld café");
        let mut bridge = VimBridge::new(&editor);
        for keys in ["dw", "dw", "i", "é", "<Esc>", "A", "€", "<Esc>", "u", "u"] {
            bridge.feed(&mut editor, keys);
            assert_eq!(
                editor.buffer().text(),
                bridge.vim().text(),
                "after {keys:?}"
            );
        }
    }

    /// Arbitrary multibyte docs + notation sequences: after
    /// every feed the editor text equals the Vim text (the
    /// byte-diff in apply_vim_to_editor is exact, #326).
    #[test]
    fn feeds_keep_editor_and_vim_texts_equal() {
        property(
            gens::tuple((
                gens::vec(gens::u8_range(u8::MIN..=u8::MAX), 0..24).map(|bs| {
                    bs.iter()
                        .map(|b| ['a', 'b', 'é', '€', ' '][(*b % 5) as usize])
                        .collect::<String>()
                }),
                gens::vec(
                    gens::constant_from(vec![
                        "dw", "x", "w", "b", "i", "<Esc>", "A", "é", "u", "$", "0",
                    ]),
                    1..12,
                ),
            )),
            |_cx, (doc, keys): (String, Vec<&'static str>)| {
                let mut editor = Editor::from_text(&doc);
                let mut bridge = VimBridge::new(&editor);
                for k in &keys {
                    bridge.feed(&mut editor, k);
                    prop_assert_eq!(editor.buffer().text(), bridge.vim().text());
                }
            },
        )
        .runs(64)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn common_prefix_suffix_len_edges() {
        assert_eq!(common_prefix_len(b"", b""), 0);
        assert_eq!(common_prefix_len(b"abc", b"abd"), 2);
        assert_eq!(common_prefix_len(b"abcdefgh", b"abcdefgx"), 7);
        assert_eq!(common_prefix_len(b"abcdefghi", b"abcdefghi"), 9);
        assert_eq!(common_prefix_len(b"abcdefghij", b"abc"), 3);
        assert_eq!(common_suffix_len(b"", b"x"), 0);
        assert_eq!(common_suffix_len(b"abc", b"xbc"), 2);
        assert_eq!(common_suffix_len(b"abcdefgh", b"xbcdefgh"), 7);
        assert_eq!(common_suffix_len(b"abcdefgh", b"abcdefgh"), 8);
        assert_eq!(common_suffix_len(b"abcdefghij", b"hij"), 3);
        assert_eq!(common_suffix_len(b"hij", b"abcdefghij"), 3);
    }

    /// Runs `keys` through a bridge over `text` (cursor seeded at
    /// `cursor`) and returns (final buffer text, editor cursor).
    fn crlf_run(text: &str, keys: &str, cursor: usize) -> (String, usize) {
        let mut editor = Editor::from_text(text);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(cursor));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, keys);
        (
            editor.buffer().text().to_string(),
            editor.selections().as_slice()[0].head,
        )
    }

    #[test]
    fn crlf_end_of_line_motions_and_inserts_never_split_the_pair() {
        // Regression (#639): `$`/`A`/`a` used to land on/after the
        // `'\r'`, so `A!` produced "ab\r!\n". The CRLF pair is the
        // line ending: cursor lands on the last real char, inserts
        // land before the `'\r'`.
        let t = "ab\r\ncd\r\n";
        assert_eq!(crlf_run(t, "$", 0).1, 1, "$ lands on b");
        assert_eq!(crlf_run(t, "$ll", 0).1, 1, "l cannot cross onto \\r");
        assert_eq!(crlf_run(t, "lll", 0).1, 1);
        assert_eq!(crlf_run(t, "<End>", 0).1, 1);
        assert_eq!(crlf_run(t, "j$", 0).1, 5, "j$ lands on d");
        assert_eq!(crlf_run(t, "2$", 0).1, 5);
        assert_eq!(crlf_run(t, "A!<Esc>", 0).0, "ab!\r\ncd\r\n");
        assert_eq!(crlf_run(t, "$aX<Esc>", 0).0, "abX\r\ncd\r\n");
        assert_eq!(crlf_run(t, "$i!<Esc>", 0).0, "a!b\r\ncd\r\n");
        assert_eq!(crlf_run(t, "i<End>!<Esc>", 0).0, "ab!\r\ncd\r\n");
        assert_eq!(crlf_run(t, "oX<Esc>", 0).0, "ab\r\nX\r\ncd\r\n");
        assert_eq!(crlf_run(t, "OX<Esc>", 0).0, "X\r\nab\r\ncd\r\n");
    }

    #[test]
    fn crlf_operators_stop_before_the_cr() {
        // Regression (#639): charwise operators to/at EOL delete
        // real chars only; the `'\r'` survives as the (now empty)
        // line's ending. `dd` still eats the whole CRLF line.
        let t = "ab\r\ncd\r\n";
        assert_eq!(crlf_run(t, "$x", 0).0, "a\r\ncd\r\n");
        assert_eq!(crlf_run(t, "3lx", 0).0, "a\r\ncd\r\n");
        assert_eq!(crlf_run(t, "$D", 0).0, "a\r\ncd\r\n");
        assert_eq!(crlf_run(t, "D", 0).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "lD", 0).0, "a\r\ncd\r\n");
        assert_eq!(crlf_run(t, "d$", 0).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "c$X<Esc>", 0).0, "X\r\ncd\r\n");
        assert_eq!(crlf_run(t, "v$x", 0).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "v$d", 0).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "dw", 1).0, "a\r\ncd\r\n", "dw on last char");
        assert_eq!(crlf_run(t, "cwX<Esc>", 1).0, "aX\r\n");
        assert_eq!(crlf_run(t, "diw", 1).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "daw", 1).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "dd", 0).0, "cd\r\n", "dd eats the CRLF");
        assert_eq!(crlf_run(t, "$~", 0).0, "aB\r\ncd\r\n");
        assert_eq!(crlf_run(t, "$rX", 0).0, "aX\r\ncd\r\n");
        assert_eq!(crlf_run(t, "2rX", 0).0, "XX\r\ncd\r\n");
        // Overshooting counts still cover the real chars (#693 path).
        assert_eq!(crlf_run(t, "y2lx", 0).0, "b\r\ncd\r\n");
    }

    #[test]
    fn crlf_word_motions_skip_the_cr() {
        // Regression (#639): `w` used to land on the `'\r'` as its
        // own punctuation word; `e`/`b`/`ge` now skip it like any
        // line ending.
        let t = "ab\r\ncd\r\n";
        assert_eq!(crlf_run(t, "w", 0).1, 4, "w crosses to c");
        assert_eq!(crlf_run(t, "e", 0).1, 1);
        assert_eq!(crlf_run(t, "$e", 0).1, 5, "e from b reaches d, not \\r");
        assert_eq!(crlf_run(t, "Gge", 0).1, 5);
        assert_eq!(crlf_run(t, "dw", 0).0, "\r\ncd\r\n");
    }

    #[test]
    fn crlf_empty_content_line_behaves_like_empty_line() {
        // Regression (#639): a `"\r\n"` line has no content chars —
        // `$` parks at its start, inserts land before the `'\r'`,
        // charwise ops no-op, `o` opens a fresh CRLF line.
        let t = "\r\nab\r\n";
        assert_eq!(crlf_run(t, "$", 0).1, 0);
        assert_eq!(crlf_run(t, "A!<Esc>", 0).0, "!\r\nab\r\n");
        assert_eq!(crlf_run(t, "a!<Esc>", 0).0, "!\r\nab\r\n");
        assert_eq!(crlf_run(t, "x", 0).0, t);
        assert_eq!(crlf_run(t, "diw", 0).0, t);
        assert_eq!(crlf_run(t, "dd", 0).0, "ab\r\n");
        assert_eq!(crlf_run(t, "oX<Esc>", 0).0, "\r\nX\r\nab\r\n");
        // `w` stops on the empty line (its start), like LF.
        assert_eq!(crlf_run("ab\r\n\r\ncd\r\n", "w", 0).1, 4);
        assert_eq!(crlf_run("ab\r\n\r\ncd\r\n", "ww", 0).1, 6);
    }

    #[test]
    fn cr_at_eof_without_lf_stays_content() {
        // Regression (#639 boundary): only a `'\r'` immediately
        // before `'\n'` is ending, not content. A trailing `'\r'`
        // at EOF keeps the pre-fix (unix-ff) behaviour.
        assert_eq!(crlf_run("ab\r", "$", 0).1, 2);
        assert_eq!(crlf_run("ab\r", "A!<Esc>", 0).0, "ab\r!");
        assert_eq!(crlf_run("ab\r\ncd", "GA!<Esc>", 0).0, "ab\r\ncd!");
    }

    #[test]
    fn crlf_block_visual_to_eol_stops_before_cr() {
        // Regression (#639): blockwise `$` segments end at the
        // content end, so the `'\r'`s survive a block delete.
        let t = "ab\r\ncd\r\n";
        assert_eq!(crlf_run(t, "<C-v>$d", 0).0, "\r\ncd\r\n");
        assert_eq!(crlf_run(t, "<C-v>$jd", 0).0, "\r\n\r\n");
        assert_eq!(crlf_run(t, "<C-v>j$d", 0).0, "\r\n\r\n");
        // Plain column-0 block deletes just the first chars (LF parity).
        assert_eq!(crlf_run(t, "<C-v>jd", 0).0, "b\r\nd\r\n");
    }

    #[test]
    fn crlf_buffer_edits_at_eol_preserve_pairs() {
        // Regression (#639, from #766): the bridge feeds byte-exact
        // buffer text (CRLF preserved) into the Vim engine; EOL
        // edits must not split `'\r\n'` pairs, and `dd` on the last
        // line drops the dangling CRLF pair whole on save round-trip.
        let mut editor = Editor::from_text("ab\r\ncd\r\n");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "A!<Esc>");
        assert_eq!(editor.buffer().text(), "ab!\r\ncd\r\n");
        assert_eq!(editor.buffer().to_bytes(), b"ab!\r\ncd\r\n");
        bridge.feed(&mut editor, "jdd");
        assert_eq!(
            editor.buffer().text(),
            "ab!",
            "dd on the last line drops the dangling CRLF pair whole"
        );
        assert_eq!(editor.buffer().text(), bridge.vim().text());
    }

    #[test]
    fn bridge_over_dirty_editor_seeds_modified() {
        // Regression (#729): a bridge created over an editor that
        // is already dirty must know it — :q E37s instead of
        // quitting clean over unsaved changes.
        let mut editor = Editor::from_text("hello");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(5));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        assert!(editor.is_dirty());
        let mut bridge = VimBridge::new(&editor);
        assert!(bridge.vim().modified());
        let fx = bridge.feed(&mut editor, ":q<CR>");
        assert!(
            fx.iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E37"))),
            "{fx:?}"
        );
        assert!(!fx.iter().any(|e| matches!(e, VimEffect::Quit)), "{fx:?}");
    }

    #[test]
    fn external_edit_reseed_keeps_modified_q_e37() {
        // Regression (#729): a touch-style external edit reseeds
        // the bridge on the next feed; the fresh engine state
        // must inherit the editor's dirty flag, not reset clean.
        let mut editor = Editor::from_text("hello");
        let mut bridge = VimBridge::new(&editor);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(5));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("!".to_owned()))
            .unwrap();
        assert!(editor.is_dirty());
        assert!(!bridge.vim().modified(), "not yet synced");
        let fx = bridge.feed(&mut editor, ":q<CR>");
        assert!(bridge.vim().modified(), "reseed must carry dirty");
        assert!(
            fx.iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E37"))),
            "{fx:?}"
        );
        assert!(!fx.iter().any(|e| matches!(e, VimEffect::Quit)), "{fx:?}");
    }

    #[test]
    fn sync_modified_from_editor_clears_after_save() {
        // Regression (#729): after the shell saves outside the
        // bridge (mark_saved), the status/:q flag must follow
        // the editor fingerprint, not stay latched dirty.
        let mut editor = Editor::from_text("hello");
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "A!<Esc>");
        assert!(bridge.vim().modified());
        editor.mark_saved();
        bridge.sync_modified_from_editor(&editor);
        assert!(!bridge.vim().modified());
        let fx = bridge.feed(&mut editor, ":q<CR>");
        assert!(fx.iter().any(|e| matches!(e, VimEffect::Quit)), "{fx:?}");
    }

    #[test]
    fn feed_zc_hides_rows_and_zo_restores_through_bridge() {
        let text = "fn demo() {\n  let a = 1;\n  let b = 2;\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 3)]);
        set_cursor_at_line(&mut editor, 1);
        let key = editor.fold_ranges()[0].key;
        let mut bridge = VimBridge::new(&editor);
        let version = editor.buffer().version();
        assert_fold_snapshots_agree(&editor, &bridge);
        assert!(editor.fold_state().hidden_lines().is_empty());

        bridge.feed(&mut editor, "zc");
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key), Some(&true));
        assert_fold_snapshots_agree(&editor, &bridge);
        assert_eq!(
            editor.buffer().version(),
            version,
            "fold-only feed must not touch the buffer"
        );
        assert_eq!(bridge.synced_version, version);

        bridge.feed(&mut editor, "zo");
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));
        assert_fold_snapshots_agree(&editor, &bridge);
        assert_eq!(editor.buffer().version(), version);
    }

    #[test]
    fn separated_substitute_edits_preserve_fold_between_in_one_undo_step() {
        let text = "foo one\nfn x() {\n  body\n}\nfoo two\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 1, 3)]);
        set_cursor_at_line(&mut editor, 1);
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "zc");
        assert_eq!(hidden_lines(editor.fold_state()), vec![(2, 4)]);
        let key_before = editor.fold_ranges()[0].key;
        let delta = "longreplace".len() - "foo".len();

        bridge.feed(&mut editor, "gg");
        bridge.feed(&mut editor, ":%s/foo/longreplace/g<CR>");
        assert_eq!(
            editor.buffer().text(),
            "longreplace one\nfn x() {\n  body\n}\nlongreplace two\n"
        );
        assert_eq!(editor.buffer().text(), bridge.vim().text());
        let key_after = FoldKey {
            start_byte: key_before.start_byte + delta,
            end_byte: key_before.end_byte + delta,
        };
        assert_eq!(editor.fold_ranges().len(), 1);
        assert_eq!(editor.fold_ranges()[0].key, key_after);
        assert_eq!(
            (
                editor.fold_ranges()[0].start_row,
                editor.fold_ranges()[0].end_row
            ),
            (1, 3)
        );
        assert_eq!(hidden_lines(editor.fold_state()), vec![(2, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key_after), Some(&true));
        assert_fold_snapshots_agree(&editor, &bridge);

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().text(), text);
        assert_eq!(editor.fold_ranges()[0].key, key_before);
        assert_eq!(hidden_lines(editor.fold_state()), vec![(2, 4)]);
        assert_eq!(editor.fold_state().manual().get(&key_before), Some(&true));
    }

    #[test]
    fn snapshot_and_editor_manual_keys_agree_after_edits_and_folds() {
        let text = "head\nfoo a\nfn x() {\n  body\n}\nfoo b\ntail\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 2, 4)]);
        set_cursor_at_line(&mut editor, 3);
        let mut bridge = VimBridge::new(&editor);
        for keys in [
            "zc",
            "gg",
            "iX<Esc>",
            "A!<Esc>",
            ":%s/foo/long/g<CR>",
            "u",
            "zo",
            "za",
        ] {
            bridge.feed(&mut editor, keys);
            assert_eq!(
                editor.buffer().text(),
                bridge.vim().text(),
                "text diverged after {keys:?}"
            );
            assert_fold_snapshots_agree(&editor, &bridge);
        }
    }

    #[test]
    fn bridge_edit_of_hidden_line_opens_fold_and_syncs_snapshot() {
        let text = "fn x() {\n  body\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 2)]);
        set_cursor_at_line(&mut editor, 0);
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "zc");
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 3)]);

        bridge.feed(&mut editor, ":2s/body/BODY/<CR>");
        assert_eq!(editor.buffer().text(), "fn x() {\n  BODY\n}\nafter\n");
        assert!(
            editor.fold_state().hidden_lines().is_empty(),
            "editing a hidden line must open the fold even after write-back"
        );
        let key = editor.fold_ranges()[0].key;
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));
        assert_fold_snapshots_agree(&editor, &bridge);
    }

    #[test]
    fn edit_that_merges_hidden_line_into_header_stays_open_after_write_back() {
        // Joining a closed fold's header line with its first hidden line
        // touches hidden text; the post-edit hunk lies on the new header,
        // so re-asserting edit-opens-fold only from the post-edit range
        // would miss it and let the Vim snapshot re-close the fold.
        let text = "fn x() {\n  body\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 2)]);
        set_cursor_at_line(&mut editor, 0);
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, "zc");
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 3)]);

        bridge.feed(&mut editor, "J");
        assert_eq!(editor.buffer().text(), "fn x() { body\n}\nafter\n");
        assert!(
            editor.fold_state().hidden_lines().is_empty(),
            "edit touching a hidden line must leave the fold open"
        );
        let key = editor.fold_ranges()[0].key;
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));
        assert_fold_snapshots_agree(&editor, &bridge);
    }

    #[test]
    fn stateless_edit_merging_hidden_line_into_header_stays_open() {
        let text = "fn x() {\n  body\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 2)]);
        set_cursor_at_line(&mut editor, 0);
        editor.apply_fold_action(FoldAction::Close, 0, None);
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 3)]);
        let mut vim = VimState::new(text);
        vim.set_fold_state(editor.fold_state().clone());
        vim.set_cursor(0);
        vim.feed("J");
        assert!(apply_vim_to_editor(&mut editor, &vim));
        assert_eq!(editor.buffer().text(), "fn x() { body\n}\nafter\n");
        assert!(
            editor.fold_state().hidden_lines().is_empty(),
            "stateless apply must preserve edit-opens-fold after write-back"
        );
        let key = editor.fold_ranges()[0].key;
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));
    }

    #[test]
    fn sync_from_editor_apply_to_editor_round_trip_external_edit_and_reseed() {
        let text = "a\nfn x() {\n  body\n}\nz\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 1, 3)]);
        let mut bridge = VimBridge::new(&editor);
        let key = editor.fold_ranges()[0].key;

        // External editor fold change: sync_from_editor's fold-only fast path.
        editor.apply_fold_action(FoldAction::Close, 2, None);
        set_cursor_at_line(&mut editor, 1);
        let version = editor.buffer().version();
        bridge.sync_from_editor(&editor);
        assert_eq!(editor.buffer().version(), version);
        assert_eq!(editor.fold_state().manual().get(&key), Some(&true));
        assert_fold_snapshots_agree(&editor, &bridge);

        // Vim-side fold change: sync_to_editor writes it back.
        bridge.vim_mut().feed("zo");
        assert!(!bridge.sync_to_editor(&mut editor));
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual().get(&key), Some(&false));
        assert_fold_snapshots_agree(&editor, &bridge);

        // External text edit remaps editor anchors; the next sync reseeds
        // the Vim engine with the remapped editor snapshot.
        bridge.feed(&mut editor, "zc");
        assert_eq!(hidden_lines(editor.fold_state()), vec![(2, 4)]);
        let after = editor.selections().clone();
        editor
            .apply_replace_range(0..0, "// hi\n", after, false)
            .unwrap();
        assert_eq!(editor.buffer().text(), format!("// hi\n{text}"));
        let shifted = FoldKey {
            start_byte: key.start_byte + "// hi\n".len(),
            end_byte: key.end_byte + "// hi\n".len(),
        };
        assert_eq!(editor.fold_ranges()[0].key, shifted);
        assert_eq!(editor.fold_state().manual().get(&shifted), Some(&true));
        bridge.sync_from_editor(&editor);
        assert_eq!(bridge.vim().text(), editor.buffer().text());
        assert_eq!(hidden_lines(bridge.vim().fold_state()), vec![(3, 5)]);
        assert_fold_snapshots_agree(&editor, &bridge);

        // External reseed clears folds; the slow VimState::new path
        // installs the cleared editor snapshot.
        editor.reseed(Buffer::from_text("brand\nnew\ntext\n"));
        bridge.sync_from_editor(&editor);
        assert_eq!(bridge.vim().text(), "brand\nnew\ntext\n");
        assert!(editor.fold_ranges().is_empty());
        assert!(bridge.vim().fold_state().ranges().is_empty());
        assert!(bridge.vim().fold_state().manual().is_empty());
        assert!(bridge.vim().fold_state().hidden_lines().is_empty());
        bridge.feed(&mut editor, "j");
        assert_eq!(editor.buffer().text(), bridge.vim().text());
        assert_fold_snapshots_agree(&editor, &bridge);
    }

    #[test]
    fn fold_only_fast_path_adopts_external_fold_without_buffer_version_bump() {
        let text = "fn x() {\n  body one\n  body two\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 3)]);
        set_cursor_at_line(&mut editor, 0);
        let mut bridge = VimBridge::new(&editor);
        let version = editor.buffer().version();
        editor.apply_fold_action(FoldAction::Close, 2, None);
        assert_eq!(editor.buffer().version(), version);
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 4)]);
        bridge.sync_from_editor(&editor);
        assert_eq!(bridge.synced_version, version);
        assert_eq!(hidden_lines(bridge.vim().fold_state()), vec![(1, 4)]);
        assert_fold_snapshots_agree(&editor, &bridge);
        bridge.feed(&mut editor, "j");
        assert_eq!(editor.buffer().version(), version);
        assert_eq!(bridge.vim().cursor(), editor.buffer().line_start_char(4));
        assert_eq!(
            editor.selections().as_slice()[0].head,
            editor.buffer().line_start_char(4)
        );
    }

    #[test]
    fn foldlevel_option_closes_fold_and_snaps_vim_cursor_before_next_feed() {
        let text = "fn x() {\n  body\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 2)]);
        set_cursor_at_line(&mut editor, 1);
        let mut bridge = VimBridge::new(&editor);
        bridge.feed(&mut editor, ":set foldlevel=0<CR>");
        assert_eq!(editor.fold_state().foldlevel(), 0);
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 3)]);
        assert_eq!(
            editor.selections().as_slice()[0].head,
            editor.buffer().line_start_char(0)
        );
        assert_eq!(bridge.vim().cursor(), editor.buffer().line_start_char(0));
        assert_fold_snapshots_agree(&editor, &bridge);

        // The next visible-line motion starts from the snapped header and
        // jumps over the now-closed fold.
        bridge.feed(&mut editor, "j");
        let after_line = editor.buffer().line_start_char(3);
        assert_eq!(bridge.vim().cursor(), after_line);
        assert_eq!(editor.selections().as_slice()[0].head, after_line);
    }

    #[test]
    fn stateless_apply_vim_to_editor_writes_fold_closed_state() {
        let text = "fn x() {\n  body\n}\nafter\n";
        let mut editor = Editor::from_text(text);
        editor.set_fold_ranges(&[fold_lines(text, 0, 2)]);
        let mut vim = VimState::new(text);
        vim.set_fold_state(editor.fold_state().clone());
        vim.set_cursor(editor.buffer().line_start_char(1));
        vim.feed("zc");
        assert!(!vim.fold_state().hidden_lines().is_empty());
        assert!(!apply_vim_to_editor(&mut editor, &vim));
        assert_eq!(hidden_lines(editor.fold_state()), vec![(1, 3)]);
        assert_eq!(editor.fold_state().manual(), vim.fold_state().manual());
        vim.feed("zo");
        assert!(!apply_vim_to_editor(&mut editor, &vim));
        assert!(editor.fold_state().hidden_lines().is_empty());
        assert_eq!(editor.fold_state().manual(), vim.fold_state().manual());
    }

    /// Issue #741 slice 7 (§4.2): after any feed touching text and
    /// folds, the Vim snapshot's manual keys are installed in the
    /// editor and carry the same closed state.
    #[test]
    fn feeds_keep_fold_snapshot_keys_in_lockstep() {
        property(
            gens::tuple((
                gens::vec(
                    gens::constant_from(vec!["foo", "bar", "fn x() {", "  body", "}", "zz"]),
                    5..9,
                ),
                gens::vec(
                    gens::constant_from(vec![
                        "zc",
                        "zo",
                        "za",
                        "gg",
                        "j",
                        "x",
                        "dd",
                        "u",
                        "A!<Esc>",
                        ":%s/foo/bar/g<CR>",
                        "zz",
                    ]),
                    1..8,
                ),
            )),
            |_cx, (lines, keys): (Vec<&'static str>, Vec<&'static str>)| {
                let text = format!("{}\n", lines.join("\n"));
                let mut editor = Editor::from_text(&text);
                editor.set_fold_ranges(&[fold_lines(&text, 0, 2)]);
                let mut bridge = VimBridge::new(&editor);
                for keys in &keys {
                    bridge.feed(&mut editor, keys);
                    prop_assert_eq!(editor.buffer().text(), bridge.vim().text());
                    let vim_fs = bridge.vim().fold_state();
                    let ed_fs = editor.fold_state();
                    for (key, closed) in vim_fs.manual() {
                        prop_assert!(
                            ed_fs.ranges().iter().any(|fold| fold.key == *key),
                            "stale manual key {:?} after {:?}",
                            key,
                            keys
                        );
                        prop_assert_eq!(ed_fs.manual().get(key), Some(closed));
                    }
                    prop_assert_eq!(vim_fs.manual(), ed_fs.manual());
                }
            },
        )
        .runs(32)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn mode_codes_are_stable() {
        assert_eq!(Mode::Normal.as_i32(), 0);
        assert_eq!(Mode::Insert.as_i32(), 1);
        assert_eq!(Mode::Visual.as_i32(), 2);
        assert_eq!(Mode::VisualLine.as_i32(), 3);
        assert_eq!(Mode::VisualBlock.as_i32(), 4);
        assert_eq!(Mode::Select.as_i32(), 5);
        assert_eq!(Mode::SelectLine.as_i32(), 6);
        assert_eq!(Mode::SelectBlock.as_i32(), 7);
        assert_eq!(Mode::Replace.as_i32(), 8);
        for mode in Mode::ALL {
            assert_eq!(Mode::from_i32(mode.as_i32()), Some(mode));
        }
        assert_eq!(Mode::from_i32(-1), None);
        assert_eq!(Mode::from_i32(9), None);
    }
}
