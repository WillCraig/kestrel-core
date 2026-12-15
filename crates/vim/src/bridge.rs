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
//!   config, filename/commentstring and indent/view settings are
//!   carried over, issue #305). While Vim mode is on,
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

use kestrel_editor::{Editor, EditorCommand, Selection, SelectionSet};

use crate::state::{VimEffect, VimState};
use crate::Mode;

/// Stateful translation between one [`Editor`] and one [`VimState`].
///
/// Construct with [`VimBridge::new`] from the editor's current text
/// and primary cursor, then drive every Vim key sequence through
/// [`feed`](Self::feed) with the same editor handle.
pub struct VimBridge {
    vim: VimState,
}

impl VimBridge {
    /// Seeds the bridge from `editor`'s current text and primary
    /// cursor (an editor with no selections seeds cursor 0).
    pub fn new(editor: &Editor) -> Self {
        let head = editor.selections().as_slice().first().map_or(0, |s| s.head);
        let mut vim = VimState::new(&editor.buffer().text());
        vim.set_cursor(head);
        Self { vim }
    }

    /// Wraps an existing [`VimState`] (e.g. one the shell has already
    /// configured with options/mappings). The next feed or
    /// [`sync_to_editor`](Self::sync_to_editor) applies its text to
    /// the editor being driven.
    pub fn from_vim(vim: VimState) -> Self {
        Self { vim }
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

    /// Reconciles external editor changes into the Vim state.
    ///
    /// Same text: only the primary cursor is adopted (touch taps,
    /// IME caret moves). Different text: the Vim state is reseeded
    /// from the editor text + primary cursor — the previous
    /// registers/search/dot-repeat history is discarded, because the
    /// engine's snapshot history no longer describes the buffer.
    /// The applied ideavimrc config (mappings/options), filename,
    /// commentstring, shiftwidth, page lines, wrap width and sneak
    /// gate carry over (#305): they are configuration, not buffer
    /// history, so an external edit must not silently revert the
    /// editor to Vim defaults.
    pub fn sync_from_editor(&mut self, editor: &Editor) {
        let head = editor.selections().as_slice().first().map_or(0, |s| s.head);
        if editor.buffer().text() == self.vim.text() {
            // Adopt only an *external* move: when some editor
            // selection carries the Vim cursor (the bridge-installed
            // containing segment, including one segment of a block
            // selection), leave the Vim state untouched so
            // goal-column/motion state survives key-by-key feeds.
            let in_sync = editor
                .selections()
                .as_slice()
                .iter()
                .any(|s| s.head == self.vim.cursor());
            if !in_sync {
                self.vim.set_cursor(head);
            }
        } else {
            let old = &self.vim;
            let mut vim = VimState::new(&editor.buffer().text());
            if let Some(config) = old.applied_config() {
                vim.apply_config(config.clone());
            }
            if let Some(name) = old.filename() {
                vim.set_filename(name);
            }
            if old.commentstring_is_explicit() {
                vim.set_commentstring(old.commentstring());
            }
            vim.set_shiftwidth(old.shiftwidth());
            vim.set_page_lines(old.page_lines());
            vim.set_wrap_width(old.wrap_width());
            vim.set_sneak(old.sneak_enabled());
            vim.set_cursor(head);
            self.vim = vim;
        }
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
        apply_vim_to_editor(editor, &self.vim)
    }

    /// Feeds one notation sequence (e.g. `"dw"`, `"ciwbye<Esc>"`,
    /// `"."` for dot-repeat) through the Vim engine and applies the
    /// result to `editor`. Returns the effects the sequence produced
    /// (`:w`, messages, …) for the shell to act on.
    pub fn feed(&mut self, editor: &mut Editor, notation: &str) -> Vec<VimEffect> {
        self.sync_from_editor(editor);
        let effects = self.vim.feed(notation);
        apply_vim_to_editor(editor, &self.vim);
        effects
    }

    /// Like [`feed`](Self::feed), but sets the engine clock to
    /// `at_ms` first, so mapping timeouts (`timeoutlen`, e.g. the
    /// Insert-mode `jj` escape window) apply (#307). The shell
    /// passes its monotonic input timestamp.
    pub fn feed_at(&mut self, editor: &mut Editor, notation: &str, at_ms: u64) -> Vec<VimEffect> {
        self.sync_from_editor(editor);
        let effects = self.vim.feed_at(notation, at_ms);
        apply_vim_to_editor(editor, &self.vim);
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
        apply_vim_to_editor(editor, &self.vim);
        effects
    }
}

/// Applies `vim`'s text + selections to `editor` as at most one undo
/// transaction (see [`VimBridge::sync_to_editor`]). Returns whether
/// the buffer text changed. Stateless counterpart of the bridge for
/// shells that drive a [`VimState`] themselves.
pub fn apply_vim_to_editor(editor: &mut Editor, vim: &VimState) -> bool {
    // Adopt an external cursor move before diffing, so a pure-motion
    // feed starts from where the shell left the caret. Text changes
    // made outside a bridge cannot be adopted here (they would need
    // a reseed); callers with divergence should use
    // `VimBridge::sync_from_editor` first.
    let old_text = editor.buffer().text();
    if old_text == vim.text() {
        let _ = editor.handle(EditorCommand::SetSelections(selections_for(vim)));
        return false;
    }
    let old_chars: Vec<char> = old_text.chars().collect();
    let new_chars: Vec<char> = vim.text().chars().collect();
    let prefix = common_prefix_len(&old_chars, &new_chars);
    let suffix = common_suffix_len(&old_chars[prefix..], &new_chars[prefix..]);
    let old_range = prefix..old_chars.len() - suffix;
    let new_mid: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();
    // One feed is one undo step: the diff is replaced via
    // `apply_replace_range` (standalone), except single-char pure
    // insertions, which group like typed input so an insert-mode
    // burst fed key by key is still one Vim undo step. Selections
    // after come from the Vim state (visual segments or cursor).
    let groupable_typing = old_range.is_empty() && new_mid.chars().count() == 1;
    match editor.apply_replace_range(old_range, &new_mid, selections_for(vim), groupable_typing) {
        Ok(outcome) => outcome.buffer_changed,
        // Unreachable: the range came from diffing this buffer.
        Err(_) => false,
    }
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

fn common_prefix_len(a: &[char], b: &[char]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn common_suffix_len(a: &[char], b: &[char]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;
    use kestrel_editor::EditorCommand;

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
