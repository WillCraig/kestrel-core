//! The Vim key-sequence engine: feeds keys through counts, operators,
//! motions, text objects, registers, visual modes, insert sessions,
//! dot-repeat and `q`/`@` macros over a [`kestrel_buffer::Buffer`].
//!
//! This is the layer issue #51 owns on top of the pure [`crate::motion`]
//! and [`crate::operator`] functions. It owns one buffer, one cursor
//! (a char offset) and the cross-invocation state Vim keeps:
//! goal column + last find (in [`MotionContext`]), the register file
//! ([`Registers`]), the last change for `.`, macro recordings, and a
//! small undo/redo stack of replacement edits.
//!
//! Semantics follow Vim 9.1 as probed against a real binary (see the
//! replay tests and the conformance corpus in `tests/vim-corpus`,
//! whose #51 cases replay live through this type). Notable rules:
//!
//! * Counts before and after an operator multiply (`2d3w` = 6 words);
//!   a count typed before `.` replaces the recorded change's count.
//! * Insert sessions (plain `i` entries and `c` changes alike) are
//!   dot-repeatable and undo as one unit; `<Esc>` steps the cursor
//!   back one character, even when nothing was typed.
//! * With `autoindent` (default), `o`/`O`/`<CR>` copy the current
//!   line's indent and `cc` retains the deleted line's indent —
//!   Vim's behaviour with `autoindent` set, probed directly.
//! * Macros record raw keys per register (`q`/`@`/`@@`, counted
//!   replay stops at the first failing key). Macro text is kept in
//!   this type's map; mirroring it into the register file for
//!   `:registers` display is left to the ex-command layer (#52).
//!
//! Deliberately out of scope here (owned by later issues): search
//! (`/ ? n N * #` — #52), ex commands (#52), visual block (#52),
//! keymap/mapping layer incl. `jj` and leaders (#21), surround /
//! commentary / mini-ai / argtextobj (#98). Unrecognised keys beep
//! (return `true` from [`feed`](VimState::feed)) and change nothing.
//!
//! Undo note: units are this type's own replacement edits. The shell
//! may instead route edits through `kestrel-editor`'s transaction
//! undo tree; the (range, deleted, inserted, cursor) tuples recorded
//! here are exactly what that wiring needs.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::state::VimState;
//!
//! let mut vim = VimState::new("hello world", 0);
//! vim.feed_str("dw");
//! assert_eq!(vim.text(), "world");
//! vim.feed_str("u");
//! assert_eq!(vim.text(), "hello world");
//! ```

use std::collections::HashMap;
use std::num::NonZeroUsize;

use kestrel_buffer::Buffer;

use crate::motion::{apply_motion, GoalColumn, Motion, MotionContext, MotionSpec};
use crate::operator::{
    apply_operator, linewise_range, motion_range, text_object_range, Operator, OperatorOutcome,
    RangeKind, RangeSource, TextObject, TextObjectSpec, TextRange,
};
use crate::register::{RegisterKind, Registers};
use crate::Mode;

/// One key fed to [`VimState::feed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A printable character (in Insert mode: inserted literally).
    Char(char),
    /// `<Esc>`.
    Escape,
    /// `<CR>` / Enter.
    Enter,
    /// `<BS>` / Backspace.
    Backspace,
    /// `<Tab>`.
    Tab,
    /// A Ctrl-modified letter (`<C-r>` is `Control('r')`).
    Control(char),
}

impl Key {
    /// Parses a replay string into keys: literal characters plus the
    /// tokens `<Esc>`, `<CR>`, `<BS>`, `<Tab>`, `<Space>` and `<C-x>`.
    /// Used by tests and the corpus harness; unrecognised `<…>` forms
    /// are fed as their literal characters.
    ///
    /// ```
    /// use kestrel_vim::state::Key;
    ///
    /// assert_eq!(Key::parse("dw<Esc>"), vec![Key::Char('d'), Key::Char('w'), Key::Escape]);
    /// assert_eq!(Key::parse("<C-r>"), vec![Key::Control('r')]);
    /// ```
    pub fn parse(s: &str) -> Vec<Key> {
        let mut out = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '<' {
                let mut tok = String::new();
                let mut closed = false;
                for c2 in chars.by_ref() {
                    if c2 == '>' {
                        closed = true;
                        break;
                    }
                    tok.push(c2);
                }
                if closed {
                    match tok.as_str() {
                        "Esc" => out.push(Key::Escape),
                        "CR" => out.push(Key::Enter),
                        "BS" => out.push(Key::Backspace),
                        "Tab" => out.push(Key::Tab),
                        "Space" => out.push(Key::Char(' ')),
                        _ => {
                            let mut it = tok.chars();
                            match (it.next(), it.next(), it.next()) {
                                (Some('C'), Some('-'), Some(k)) if it.next().is_none() => {
                                    out.push(Key::Control(k));
                                }
                                _ => {
                                    out.push(Key::Char('<'));
                                    out.extend(tok.chars().map(Key::Char));
                                    out.push(Key::Char('>'));
                                }
                            }
                        }
                    }
                    continue;
                }
                out.push(Key::Char('<'));
                out.extend(tok.chars().map(Key::Char));
                continue;
            }
            out.push(Key::Char(c));
        }
        out
    }
}

/// Engine options mirroring the Vim settings #51 depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VimOptions {
    /// One shift level for `>>`/`<<`/`=` and the indent `o` copies
    /// accounting. Defaults to four spaces (the conformance corpus
    /// assumption; Will's config does not set `shiftwidth`
    /// explicitly).
    pub indent_unit: String,
    /// Copy the current line's indent for `o`/`O`/`<CR>` and retain
    /// it under `cc` (Vim's `autoindent`). Default `true`.
    pub autoindent: bool,
    /// `clipboard=unnamedplus`: the unnamed register is the system
    /// clipboard. Default `true`, matching Will's config (#96).
    pub unnamedplus: bool,
}

impl Default for VimOptions {
    fn default() -> Self {
        Self {
            indent_unit: "    ".to_string(),
            autoindent: true,
            unnamedplus: true,
        }
    }
}

/// One primitive replacement inside an undo unit, in the coordinates
/// of the buffer state at the moment it was applied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SmallEdit {
    start: usize,
    end: usize,
    deleted: String,
    inserted: String,
}

/// One undoable step: the edits of one command (or one insert
/// session) plus the cursor before/after.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoUnit {
    edits: Vec<SmallEdit>,
    cursor_before: usize,
    cursor_after: usize,
}

/// The modal Vim engine over one buffer. See the module docs.
#[derive(Debug)]
pub struct VimState {
    buffer: Buffer,
    cursor: usize,
    mode: Mode,
    options: VimOptions,
    motion_ctx: MotionContext,
    registers: Registers,
    // pending command state
    count_pre: Option<usize>,
    count_post: Option<usize>,
    reg_prefix: Option<char>,
    register_await: bool,
    op: Option<Operator>,
    op_g_form: bool,
    g_prefix: bool,
    find_await: Option<(bool, bool)>, // (backward, till)
    textobj_await: Option<bool>,      // inner?
    replace_await: bool,
    rec_await: bool,
    macro_await: bool,
    // visual
    visual_anchor: Option<usize>,
    last_visual: Option<(usize, usize, bool)>, // (anchor, head, linewise)
    // dot-repeat capture
    cmd_keys: Vec<Key>,
    cmd_is_change: bool,
    last_change: Option<Vec<Key>>,
    replaying: bool,
    // macros
    recording: Option<char>,
    macro_buf: Vec<Key>,
    macros: HashMap<char, Vec<Key>>,
    last_macro: Option<char>,
    macro_depth: usize,
    // insert session + undo
    session_edits: Vec<SmallEdit>,
    session_cursor_before: usize,
    session_insert_start: usize,
    insert_repeat: usize,
    undo_stack: Vec<UndoUnit>,
    redo_stack: Vec<UndoUnit>,
}

impl VimState {
    /// Creates an engine over `text` with the cursor at char offset
    /// `cursor` (clamped onto a character, Normal-mode style) and
    /// default options ([`VimOptions::default`]).
    pub fn new(text: impl Into<String>, cursor: usize) -> Self {
        Self::with_options(text, cursor, VimOptions::default())
    }

    /// Creates an engine with explicit options.
    pub fn with_options(text: impl Into<String>, cursor: usize, options: VimOptions) -> Self {
        let buffer = Buffer::from_text(&text.into());
        let cursor = clamp_normal_cursor(&buffer.text(), cursor);
        let line_start = line_start_of(&buffer.text(), cursor);
        let unnamedplus = options.unnamedplus;
        Self {
            buffer,
            cursor,
            mode: Mode::Normal,
            options,
            motion_ctx: MotionContext::new(GoalColumn::Column(cursor - line_start)),
            registers: Registers::new(unnamedplus),
            count_pre: None,
            count_post: None,
            reg_prefix: None,
            register_await: false,
            op: None,
            op_g_form: false,
            g_prefix: false,
            find_await: None,
            textobj_await: None,
            replace_await: false,
            rec_await: false,
            macro_await: false,
            visual_anchor: None,
            last_visual: None,
            cmd_keys: Vec::new(),
            cmd_is_change: false,
            last_change: None,
            replaying: false,
            recording: None,
            macro_buf: Vec::new(),
            macros: HashMap::new(),
            last_macro: None,
            macro_depth: 0,
            session_edits: Vec::new(),
            session_cursor_before: cursor,
            session_insert_start: cursor,
            insert_repeat: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// The current buffer text.
    pub fn text(&self) -> String {
        self.buffer.text()
    }

    /// The underlying buffer (shell read access).
    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// Cursor as a char offset. In Insert/Replace modes this is the
    /// caret position (0..=line end); in Normal/visual modes it sits
    /// on a character.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Current mode. A pending operator still reports
    /// [`Mode::Normal`], as in Vim's status line.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The operator waiting for its motion/text object, if any.
    pub fn pending_operator(&self) -> Option<Operator> {
        self.op
    }

    /// Visual anchor (fixed end) in char offsets, when in a visual
    /// mode.
    pub fn visual_anchor(&self) -> Option<usize> {
        self.visual_anchor
    }

    /// The register file (shell clipboard mirroring goes through
    /// [`Registers::sync_clipboard`]).
    pub fn registers(&self) -> &Registers {
        &self.registers
    }

    /// Mutable register access for the shell (clipboard sync,
    /// `"%` file name, macro display data).
    pub fn registers_mut(&mut self) -> &mut Registers {
        &mut self.registers
    }

    /// Whether `u` would do something.
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// Whether `<C-r>` would do something.
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Feeds one key. Returns `true` when the key beeped (invalid
    /// key, failed motion, empty register put, …) — text, cursor
    /// and registers are then unchanged by that key.
    pub fn feed(&mut self, key: Key) -> bool {
        if self.recording.is_some() {
            if key == Key::Char('q') && self.at_idle_normal() {
                let reg = self.recording.take().unwrap();
                let keys = std::mem::take(&mut self.macro_buf);
                let slot = reg.to_ascii_lowercase();
                self.macros.insert(slot, keys);
                return false;
            }
            self.macro_buf.push(key);
        }
        self.feed_inner(key)
    }

    /// Feeds a replay string (see [`Key::parse`]). Returns `true` if
    /// any key beeped (execution continues regardless).
    pub fn feed_str(&mut self, s: &str) -> bool {
        let mut beeped = false;
        for key in Key::parse(s) {
            beeped |= self.feed(key);
        }
        beeped
    }

    fn at_idle_normal(&self) -> bool {
        self.mode == Mode::Normal
            && self.op.is_none()
            && !self.g_prefix
            && !self.register_await
            && self.find_await.is_none()
            && self.textobj_await.is_none()
            && !self.replace_await
            && !self.rec_await
            && !self.macro_await
    }

    fn feed_inner(&mut self, key: Key) -> bool {
        if !self.replaying {
            self.cmd_keys.push(key);
        }
        match self.mode {
            Mode::Insert | Mode::Replace => self.feed_insert(key),
            _ => self.feed_normal_visual(key),
        }
    }

    // -----------------------------------------------------------------
    // Insert / Replace
    // -----------------------------------------------------------------

    fn feed_insert(&mut self, key: Key) -> bool {
        match key {
            Key::Escape => {
                self.finish_insert_session();
                false
            }
            Key::Enter => {
                let text = self.text();
                let indent = if self.options.autoindent {
                    leading_ws(&text, line_start_of(&text, self.cursor))
                } else {
                    String::new()
                };
                let insertion = format!("\n{indent}");
                let at = self.cursor;
                self.apply_edit(at..at, &insertion);
                self.cursor = at + insertion.chars().count();
                false
            }
            Key::Backspace => {
                if self.cursor == 0 {
                    return true;
                }
                let from = self.cursor - 1;
                self.apply_edit(from..self.cursor, "");
                self.cursor = from;
                false
            }
            Key::Tab => {
                let at = self.cursor;
                self.apply_edit(at..at, "\t");
                self.cursor = at + 1;
                false
            }
            Key::Char(c) => {
                if self.mode == Mode::Replace {
                    let text = self.text();
                    let le = line_end_of(&text, self.cursor);
                    if self.cursor < le {
                        let at = self.cursor;
                        self.apply_edit(at..at + 1, &c.to_string());
                    } else {
                        let at = self.cursor;
                        self.apply_edit(at..at, &c.to_string());
                    }
                    self.cursor += 1;
                } else {
                    let at = self.cursor;
                    self.apply_edit(at..at, &c.to_string());
                    self.cursor = at + 1;
                }
                false
            }
            Key::Control(_) => true,
        }
    }

    fn finish_insert_session(&mut self) {
        // Count-prefixed insert entries (3i foo) repeat the typed
        // text at the insertion point, as in Vim.
        if self.insert_repeat > 1 && self.cursor > self.session_insert_start {
            let text = self.text();
            let typed: String = text
                .chars()
                .skip(self.session_insert_start)
                .take(self.cursor - self.session_insert_start)
                .collect();
            if !typed.is_empty() {
                for _ in 1..self.insert_repeat {
                    let at = self.cursor;
                    self.apply_edit(at..at, &typed.clone());
                    self.cursor += typed.chars().count();
                }
            }
        }
        self.insert_repeat = 1;
        if !self.session_edits.is_empty() {
            let unit = UndoUnit {
                edits: std::mem::take(&mut self.session_edits),
                cursor_before: self.session_cursor_before,
                cursor_after: self.cursor,
            };
            self.undo_stack.push(unit);
            self.redo_stack.clear();
        } else {
            self.session_edits.clear();
        }
        // <Esc> steps back onto the previous character (clamped to
        // the line start), even when nothing was typed.
        let text = self.text();
        let ls = line_start_of(&text, self.cursor.min(text.chars().count()));
        if self.cursor > ls {
            self.cursor -= 1;
        }
        self.mode = Mode::Normal;
        self.finish_command(false);
    }

    // -----------------------------------------------------------------
    // Normal / Visual dispatch
    // -----------------------------------------------------------------

    fn feed_normal_visual(&mut self, key: Key) -> bool {
        // Awaiting-char states first.
        if self.rec_await {
            self.rec_await = false;
            return match key {
                Key::Char(c) if c.is_ascii_alphanumeric() => {
                    let slot = c.to_ascii_lowercase();
                    self.macro_buf = self.macros.get(&slot).cloned().unwrap_or_default();
                    self.recording = Some(c);
                    self.cmd_keys.clear();
                    self.clear_pending();
                    false
                }
                _ => {
                    self.cmd_keys.clear();
                    self.clear_pending();
                    true
                }
            };
        }
        if self.macro_await {
            self.macro_await = false;
            let count = self.total_count().unwrap_or(1);
            self.count_pre = None;
            return match key {
                Key::Char('@') => match self.last_macro {
                    Some(reg) => self.play_macro(reg, count),
                    None => true,
                },
                Key::Char(c) if c.is_ascii_alphanumeric() => self.play_macro(c, count),
                _ => true,
            };
        }
        if self.register_await {
            self.register_await = false;
            return match key {
                Key::Char(c) if is_register_name(c) => {
                    self.reg_prefix = Some(c);
                    false
                }
                _ => {
                    self.cmd_keys.clear();
                    self.cmd_is_change = false;
                    self.clear_pending();
                    true
                }
            };
        }
        if let Some((backward, till)) = self.find_await.take() {
            return match key {
                Key::Char(c) => {
                    let motion = match (backward, till) {
                        (false, false) => Motion::FindChar(c),
                        (true, false) => Motion::FindCharBackward(c),
                        (false, true) => Motion::TillChar(c),
                        (true, true) => Motion::TillCharBackward(c),
                    };
                    self.dispatch_motion(motion)
                }
                _ => {
                    self.cmd_keys.clear();
                    self.cmd_is_change = false;
                    self.clear_pending();
                    true
                }
            };
        }
        if self.replace_await {
            self.replace_await = false;
            return match key {
                Key::Char(c) => self.do_replace_char(c),
                _ => {
                    self.cmd_keys.clear();
                    self.clear_pending();
                    true
                }
            };
        }
        if let Some(inner) = self.textobj_await.take() {
            return match key {
                Key::Char(c) => match text_object_for(c) {
                    Some(object) => self.apply_text_object(object, inner),
                    None => {
                        self.cmd_keys.clear();
                        self.cmd_is_change = false;
                        self.clear_pending();
                        true
                    }
                },
                _ => {
                    self.cmd_keys.clear();
                    self.cmd_is_change = false;
                    self.clear_pending();
                    true
                }
            };
        }
        if self.g_prefix {
            self.g_prefix = false;
            return self.handle_g(key);
        }
        match key {
            Key::Escape => {
                self.cancel_to_normal();
                false
            }
            Key::Control('r') if self.mode == Mode::Normal && self.op.is_none() => {
                self.cmd_keys.clear();
                self.clear_pending();
                self.do_redo()
            }
            Key::Control(_) => {
                self.cmd_keys.clear();
                self.cmd_is_change = false;
                self.clear_pending();
                true
            }
            Key::Char(c) => self.dispatch_char(c),
            // Enter/Backspace/Tab have no Normal-mode meaning here.
            _ => true,
        }
    }

    fn dispatch_char(&mut self, c: char) -> bool {
        let visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);
        // Counts (0 is the LineStart motion unless a count is open).
        if c.is_ascii_digit() {
            let digit = c.to_digit(10).unwrap() as usize;
            if self.op.is_some() {
                if c == '0' && self.count_post.is_none() {
                    return self.dispatch_motion(Motion::LineStart);
                }
                self.count_post = Some(
                    self.count_post
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(digit),
                );
                return false;
            }
            if c == '0' && self.count_pre.is_none() {
                return self.dispatch_motion(Motion::LineStart);
            }
            self.count_pre = Some(
                self.count_pre
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit),
            );
            return false;
        }
        // Register prefix: only before an operator/command.
        if c == '"' {
            if self.op.is_some() || self.reg_prefix.is_some() {
                self.beep_cancel();
                return true;
            }
            self.register_await = true;
            return false;
        }
        // Macro record / play (Normal mode, no pending operator).
        if self.op.is_none() && !visual {
            if c == 'q' {
                self.rec_await = true;
                return false;
            }
            if c == '@' {
                self.macro_await = true;
                return false;
            }
        }
        // Doubled operators: dd, cc, yy, >>, <<, ==, guu, gUU, g~~.
        if let Some(op) = self.op {
            let doubler = if self.op_g_form {
                match op {
                    Operator::LowerCase => 'u',
                    Operator::UpperCase => 'U',
                    Operator::ToggleCase => '~',
                    _ => unreachable!("g-form op"),
                }
            } else {
                match op {
                    Operator::Delete => 'd',
                    Operator::Change => 'c',
                    Operator::Yank => 'y',
                    Operator::IndentRight => '>',
                    Operator::IndentLeft => '<',
                    Operator::Equal => '=',
                    _ => unreachable!("single-char op"),
                }
            };
            if c == doubler {
                let count = self.total_count().unwrap_or(1);
                let range = linewise_range(&self.text(), self.cursor, count);
                self.op = None;
                self.op_g_form = false;
                return self.apply_op_to_range(op, range, RangeSource::Doubled, false);
            }
        }
        // Operators.
        if !visual {
            if let Some(op) = Operator::from_key(c) {
                if self.op.is_some() {
                    self.beep_cancel();
                    return true;
                }
                self.op = Some(op);
                self.op_g_form = false;
                return false;
            }
        } else if let Some(op) = Operator::from_key(c) {
            return self.apply_visual_operator(op);
        }
        // g prefix.
        if c == 'g' {
            if self.op_g_form {
                self.beep_cancel();
                return true;
            }
            self.g_prefix = true;
            return false;
        }
        // Case operators in visual mode (g~/gu/gU/~).
        if visual {
            match c {
                '~' => return self.apply_visual_operator(Operator::ToggleCase),
                'u' => return self.apply_visual_operator(Operator::LowerCase),
                'U' => return self.apply_visual_operator(Operator::UpperCase),
                _ => {}
            }
        }
        // Text-object entry (operator-pending or visual).
        if (self.op.is_some() || visual) && (c == 'i' || c == 'a') {
            self.textobj_await = Some(c == 'i');
            return false;
        }
        // Find-family entry.
        match c {
            'f' => {
                self.find_await = Some((false, false));
                return false;
            }
            'F' => {
                self.find_await = Some((true, false));
                return false;
            }
            't' => {
                self.find_await = Some((false, true));
                return false;
            }
            'T' => {
                self.find_await = Some((true, true));
                return false;
            }
            _ => {}
        }
        if visual {
            return self.dispatch_visual_char(c);
        }
        if self.op.is_some() {
            // Remaining single-char motions go through dispatch_motion;
            // anything else beeps and cancels the operator.
            return match single_char_motion(c) {
                Some(motion) => self.dispatch_motion(motion),
                None => {
                    self.beep_cancel();
                    true
                }
            };
        }
        self.dispatch_normal_char(c)
    }

    fn dispatch_visual_char(&mut self, c: char) -> bool {
        match c {
            'v' => {
                match self.mode {
                    Mode::Visual => self.exit_visual(),
                    Mode::VisualLine => self.mode = Mode::Visual,
                    _ => unreachable!("visual dispatch"),
                }
                self.finish_command(false);
                false
            }
            'V' => {
                match self.mode {
                    Mode::VisualLine => self.exit_visual(),
                    _ => self.mode = Mode::VisualLine,
                }
                self.finish_command(false);
                false
            }
            'o' => {
                let anchor = self.visual_anchor.unwrap_or(self.cursor);
                self.visual_anchor = Some(self.cursor);
                self.cursor = anchor;
                self.finish_command(false);
                false
            }
            _ => match single_char_motion(c) {
                Some(motion) => self.dispatch_motion(motion),
                None => {
                    self.beep_cancel();
                    true
                }
            },
        }
    }

    fn dispatch_normal_char(&mut self, c: char) -> bool {
        match c {
            'v' => {
                self.start_visual(false);
                self.finish_command(false);
                false
            }
            'V' => {
                self.start_visual(true);
                self.finish_command(false);
                false
            }
            'i' => {
                self.begin_insert_entry(InsertEntry::BeforeCursor);
                false
            }
            'a' => {
                self.begin_insert_entry(InsertEntry::AfterCursor);
                false
            }
            'I' => {
                self.begin_insert_entry(InsertEntry::LineStart);
                false
            }
            'A' => {
                self.begin_insert_entry(InsertEntry::LineEnd);
                false
            }
            'o' => {
                self.begin_insert_entry(InsertEntry::OpenBelow);
                false
            }
            'O' => {
                self.begin_insert_entry(InsertEntry::OpenAbove);
                false
            }
            'R' => {
                self.start_session(self.cursor);
                self.insert_repeat = 1;
                self.cmd_is_change = true;
                self.mode = Mode::Replace;
                self.clear_pending();
                false
            }
            'x' => self.do_delete_chars(true),
            'X' => self.do_delete_chars(false),
            's' => self.do_substitute(),
            'S' => self.do_change_lines(),
            'p' => self.do_put(true, false),
            'P' => self.do_put(false, false),
            'u' => {
                self.cmd_keys.clear();
                self.clear_pending();
                self.do_undo()
            }
            '~' => self.do_tilde(),
            'J' => self.do_join(),
            'r' => {
                self.replace_await = true;
                false
            }
            '.' => self.do_dot(),
            _ => match single_char_motion(c) {
                Some(motion) => self.dispatch_motion(motion),
                None => {
                    self.beep_cancel();
                    true
                }
            },
        }
    }

    fn handle_g(&mut self, key: Key) -> bool {
        let c = match key {
            Key::Char(c) => c,
            Key::Escape => {
                self.cancel_to_normal();
                return false;
            }
            _ => {
                self.beep_cancel();
                return true;
            }
        };
        // Operator forms g~/gu/gU (only with no operator pending).
        if self.op.is_none() && matches!(c, '~' | 'u' | 'U') {
            self.op = Some(match c {
                '~' => Operator::ToggleCase,
                'u' => Operator::LowerCase,
                _ => Operator::UpperCase,
            });
            self.op_g_form = true;
            return false;
        }
        match c {
            'g' => self.dispatch_motion(Motion::FirstLine),
            'e' => self.dispatch_motion(Motion::WordEndBackward),
            'E' => self.dispatch_motion(Motion::WordEndBackwardBig),
            'p' if self.op.is_none() => self.do_put(true, true),
            'P' if self.op.is_none() => self.do_put(false, true),
            'v' if matches!(self.mode, Mode::Normal) => match self.last_visual {
                Some((anchor, head, linewise)) => {
                    self.visual_anchor = Some(anchor);
                    self.cursor = clamp_normal_cursor(&self.text(), head);
                    self.mode = if linewise {
                        Mode::VisualLine
                    } else {
                        Mode::Visual
                    };
                    self.finish_command(false);
                    false
                }
                None => true,
            },
            _ => {
                self.beep_cancel();
                true
            }
        }
    }

    // -----------------------------------------------------------------
    // Motions, operators, text objects
    // -----------------------------------------------------------------

    fn total_count(&self) -> Option<usize> {
        match (self.count_pre, self.count_post) {
            (Some(a), Some(b)) => Some(a.saturating_mul(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn dispatch_motion(&mut self, motion: Motion) -> bool {
        let count = self.total_count();
        if let Some(op) = self.op {
            // cw/cW behave like ce/cE.
            let motion = if op == Operator::Change {
                match motion {
                    Motion::WordForward => Motion::WordEndForward,
                    Motion::WordForwardBig => Motion::WordEndForwardBig,
                    other => other,
                }
            } else {
                motion
            };
            let spec = MotionSpec::new(motion, count.and_then(NonZeroUsize::new));
            let force_numbered = matches!(
                motion,
                Motion::Percent | Motion::ParagraphForward | Motion::ParagraphBackward
            );
            let text = self.text();
            match motion_range(&text, self.cursor, spec, &mut self.motion_ctx) {
                Some(range) if !range.is_empty() => {
                    self.op = None;
                    self.op_g_form = false;
                    self.apply_op_to_range(op, range, RangeSource::Motion, force_numbered)
                }
                _ => {
                    self.beep_cancel();
                    true
                }
            }
        } else {
            let spec = MotionSpec::new(motion, count.and_then(NonZeroUsize::new));
            let text = self.text();
            match apply_motion(&text, self.cursor, spec, &mut self.motion_ctx) {
                Some(next) => {
                    self.cursor = next;
                    self.finish_command(false);
                    false
                }
                None => {
                    self.finish_command(true);
                    true
                }
            }
        }
    }

    fn apply_text_object(&mut self, object: TextObject, inner: bool) -> bool {
        let count = self.total_count().unwrap_or(1);
        let spec = TextObjectSpec {
            object,
            inner,
            count,
        };
        let text = self.text();
        let range = match text_object_range(&text, self.cursor, spec) {
            Some(r) if !r.is_empty() => r,
            _ => {
                self.beep_cancel();
                return true;
            }
        };
        if let Some(op) = self.op {
            self.op = None;
            self.op_g_form = false;
            self.apply_op_to_range(op, range, RangeSource::TextObject, false)
        } else {
            // Visual text object: select the object (head on its last
            // character).
            self.visual_anchor = Some(range.start);
            self.cursor = visual_head(&text, range);
            if range.kind == crate::operator::RangeKind::Linewise {
                self.mode = Mode::VisualLine;
            }
            self.finish_command(false);
            false
        }
    }

    fn apply_op_to_range(
        &mut self,
        op: Operator,
        range: TextRange,
        source: RangeSource,
        force_numbered: bool,
    ) -> bool {
        let cursor_before = self.cursor;
        let text = self.text();
        let mut out = apply_operator(
            &text,
            &range,
            op,
            cursor_before,
            &self.options.indent_unit,
            source,
        );
        // Linewise change (cc/S/visual V c) leaves one line behind:
        // the deleted first line's indent under autoindent, plus the
        // break that ended the deleted lines when there was one.
        if op == Operator::Change && range.kind == RangeKind::Linewise {
            let indent = if self.options.autoindent {
                let ls = line_start_of(&text, range.start);
                leading_ws(&text, ls)
            } else {
                String::new()
            };
            let had_break = range.end > range.start && nth_char(&text, range.end - 1) == Some('\n');
            out.replacement = if had_break {
                format!("{indent}\n")
            } else {
                indent.clone()
            };
            out.cursor = out.edit_start + indent.chars().count();
        }
        if let Some(value) = out.register.take() {
            let small = range.is_small_delete(&text);
            let reg = self.reg_prefix;
            if op == Operator::Yank {
                self.registers.yank(value, reg);
            } else {
                self.registers.delete(value, reg, small, force_numbered);
            }
        }
        if op.is_change() {
            self.cmd_is_change = true;
        }
        if out.enters_insert {
            // The edit becomes the first step of the insert session
            // so undo/dot cover operator + typed text as one unit.
            self.start_session(cursor_before);
            self.mode = Mode::Insert;
        }
        self.apply_outcome(&out, cursor_before, out.enters_insert);
        self.cursor = out.cursor;
        if out.enters_insert {
            self.session_insert_start = self.cursor;
        }
        self.clear_pending();
        if !out.enters_insert {
            self.finish_command(false);
        }
        false
    }

    /// Applies an outcome's replacement to the buffer, recording the
    /// inverse edit. Returns whether the text actually changed.
    fn apply_outcome(
        &mut self,
        out: &OperatorOutcome,
        cursor_before: usize,
        into_session: bool,
    ) -> bool {
        if out.edit_start == out.edit_end && out.replacement.is_empty() {
            return false;
        }
        let deleted: String = self
            .text()
            .chars()
            .skip(out.edit_start)
            .take(out.edit_end - out.edit_start)
            .collect();
        if deleted == out.replacement {
            return false;
        }
        let edit = SmallEdit {
            start: out.edit_start,
            end: out.edit_end,
            deleted,
            inserted: out.replacement.clone(),
        };
        self.buffer
            .replace(out.edit_start..out.edit_end, &out.replacement);
        if into_session {
            self.session_edits.push(edit);
        } else {
            self.undo_stack.push(UndoUnit {
                edits: vec![edit],
                cursor_before,
                cursor_after: out.cursor,
            });
            self.redo_stack.clear();
        }
        true
    }

    fn apply_visual_operator(&mut self, op: Operator) -> bool {
        let text = self.text();
        let anchor = self.visual_anchor.unwrap_or(self.cursor);
        let range = if self.mode == Mode::VisualLine {
            let lo = anchor.min(self.cursor);
            let hi_line = line_index_of(&text, anchor.max(self.cursor));
            let lo_line = line_index_of(&text, lo);
            linewise_range(&text, lo, hi_line + 1 - lo_line)
        } else {
            let lo = anchor.min(self.cursor).min(text.chars().count());
            let hi = (anchor.max(self.cursor) + 1).min(text.chars().count());
            TextRange::charwise(lo, hi)
        };
        self.last_visual = Some((anchor, self.cursor, self.mode == Mode::VisualLine));
        self.visual_anchor = None;
        self.mode = Mode::Normal;
        self.apply_op_to_range(op, range, RangeSource::Visual, false)
    }

    // -----------------------------------------------------------------
    // Insert entries and small commands
    // -----------------------------------------------------------------

    fn begin_insert_entry(&mut self, entry: InsertEntry) {
        let cursor_before = self.cursor;
        let text = self.text();
        self.start_session(cursor_before);
        self.insert_repeat = self.count_pre.unwrap_or(1);
        self.cmd_is_change = true;
        match entry {
            InsertEntry::BeforeCursor => {}
            InsertEntry::AfterCursor => {
                let le = line_end_of(&text, cursor_before);
                self.cursor = (cursor_before + 1).min(le);
            }
            InsertEntry::LineStart => {
                let ls = line_start_of(&text, self.cursor);
                self.cursor = first_nonblank_of(&text, ls);
            }
            InsertEntry::LineEnd => {
                self.cursor = line_end_of(&text, self.cursor);
            }
            InsertEntry::OpenBelow => {
                let le = line_end_of(&text, self.cursor);
                let indent = if self.options.autoindent {
                    leading_ws(&text, line_start_of(&text, self.cursor))
                } else {
                    String::new()
                };
                let insertion = format!("\n{indent}");
                self.mode = Mode::Insert;
                self.apply_edit(le..le, &insertion);
                self.cursor = le + insertion.chars().count();
            }
            InsertEntry::OpenAbove => {
                let ls = line_start_of(&text, self.cursor);
                let indent = if self.options.autoindent {
                    leading_ws(&text, ls)
                } else {
                    String::new()
                };
                let insertion = format!("{indent}\n");
                self.mode = Mode::Insert;
                self.apply_edit(ls..ls, &insertion);
                self.cursor = ls + indent.chars().count();
            }
        }
        self.mode = Mode::Insert;
        self.session_insert_start = self.cursor;
        self.clear_pending();
    }

    fn start_session(&mut self, cursor_before: usize) {
        self.session_edits.clear();
        self.session_cursor_before = cursor_before;
        self.session_insert_start = self.cursor;
    }

    /// Applies a raw replacement and records it in the current insert
    /// session (mode must be Insert/Replace).
    fn apply_edit(&mut self, range: std::ops::Range<usize>, replacement: &str) {
        let deleted: String = self
            .text()
            .chars()
            .skip(range.start)
            .take(range.end - range.start)
            .collect();
        if deleted == replacement {
            return;
        }
        self.buffer.replace(range.clone(), replacement);
        self.session_edits.push(SmallEdit {
            start: range.start,
            end: range.end,
            deleted,
            inserted: replacement.to_string(),
        });
    }

    fn do_delete_chars(&mut self, forward: bool) -> bool {
        let count = self.total_count().unwrap_or(1);
        let text = self.text();
        let range = if forward {
            let le = line_end_of(&text, self.cursor);
            TextRange::charwise(self.cursor, (self.cursor + count).min(le))
        } else {
            let ls = line_start_of(&text, self.cursor);
            TextRange::charwise(self.cursor.saturating_sub(count).max(ls), self.cursor)
        };
        if range.is_empty() {
            self.finish_command(true);
            return true;
        }
        self.apply_op_to_range(Operator::Delete, range, RangeSource::Motion, false)
    }

    fn do_substitute(&mut self) -> bool {
        let count = self.total_count().unwrap_or(1);
        let text = self.text();
        let le = line_end_of(&text, self.cursor);
        let range = TextRange::charwise(self.cursor, (self.cursor + count).min(le));
        self.start_session(self.cursor);
        if range.is_empty() {
            // s on an empty line just enters Insert mode.
            self.cmd_is_change = true;
            self.mode = Mode::Insert;
            self.session_insert_start = self.cursor;
            self.clear_pending();
            return false;
        }
        self.apply_op_to_range(Operator::Change, range, RangeSource::Motion, false)
    }

    fn do_change_lines(&mut self) -> bool {
        let count = self.total_count().unwrap_or(1);
        let range = linewise_range(&self.text(), self.cursor, count);
        self.start_session(self.cursor);
        self.apply_op_to_range(Operator::Change, range, RangeSource::Doubled, false)
    }

    fn do_tilde(&mut self) -> bool {
        let count = self.total_count().unwrap_or(1);
        let text = self.text();
        let le = line_end_of(&text, self.cursor);
        if self.cursor >= le && !(le > line_start_of(&text, self.cursor)) {
            self.finish_command(true);
            return true;
        }
        let range = TextRange::charwise(self.cursor, (self.cursor + count).min(le));
        if range.is_empty() {
            self.finish_command(true);
            return true;
        }
        let end = range.end;
        let beeped =
            self.apply_op_to_range(Operator::ToggleCase, range, RangeSource::Motion, false);
        // ~ advances past the last toggled character (clamped to the
        // line's last character).
        let text = self.text();
        if !beeped {
            let ls = line_start_of(&text, self.cursor);
            let le = line_end_of(&text, ls);
            let last = if le > ls { le - 1 } else { ls };
            self.cursor = end.min(last);
        }
        beeped
    }

    fn do_replace_char(&mut self, ch: char) -> bool {
        let count = self.count_pre.unwrap_or(1);
        let text = self.text();
        let le = line_end_of(&text, self.cursor);
        let end = (self.cursor + count).min(le);
        if end <= self.cursor {
            self.finish_command(true);
            return true;
        }
        let replacement: String = std::iter::repeat_n(ch, end - self.cursor).collect();
        let cursor_before = self.cursor;
        let outcome = crate::operator::OperatorOutcome {
            edit_start: self.cursor,
            edit_end: end,
            replacement,
            cursor: end - 1,
            register: None,
            enters_insert: false,
            changed: true,
        };
        self.cmd_is_change = true;
        self.apply_outcome(&outcome, cursor_before, false);
        self.cursor = end - 1;
        self.clear_pending();
        self.finish_command(false);
        false
    }

    fn do_join(&mut self) -> bool {
        let count = self.count_pre.unwrap_or(2).max(2);
        let cursor_before = self.cursor;
        let text = self.text();
        let first_line = line_index_of(&text, self.cursor);
        let total_lines = text.split('\n').count();
        if first_line + 1 >= total_lines {
            self.finish_command(true);
            return true;
        }
        let end_line = (first_line + count - 1).min(total_lines - 1);
        let ls = nth_line_start(&text, first_line);
        // Join: first line right-trimmed, each following line
        // left-trimmed, single spaces between non-empty parts. The
        // cursor lands on the first join space (Vim).
        let mut joined = String::new();
        let mut join_cursor = ls;
        for li in first_line..=end_line {
            let lstart = nth_line_start(&text, li);
            let lend = line_end_of(&text, lstart);
            let content: String = text.chars().skip(lstart).take(lend - lstart).collect();
            let part = if li == first_line {
                content.trim_end_matches([' ', '\t'])
            } else {
                content.trim_start_matches([' ', '\t'])
            };
            if !part.is_empty() {
                if !joined.is_empty() {
                    joined.push(' ');
                }
                joined.push_str(part);
                if li == first_line + 1 {
                    // Offset of the space before this part.
                    join_cursor = ls + joined.chars().count() - part.chars().count() - 1;
                }
            }
        }
        let span_end = nth_line_start(&text, end_line + 1).min(text.chars().count());
        let replacement = if span_end > ls && nth_char(&text, span_end - 1) == Some('\n') {
            format!("{joined}\n")
        } else {
            joined
        };
        let outcome = OperatorOutcome {
            edit_start: ls,
            edit_end: span_end,
            replacement,
            cursor: join_cursor,
            register: None,
            enters_insert: false,
            changed: true,
        };
        self.cmd_is_change = true;
        self.apply_outcome(&outcome, cursor_before, false);
        self.cursor = clamp_normal_cursor(&self.text(), join_cursor);
        self.clear_pending();
        self.finish_command(false);
        false
    }

    fn do_put(&mut self, after: bool, gp: bool) -> bool {
        let count = self.total_count().unwrap_or(1);
        let value = match self.registers.read(self.reg_prefix) {
            Some(v) => v.clone(),
            None => {
                self.finish_command(true);
                return true;
            }
        };
        if value.text.is_empty() {
            self.finish_command(true);
            return true;
        }
        let cursor_before = self.cursor;
        let text = self.text();
        let len = text.chars().count();
        let (edit_start, cursor) = match value.kind {
            RegisterKind::Linewise => {
                let ls = line_start_of(&text, self.cursor);
                let insert_at = if after {
                    let le = line_end_of(&text, ls);
                    if le < len {
                        le + 1
                    } else {
                        // Append after the last line: needs a leading
                        // break, and the pasted block's trailing break
                        // is dropped (it would add a phantom empty
                        // line; Vim pastes whole lines).
                        let insertion: String = value.text.repeat(count);
                        let insertion = insertion.strip_suffix('\n').unwrap_or(&insertion);
                        let outcome = crate::operator::OperatorOutcome {
                            edit_start: len,
                            edit_end: len,
                            replacement: format!("\n{insertion}"),
                            cursor: len + 1,
                            register: None,
                            enters_insert: false,
                            changed: true,
                        };
                        self.cmd_is_change = true;
                        self.apply_outcome(&outcome, cursor_before, false);
                        let text2 = self.text();
                        let first_inserted = first_nonblank_of(&text2, len + 1);
                        self.cursor = if gp {
                            gp_linewise_cursor(&text2, len + 1, count, &value.text)
                        } else {
                            first_inserted
                        };
                        self.clear_pending();
                        self.finish_command(false);
                        return false;
                    }
                } else {
                    ls
                };
                (insert_at, insert_at)
            }
            _ => {
                let pos = if after {
                    let le = line_end_of(&text, self.cursor);
                    if self.cursor < le {
                        self.cursor + 1
                    } else {
                        self.cursor
                    }
                } else {
                    self.cursor
                };
                (pos, pos)
            }
        };
        let insertion = value.text.repeat(count);
        let inserted_len = insertion.chars().count();
        let outcome = crate::operator::OperatorOutcome {
            edit_start,
            edit_end: edit_start,
            replacement: insertion,
            cursor: edit_start,
            register: None,
            enters_insert: false,
            changed: true,
        };
        self.cmd_is_change = true;
        self.apply_outcome(&outcome, cursor_before, false);
        let new_text = self.text();
        self.cursor = match value.kind {
            RegisterKind::Linewise => {
                if gp {
                    gp_linewise_cursor(&new_text, edit_start, count, &value.text)
                } else {
                    first_nonblank_of(&new_text, edit_start)
                }
            }
            _ => {
                if gp {
                    (edit_start + inserted_len).min(new_text.chars().count())
                } else {
                    clamp_normal_cursor(&new_text, edit_start + inserted_len - 1)
                }
            }
        };
        let _ = cursor;
        self.clear_pending();
        self.finish_command(false);
        false
    }

    fn do_undo(&mut self) -> bool {
        let Some(unit) = self.undo_stack.pop() else {
            return true;
        };
        for edit in unit.edits.iter().rev() {
            let inserted_len = edit.inserted.chars().count();
            self.buffer
                .replace(edit.start..edit.start + inserted_len, &edit.deleted);
        }
        self.cursor = clamp_normal_cursor(&self.text(), unit.cursor_before);
        self.redo_stack.push(unit);
        false
    }

    fn do_redo(&mut self) -> bool {
        let Some(unit) = self.redo_stack.pop() else {
            return true;
        };
        for edit in &unit.edits {
            self.buffer.replace(edit.start..edit.end, &edit.inserted);
        }
        self.cursor = clamp_normal_cursor(&self.text(), unit.cursor_after);
        self.undo_stack.push(unit);
        false
    }

    fn do_dot(&mut self) -> bool {
        let count = self.count_pre;
        let Some(mut keys) = self.last_change.clone() else {
            self.finish_command(true);
            return true;
        };
        substitute_dot_count(&mut keys, count);
        self.clear_pending();
        self.cmd_keys.clear();
        self.cmd_is_change = false;
        self.replaying = true;
        let mut beeped = false;
        for key in keys {
            if self.feed_inner(key) {
                beeped = true;
                break;
            }
        }
        self.replaying = false;
        if beeped {
            self.beep_cancel();
        } else if self.mode == Mode::Normal {
            self.clear_pending();
        }
        beeped
    }

    fn play_macro(&mut self, reg: char, count: usize) -> bool {
        let slot = reg.to_ascii_lowercase();
        let Some(keys) = self.macros.get(&slot).cloned() else {
            self.finish_command(true);
            return true;
        };
        if keys.is_empty() || self.macro_depth >= 100 {
            self.finish_command(true);
            return true;
        }
        self.last_macro = Some(reg);
        self.macro_depth += 1;
        let was_replaying = self.replaying;
        self.replaying = true;
        let mut beeped = false;
        'outer: for _ in 0..count.max(1) {
            for key in &keys {
                if self.feed_inner(*key) {
                    beeped = true;
                    break 'outer;
                }
            }
        }
        self.replaying = was_replaying;
        self.macro_depth -= 1;
        if beeped {
            self.beep_cancel();
        }
        beeped
    }

    // -----------------------------------------------------------------
    // Visual helpers / command bookkeeping
    // -----------------------------------------------------------------

    fn start_visual(&mut self, linewise: bool) {
        self.visual_anchor = Some(self.cursor);
        self.mode = if linewise {
            Mode::VisualLine
        } else {
            Mode::Visual
        };
    }

    fn exit_visual(&mut self) {
        self.last_visual = Some((
            self.visual_anchor.unwrap_or(self.cursor),
            self.cursor,
            self.mode == Mode::VisualLine,
        ));
        self.visual_anchor = None;
        self.mode = Mode::Normal;
    }

    fn cancel_to_normal(&mut self) {
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            self.exit_visual();
        }
        self.cmd_keys.clear();
        self.cmd_is_change = false;
        self.clear_pending();
    }

    fn beep_cancel(&mut self) {
        self.cmd_keys.clear();
        self.cmd_is_change = false;
        self.clear_pending();
    }

    fn clear_pending(&mut self) {
        self.count_pre = None;
        self.count_post = None;
        self.reg_prefix = None;
        self.register_await = false;
        self.op = None;
        self.op_g_form = false;
        self.g_prefix = false;
        self.find_await = None;
        self.textobj_await = None;
        self.replace_await = false;
        self.rec_await = false;
        self.macro_await = false;
    }

    fn finish_command(&mut self, beeped: bool) {
        if !beeped
            && self.cmd_is_change
            && !self.replaying
            && self.mode != Mode::Insert
            && self.mode != Mode::Replace
        {
            self.last_change = Some(std::mem::take(&mut self.cmd_keys));
        } else {
            self.cmd_keys.clear();
        }
        self.cmd_is_change = false;
        self.clear_pending();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsertEntry {
    BeforeCursor,
    AfterCursor,
    LineStart,
    LineEnd,
    OpenBelow,
    OpenAbove,
}

fn single_char_motion(c: char) -> Option<Motion> {
    Some(match c {
        'h' => Motion::Left,
        'j' => Motion::Down,
        'k' => Motion::Up,
        'l' => Motion::Right,
        'w' => Motion::WordForward,
        'W' => Motion::WordForwardBig,
        'b' => Motion::WordBackward,
        'B' => Motion::WordBackwardBig,
        'e' => Motion::WordEndForward,
        'E' => Motion::WordEndForwardBig,
        '^' => Motion::FirstNonBlank,
        '$' => Motion::LineEnd,
        'G' => Motion::LastLine,
        ';' => Motion::RepeatFind,
        ',' => Motion::RepeatFindReverse,
        '%' => Motion::Percent,
        '}' => Motion::ParagraphForward,
        '{' => Motion::ParagraphBackward,
        _ => return None,
    })
}

fn text_object_for(c: char) -> Option<TextObject> {
    Some(match c {
        'w' => TextObject::Word { big: false },
        'W' => TextObject::Word { big: true },
        '"' => TextObject::Quote('"'),
        '\'' => TextObject::Quote('\''),
        '`' => TextObject::Quote('`'),
        '(' | 'b' => TextObject::Bracket('('),
        '[' => TextObject::Bracket('['),
        '{' | 'B' => TextObject::Bracket('{'),
        'p' => TextObject::Paragraph,
        's' => TextObject::Sentence,
        _ => return None,
    })
}

fn is_register_name(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '"' | '+' | '*' | '-' | '_' | '%' | '#' | ':' | '.' | '/' | '='
        )
}

/// Replaces the recorded change's leading count with `count` when one
/// was typed before `.`; otherwise replays the keys unchanged.
fn substitute_dot_count(keys: &mut Vec<Key>, count: Option<usize>) {
    let Some(count) = count else {
        return;
    };
    let digits: Vec<Key> = count.to_string().chars().map(Key::Char).collect();
    let mut leading = 0usize;
    if matches!(keys.first(), Some(Key::Char(c)) if ('1'..='9').contains(c)) {
        while leading < keys.len() {
            match keys[leading] {
                Key::Char(c) if c.is_ascii_digit() => leading += 1,
                _ => break,
            }
        }
    }
    keys.splice(0..leading, digits);
}

fn visual_head(text: &str, range: TextRange) -> usize {
    let len = text.chars().count();
    if range.end <= range.start {
        return range.start.min(len);
    }
    clamp_normal_cursor(text, range.end - 1)
}

fn gp_linewise_cursor(text: &str, insert_at: usize, count: usize, pasted: &str) -> usize {
    // Cursor to the first nonblank of the line after the pasted block
    // (Vim gp), or of the last pasted line when there is none below.
    let pasted_lines = pasted.matches('\n').count().max(1);
    let mut pos = insert_at;
    for _ in 0..pasted_lines * count {
        let ls = line_start_of(text, pos);
        let le = line_end_of(text, ls);
        if le < text.chars().count() {
            pos = le + 1;
        } else {
            return first_nonblank_of(text, ls);
        }
    }
    first_nonblank_of(text, pos)
}

// -- shared char-offset text helpers (mirrors operator.rs) ------------

fn line_index_of(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.chars().count());
    text.chars().take(pos).filter(|c| *c == '\n').count()
}

fn line_start_of(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.chars().count());
    nth_line_start(text, line_index_of(text, pos))
}

fn nth_line_start(text: &str, line: usize) -> usize {
    let mut cur = 0usize;
    for (i, c) in text.chars().enumerate() {
        if cur == line {
            return i;
        }
        if c == '\n' {
            cur += 1;
        }
    }
    text.chars().count()
}

fn line_end_of(text: &str, pos: usize) -> usize {
    let start = line_start_of(text, pos);
    let mut i = start;
    for c in text.chars().skip(start) {
        if c == '\n' {
            break;
        }
        i += 1;
    }
    i
}

fn first_nonblank_of(text: &str, line_start: usize) -> usize {
    let le = line_end_of(text, line_start);
    for (i, c) in (line_start..).zip(text.chars().skip(line_start).take(le - line_start)) {
        if c != ' ' && c != '\t' {
            return i;
        }
    }
    if le == line_start {
        line_start
    } else {
        le - 1
    }
}

fn leading_ws(text: &str, line_start: usize) -> String {
    let le = line_end_of(text, line_start);
    text.chars()
        .skip(line_start)
        .take(le - line_start)
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn nth_char(text: &str, pos: usize) -> Option<char> {
    text.chars().nth(pos)
}

fn clamp_normal_cursor(text: &str, pos: usize) -> usize {
    let len = text.chars().count();
    if len == 0 {
        return 0;
    }
    let pos = pos.min(len);
    let ls = line_start_of(text, pos);
    let le = line_end_of(text, ls);
    if ls >= le {
        return ls;
    }
    pos.min(le - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pointer-model engine (no `unnamedplus`) for register tests.
    fn vim(text: &str, cursor: usize) -> VimState {
        VimState::with_options(
            text,
            cursor,
            VimOptions {
                unnamedplus: false,
                ..VimOptions::default()
            },
        )
    }

    fn run(text: &str, cursor: usize, keys: &str) -> VimState {
        let mut v = vim(text, cursor);
        assert!(!v.feed_str(keys), "keys {keys:?} beeped unexpectedly");
        v
    }

    #[test]
    fn counts_multiply_across_operator() {
        let v = run("one two three four five six seven", 0, "2d3w");
        assert_eq!(v.text(), "seven");
    }

    #[test]
    fn dot_with_typed_count_substitutes() {
        let v = run("one two three four five", 0, "dww3.");
        assert_eq!(v.text(), "two ");
    }

    #[test]
    fn dot_replays_operator_count() {
        let v = run("one two three four five six", 0, "2dww.");
        assert_eq!(v.text(), "three six");
    }

    #[test]
    fn dot_after_change_insert() {
        let v = run("cat dog bird", 0, "ciwfox<Esc>w.");
        assert_eq!(v.text(), "fox fox bird");
        assert_eq!(v.cursor(), 6);
    }

    #[test]
    fn dot_after_put_and_x() {
        let v = run("ab", 0, "ylp.");
        assert_eq!(v.text(), "aaab");
        let v = run("abcd", 0, "x.");
        assert_eq!(v.text(), "cd");
    }

    #[test]
    fn macros_record_replay_and_count() {
        let v = run("one two three four five six seven", 0, "qa2wq@a");
        assert_eq!(v.cursor(), 19);
        let v = run("one two three four five six seven", 0, "qawwq2@a");
        assert_eq!(v.cursor(), 28);
        let v = run("one two three four five six seven eight", 0, "qawwqqA2wq@A");
        assert_eq!(v.cursor(), 38);
    }

    #[test]
    fn macro_stops_at_failing_key() {
        let mut v = vim("one", 0);
        v.feed_str("qadwq@a");
        assert_eq!(v.text(), "");
        assert_eq!(v.cursor(), 0);
    }

    #[test]
    fn registers_named_append_blackhole() {
        let mut v = vim("alpha beta", 0);
        v.feed_str("\"ayiw");
        assert_eq!(v.registers().read(Some('a')).unwrap().text, "alpha");
        assert!(v.registers().read(Some('0')).is_none());
        v.feed_str("w\"Ayiw");
        assert_eq!(v.registers().read(Some('a')).unwrap().text, "alphabeta");
        v.feed_str("\"_dw");
        assert_eq!(v.text(), "alpha ");
        assert_eq!(v.registers().read(None).unwrap().text, "alphabeta");
    }

    #[test]
    fn unnamedplus_mirrors_clipboard_by_default() {
        let mut v = VimState::new("hello world", 0);
        v.feed_str("yiw");
        assert_eq!(v.registers().read(None).unwrap().text, "hello");
        let mut v = VimState::new("hello world", 0);
        v.feed_str("\"+yiw");
        assert_eq!(v.registers().clipboard().unwrap().text, "hello");
        assert_eq!(v.registers().read(None).unwrap().text, "hello");
    }

    #[test]
    fn visual_operators_and_text_objects() {
        let v = run("hello world", 0, "viwd");
        assert_eq!(v.text(), " world");
        let v = run("one\ntwo\nthree", 0, "Vjjd");
        assert_eq!(v.text(), "");
        let v = run("hello world", 6, "vey");
        assert_eq!(v.cursor(), 6);
        assert_eq!(v.registers().read(None).unwrap().text, "world");
        let v = run("hello world", 0, "veoy");
        assert_eq!(v.registers().read(None).unwrap().text, "hello");
    }

    #[test]
    fn insert_entries_and_repeat() {
        let v = run("one", 0, "iXX<Esc>");
        assert_eq!(v.text(), "XXone");
        assert_eq!(v.cursor(), 1);
        let v = run("one", 0, "aXX<Esc>");
        assert_eq!(v.text(), "oXXne");
        let v = run("  ind", 0, "IXX<Esc>");
        assert_eq!(v.text(), "  XXind");
        let v = run("one", 0, "AXX<Esc>");
        assert_eq!(v.text(), "oneXX");
        assert_eq!(v.cursor(), 4);
        let v = run("one", 0, "3iab<Esc>");
        assert_eq!(v.text(), "abababone");
        let v = run("ab", 1, "Rxy<Esc>");
        assert_eq!(v.text(), "axy");
        assert_eq!(v.cursor(), 2);
    }

    #[test]
    fn open_lines_copy_indent() {
        let v = run("  base\nnext", 0, "oXX<Esc>");
        assert_eq!(v.text(), "  base\n  XX\nnext");
        let v = run("  base\nnext", 0, "OXX<Esc>");
        assert_eq!(v.text(), "  XX\n  base\nnext");
    }

    #[test]
    fn cc_retains_indent_and_s_works() {
        let v = run("def f():\n    indented\n    more\nend", 9, "ccXX<Esc>");
        assert_eq!(v.text(), "def f():\n    XX\n    more\nend");
        let v = run("abc", 0, "sX<Esc>");
        assert_eq!(v.text(), "Xbc");
        let v = run("one\ntwo", 0, "SX<Esc>");
        assert_eq!(v.text(), "X\ntwo");
    }

    #[test]
    fn small_commands() {
        let v = run("abcdef", 0, "3x");
        assert_eq!(v.text(), "def");
        let v = run("one\ntwo", 0, ">>");
        assert_eq!(v.text(), "    one\ntwo");
        let v = run("    one\ntwo", 0, "<<");
        assert_eq!(v.text(), "one\ntwo");
        let v = run("HELLO", 0, "guu");
        assert_eq!(v.text(), "hello");
        let v = run("hello world", 0, "g~~");
        assert_eq!(v.text(), "HELLO WORLD");
        let v = run("abcd", 0, "3rx");
        assert_eq!(v.text(), "xxxd");
        assert_eq!(v.cursor(), 2);
        let v = run("one\ntwo\nthree", 0, "J");
        assert_eq!(v.text(), "one two\nthree");
        assert_eq!(v.cursor(), 3);
        let v = run("one two", 0, "cwthree<Esc>");
        assert_eq!(v.text(), "three two");
    }

    #[test]
    fn undo_redo_units() {
        let mut v = vim("hello world", 0);
        v.feed_str("dw");
        assert_eq!(v.text(), "world");
        v.feed_str("u");
        assert_eq!(v.text(), "hello world");
        v.feed_str("<C-r>");
        assert_eq!(v.text(), "world");
        let mut v = vim("abc", 0);
        v.feed_str("iXY<Esc>");
        assert_eq!(v.text(), "XYabc");
        v.feed_str("u");
        assert_eq!(v.text(), "abc");
    }

    #[test]
    fn failures_beep_without_changes() {
        let mut v = vim("one", 0);
        assert!(v.feed_str("dfz"));
        assert_eq!(v.text(), "one");
        assert!(v.registers().read(None).is_none());
        let mut v = vim("one", 0);
        assert!(v.feed_str("db"));
        assert_eq!(v.text(), "one");
    }

    #[test]
    fn tilde_advances() {
        let v = run("hello", 0, "3~");
        assert_eq!(v.text(), "HELlo");
        assert_eq!(v.cursor(), 3);
    }

    #[test]
    fn insert_session_backspace_and_enter() {
        let v = run("one two", 0, "iX<BS>Y<Esc>");
        assert_eq!(v.text(), "Yone two");
        let v = run("  ind", 2, "i<CR>X<Esc>");
        assert_eq!(v.text(), "  \n  Xind");
    }
}
