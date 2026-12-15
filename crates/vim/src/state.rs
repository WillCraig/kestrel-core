//! [`VimState`]: the key-sequence replay engine tying motions,
//! operators, visual selections, registers, search and ex commands
//! together over a single buffer.
//!
//! The shell (and tests) drive it one key at a time:
//! `feed("ciwbye<Esc>")`, `feed("<C-V>jld")`, `feed("/two<CR>n")`,
//! `feed(":%s/foo/bar/g<CR>")`. Semantics are real Vim 9.1 behaviour
//! as probed against a Vim binary: counts multiply across operators,
//! `dw` stops at end-of-line, dot-repeat replays the last change
//! (a count before `.` replaces the original count), registers route
//! per `register` module rules including `clipboard=unnamedplus`,
//! `n`/`N` follow the last search direction, and visual-block ranges
//! are exposed for the editor's multi-cursor model via
//! [`VimState::visual_selections`].
//!
//! Scope notes (deliberate, with follow-ups owned elsewhere):
//!
//! * Text is a `String` with char-offset addressing, like [`crate::motion`].
//!   The editor integration will translate the operations emitted here
//!   onto rope edits + the editor undo tree; this engine keeps its own
//!   snapshot undo/redo stack so replay tests are self-contained.
//! * Insert mode handles chars, `<CR>`, `<BS>`; `<C-W>`/`<C-U>` word/line
//!   kills and completion keys belong to the shell/mapping layer (#96).
//! * Macros `q`/`@`/`@@` are recorded as normalized notation and
//!   replayed with a hard budget (100k keys per top-level feed) so a
//!   self-referential macro cannot hang the editor.
//! * Block insert (`<C-V>…I`/`A`) replicates typed text on every
//!   selected line on `<Esc>`, as Vim does. Plain block change (`c`)
//!   types only at the top segment, also as Vim does.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::state::VimState;
//!
//! let mut s = VimState::new("hello world\nfoo bar");
//! s.feed("ciwbye<Esc>");
//! assert_eq!(s.text(), "bye world\nfoo bar");
//! s.feed("j.");
//! assert_eq!(s.text(), "bye world\nbye bar");
//! s.feed("/world<CR>");
//! assert_eq!(s.cursor(), 4);
//! ```

use crate::commentary::{toggle_comment, CommentString};
use crate::ex::{execute_ex, parse_ex, ExContext, ExEffect};
use crate::motion::{apply_motion, parse_motion, GoalColumn, Motion, MotionContext, MotionSpec};
use crate::operator::{
    apply_operator, linewise_range, range_for_motion, range_for_text_object, OpRange, Operator,
    RangeKind, TextObjectSpec,
};
use crate::register::{apply_put, Action, RegisterName, Registers};
use crate::search::{word_at, word_search_pattern, SearchDirection, SearchOptions, SearchState};
use crate::surround::{
    add_surround, change_surround, delete_surround, surround_lines, surround_pair,
};
use crate::text::*;
use crate::visual::{apply_visual_operator, VisualKind, VisualState};
use std::collections::HashMap;
use std::num::NonZeroUsize;

/// One key fed to [`VimState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A printable character (including `' '`, `'\t'` is [`Key::Tab`]).
    Char(char),
    /// `<Esc>`.
    Esc,
    /// `<CR>`.
    Enter,
    /// `<C-x>` (letter stored lowercase, e.g. `Ctrl('v')`).
    Ctrl(char),
    /// `<BS>`.
    Backspace,
    /// `<Tab>`.
    Tab,
}

impl Key {
    /// The notation string for this key (`<Esc>`, `a`, …), as accepted
    /// by [`VimState::feed`]. Used for macro/dot recording.
    pub fn notation(&self) -> String {
        match self {
            Key::Char(c) => c.to_string(),
            Key::Esc => "<Esc>".into(),
            Key::Enter => "<CR>".into(),
            Key::Ctrl(c) => format!("<C-{}>", c.to_ascii_uppercase()),
            Key::Backspace => "<BS>".into(),
            Key::Tab => "<Tab>".into(),
        }
    }
}

/// Parses a key notation string (`"dw"`, `"<C-V>jld"`, `"/pat<CR>"`,
/// `":s/a/b/g<CR>"`) into keys. Unknown `<…>` sequences are fed as
/// their literal characters (so notation never panics on bad input).
pub fn parse_keys(notation: &str) -> Vec<Key> {
    let mut out = Vec::new();
    let mut chars = notation.chars();
    while let Some(c) = chars.next() {
        if c != '<' {
            out.push(Key::Char(c));
            continue;
        }
        let mut inner = String::new();
        let mut closed = false;
        for x in chars.by_ref() {
            if x == '>' {
                closed = true;
                break;
            }
            inner.push(x);
        }
        if !closed {
            out.push(Key::Char('<'));
            out.extend(inner.chars().map(Key::Char));
            break;
        }
        if inner.eq_ignore_ascii_case("nop") {
            continue;
        }
        match parse_angle(&inner) {
            Some(k) => out.push(k),
            None => {
                out.push(Key::Char('<'));
                out.extend(inner.chars().map(Key::Char));
                out.push(Key::Char('>'));
            }
        }
    }
    out
}

fn parse_angle(inner: &str) -> Option<Key> {
    let lower = inner.to_ascii_lowercase();
    match lower.as_str() {
        "esc" | "escape" => Some(Key::Esc),
        "cr" | "enter" | "return" => Some(Key::Enter),
        "bs" | "backspace" => Some(Key::Backspace),
        "tab" => Some(Key::Tab),
        "space" => Some(Key::Char(' ')),
        "lt" => Some(Key::Char('<')),
        "bar" => Some(Key::Char('|')),
        _ => {
            let mut it = lower.chars();
            if it.next() == Some('c') && it.next() == Some('-') {
                let c = it.next()?;
                if it.next().is_none() {
                    return Some(Key::Ctrl(c));
                }
            }
            None
        }
    }
}

/// Side effects the shell must perform (file ops) or display (messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VimEffect {
    /// `:w` — write the buffer (optionally to `path`).
    Write {
        /// Optional `:w file` path.
        path: Option<String>,
    },
    /// `:q` — quit (buffer already checked unmodified, or `!`).
    Quit,
    /// `:wq` / `:x`.
    WriteQuit {
        /// `:x` only writes when modified.
        only_if_modified: bool,
        /// `!` was given.
        force: bool,
        /// Optional path.
        path: Option<String>,
    },
    /// `:e` — open/reload a file.
    Edit {
        /// Path to open (`None` = reload current).
        path: Option<String>,
        /// `!` discards changes.
        force: bool,
    },
    /// A status-bar message (errors, counts).
    Message(String),
}

impl From<&ExEffect> for VimEffect {
    fn from(e: &ExEffect) -> Self {
        match e {
            ExEffect::Write { path } => VimEffect::Write { path: path.clone() },
            ExEffect::Quit => VimEffect::Quit,
            ExEffect::WriteQuit {
                only_if_modified,
                force,
                path,
            } => VimEffect::WriteQuit {
                only_if_modified: *only_if_modified,
                force: *force,
                path: path.clone(),
            },
            ExEffect::Edit { path, force } => VimEffect::Edit {
                path: path.clone(),
                force: *force,
            },
            ExEffect::ClearHighlight => VimEffect::Message(String::new()),
        }
    }
}

/// A recorded change for `.` replay.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DotChange {
    /// Register prefix keys (`"a`) or empty.
    prefix: String,
    /// The count typed before the operator/entry (replaced by a count
    /// before `.`).
    count: Option<usize>,
    /// Operator+motion (or simple command) keys after the count.
    body: String,
    /// Keys typed during the insert phase (without the final `<Esc>`).
    insert: String,
    /// Whether the change entered Insert (append `<Esc>` on replay).
    enter_insert: bool,
}

/// An in-flight insert session (for dot-repeat and count repetition).
#[derive(Debug, Clone)]
struct InsertSession {
    /// Dot builder (None for visual-origin inserts we do not repeat).
    dot: Option<DotChange>,
    /// Text snapshot at session start (one undo unit per session).
    undo_snapshot: (String, usize),
    /// Char offset where typed text begins (for `3i` repetition).
    insert_start: usize,
    /// Typed-count repetition (`3i` types the text three times).
    repeat: usize,
    /// Block-insert replication context.
    block: Option<BlockInsert>,
}

#[derive(Debug, Clone)]
struct BlockInsert {
    /// Char column to insert at on each line.
    column: usize,
    /// 0-based line indices receiving the text.
    lines: Vec<usize>,
    /// Accumulated typed text.
    typed: String,
}

/// A remembered visual selection for `gv`, stored as (line, col) pairs
/// so it stays meaningful after edits that shift offsets (indent ops
/// are the common case).
#[derive(Debug, Clone, Copy)]
struct LastVisual {
    kind: VisualKind,
    anchor: (usize, usize),
    head: (usize, usize),
    to_eol: bool,
}

/// Pending operator context.
#[derive(Debug, Clone)]
struct OpCtx {
    op: Operator,
    op_count: Option<usize>,
    register: RegisterName,
    prefix_keys: String,
    /// Set while a vim-surround gesture (`ys`/`ds`/`cs`, #98) is in
    /// flight on this operator; `None` for ordinary operators.
    surround: Option<SurroundState>,
}

/// A vim-surround gesture in flight (#98), carried on the pending
/// operator context so counts/motions/text-objects reuse the
/// operator machinery.
#[derive(Debug, Clone)]
enum SurroundState {
    /// `ys`/`gsa` seen; awaiting the motion or text object to wrap.
    Add,
    /// Motion done; awaiting the target delimiter character.
    /// `body_after` is the dot-repeat body up to the target (`ysiw`).
    AddAwaitChar { range: OpRange, body_after: String },
    /// `ds`/`gsd` seen; awaiting the delimiter to remove.
    DeleteAwaitChar,
    /// `cs`/`gsr` seen; awaiting the old delimiter.
    ChangeAwaitOld,
    /// Old delimiter captured; awaiting the new one.
    ChangeAwaitNew { old: char },
}

/// Pending `f`/`F`/`t`/`T` find.
#[derive(Debug, Clone)]
struct PendingFind {
    kind: FindOf,
    op: Option<OpCtx>,
    motion_count: Option<usize>,
    /// Set for `gcf{char}` commentary finds (no operator).
    commentary: Option<CommentCtx>,
}

/// Pending commentary (`gc`) context: the operator side of the
/// gesture, awaiting its motion or text object (#98).
#[derive(Debug, Clone)]
struct CommentCtx {
    op_count: Option<usize>,
    prefix: String,
}

#[derive(Debug, Clone, Copy)]
enum FindOf {
    ToNext,
    ToPrev,
    TillNext,
    TillPrev,
}

/// Pending `/` or `?` input.
#[derive(Debug, Clone)]
struct SearchInput {
    dir: SearchDirection,
    origin: usize,
    buf: String,
    count: Option<usize>,
}

/// The full Vim replay state over one buffer.
pub struct VimState {
    text: String,
    cursor: usize,
    mode: crate::Mode,
    motion_ctx: MotionContext,
    registers: Registers,
    search: SearchState,
    shiftwidth: usize,
    page_lines: usize,
    visual: Option<VisualState>,
    last_visual: Option<LastVisual>,
    count: Option<usize>,
    op_count: Option<usize>,
    register_prefix: Option<(RegisterName, String)>,
    pending_operator: Option<OpCtx>,
    pending_find: Option<PendingFind>,
    pending_g: bool,
    pending_textobj: Option<(bool, Option<OpCtx>, Option<usize>)>,
    pending_commentary: Option<CommentCtx>,
    pending_commentary_textobj: Option<(bool, CommentCtx, Option<usize>)>,
    pending_gs_surround: bool,
    pending_visual_surround: bool,
    pending_gs_visual: bool,
    commentstring: String,
    pending_search: Option<SearchInput>,
    pending_ex: Option<String>,
    pending_register_name: bool,
    pending_macro: Option<MacroKind>,
    pending_replace: bool,
    insert_session: Option<InsertSession>,
    last_change: Option<DotChange>,
    last_substitute: Option<String>,
    filename: Option<String>,
    modified: bool,
    undo_stack: Vec<(String, usize)>,
    redo_stack: Vec<(String, usize)>,
    recording: Option<char>,
    macros: HashMap<char, Vec<Key>>,
    last_macro: Option<char>,
    macro_depth: usize,
    key_budget: usize,
    confirmations: std::collections::VecDeque<bool>,
    take_op_motion_count: Option<usize>,
    effects: Vec<VimEffect>,
}

#[derive(Debug, Clone, Copy)]
enum MacroKind {
    Record,
    Play,
}

impl VimState {
    /// Creates a state over `text` with Vim-default search options and
    /// `shiftwidth` 8. The cursor starts at offset 0.
    pub fn new(text: &str) -> Self {
        Self::with_options(text, SearchOptions::default())
    }

    /// Creates a state with explicit search options.
    pub fn with_options(text: &str, search_options: SearchOptions) -> Self {
        Self {
            text: text.to_string(),
            cursor: 0,
            mode: crate::Mode::Normal,
            motion_ctx: MotionContext::default(),
            registers: Registers::new(),
            search: SearchState::new(search_options),
            shiftwidth: 8,
            page_lines: 10,
            visual: None,
            last_visual: None,
            count: None,
            op_count: None,
            register_prefix: None,
            pending_operator: None,
            pending_find: None,
            pending_g: false,
            pending_textobj: None,
            pending_commentary: None,
            pending_commentary_textobj: None,
            pending_gs_surround: false,
            pending_visual_surround: false,
            pending_gs_visual: false,
            commentstring: "// %s".to_string(),
            pending_search: None,
            pending_ex: None,
            pending_register_name: false,
            pending_macro: None,
            pending_replace: false,
            insert_session: None,
            last_change: None,
            last_substitute: None,
            filename: None,
            modified: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            recording: None,
            macros: HashMap::new(),
            last_macro: None,
            macro_depth: 0,
            key_budget: 0,
            confirmations: std::collections::VecDeque::new(),
            take_op_motion_count: None,
            effects: Vec::new(),
        }
    }

    /// The buffer text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The cursor char offset.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Moves the cursor (clamped; goal column resynced). For shell
    /// clicks/taps — key-driven movement maintains goal state itself.
    pub fn set_cursor(&mut self, pos: usize) {
        let chars = to_chars(&self.text);
        self.cursor = clamp_normal_cursor(&chars, pos);
        self.motion_ctx.goal_column = GoalColumn::Column(col_of(&chars, self.cursor));
    }

    /// The current mode.
    pub fn mode(&self) -> crate::Mode {
        self.mode
    }

    /// Whether the buffer has unsaved changes (key-driven edits set
    /// this; `:w` effects clear it via [`Self::mark_saved`]).
    pub fn modified(&self) -> bool {
        self.modified
    }

    /// Marks the buffer clean (the shell calls this after a successful
    /// write effect).
    pub fn mark_saved(&mut self) {
        self.modified = false;
    }

    /// Marks the buffer dirty (e.g. a write failed in the shell).
    pub fn mark_modified(&mut self) {
        self.modified = true;
    }

    /// Sets the current file name (`%` register, `:e %`).
    pub fn set_filename(&mut self, name: impl Into<String>) {
        let name = name.into();
        self.registers.set_filename(name.clone());
        self.filename = Some(name);
    }

    /// Sets the `>`/`<` shift width in columns (Vim default 8).
    pub fn set_shiftwidth(&mut self, n: usize) {
        self.shiftwidth = n.max(1);
    }

    /// Sets the full-page line count for `<C-F>`/`<C-B>` (half-page
    /// `<C-D>`/`<C-U>` use half of it). Default 10.
    pub fn set_page_lines(&mut self, n: usize) {
        self.page_lines = n.max(2);
    }

    /// Sets the `commentstring` used by `gcc`/`gc{motion}`/visual
    /// `gc` (#98), e.g. `"// %s"` (the default) or `"/* %s */"`. The
    /// shell passes the buffer language's comment token here.
    pub fn set_commentstring(&mut self, s: impl Into<String>) {
        self.commentstring = s.into();
    }

    /// The current `commentstring` value.
    pub fn commentstring(&self) -> &str {
        &self.commentstring
    }

    /// The registers (clipboard=unnamedplus lives here).
    pub fn registers(&self) -> &Registers {
        &self.registers
    }

    /// Mutable registers (e.g. flip `unnamedplus`).
    pub fn registers_mut(&mut self) -> &mut Registers {
        &mut self.registers
    }

    /// The search state (pattern, direction, highlight, history).
    pub fn search(&self) -> &SearchState {
        &self.search
    }

    /// Mutable search state (e.g. change options from `:set` handling
    /// in the shell / #96 config layer).
    pub fn search_mut(&mut self) -> &mut SearchState {
        &mut self.search
    }

    /// The pending operator, for the shell's status line (`showcmd`).
    pub fn pending_operator(&self) -> Option<Operator> {
        self.pending_operator.as_ref().map(|c| c.op)
    }

    /// The count currently being typed, if any (status line).
    pub fn typed_count(&self) -> Option<usize> {
        self.count
            .or(self.op_count)
            .and_then(NonZeroUsize::new)
            .map(NonZeroUsize::get)
    }

    /// The in-progress `/`/`?` prompt, for the shell's cmdline.
    pub fn search_input(&self) -> Option<(SearchDirection, &str)> {
        self.pending_search
            .as_ref()
            .map(|s| (s.dir, s.buf.as_str()))
    }

    /// The incsearch preview match while typing a search pattern.
    pub fn incsearch_preview(&self) -> Option<(usize, usize)> {
        let input = self.pending_search.as_ref()?;
        if !self.search.options().incsearch || input.buf.is_empty() {
            return None;
        }
        self.search
            .incsearch_match(&self.text, input.origin, &input.buf, input.dir)
    }

    /// The in-progress `:` prompt text, for the shell's cmdline.
    pub fn ex_input(&self) -> Option<&str> {
        self.pending_ex.as_deref()
    }

    /// Queues answers for upcoming `:s///c` confirmations, consumed in
    /// order (exhausted queue declines). The shell's interactive
    /// confirmer can call `execute_ex` directly instead; this serves
    /// scripted/replay use.
    pub fn queue_substitute_confirmations(&mut self, answers: impl IntoIterator<Item = bool>) {
        self.confirmations.extend(answers);
    }

    /// The visual selection as per-segment ranges for the editor's
    /// multi-cursor model (see `visual` module docs). Empty when not
    /// in a visual mode.
    pub fn visual_selections(&self) -> Vec<std::ops::Range<usize>> {
        match (&self.visual, self.mode) {
            (Some(v), crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock) => {
                v.selections(&self.text, self.cursor)
            }
            _ => Vec::new(),
        }
    }

    /// Feeds a notation string (`"dw"`, `"ciwbye<Esc>"`, `"<C-V>jld"`,
    /// `"2/pat<CR>"`, `":%s/a/b/g<CR>"`). Returns effects produced.
    pub fn feed(&mut self, notation: &str) -> Vec<VimEffect> {
        let keys = parse_keys(notation);
        self.feed_keys(keys)
    }

    /// Feeds parsed keys. Returns effects produced.
    pub fn feed_keys(&mut self, keys: Vec<Key>) -> Vec<VimEffect> {
        self.key_budget = 100_000;
        for key in keys {
            self.feed_key_inner(key);
            if self.key_budget == 0 {
                break;
            }
        }
        std::mem::take(&mut self.effects)
    }

    /// Feeds one key. Returns effects produced by this key.
    pub fn feed_key(&mut self, key: Key) -> Vec<VimEffect> {
        self.key_budget = 100_000;
        self.feed_key_inner(key);
        std::mem::take(&mut self.effects)
    }

    fn feed_key_inner(&mut self, key: Key) {
        if self.key_budget == 0 {
            return;
        }
        self.key_budget -= 1;
        // Macro recording captures typed keys (not playback, not the
        // `q` that stops it — handled in the dispatch below by
        // checking before appending there). We approximate Vim here:
        // record every key except the terminating `q` in Normal mode
        // with nothing pending.
        let recording_terminates = self.recording.is_some()
            && self.macro_depth == 0
            && self.mode == crate::Mode::Normal
            && key == Key::Char('q')
            && self.pending_search.is_none()
            && self.pending_ex.is_none()
            && self.insert_session.is_none();
        if self.recording.is_some() && self.macro_depth == 0 && !recording_terminates {
            if let Some(reg) = self.recording {
                let buf = self.macros.entry(reg).or_default();
                buf.push(key);
            }
        }
        self.dispatch(key);
    }

    fn dispatch(&mut self, key: Key) {
        // Cmdline-ish pending inputs first.
        if self.pending_search.is_some() {
            self.dispatch_search_input(key);
            return;
        }
        if self.pending_ex.is_some() {
            self.dispatch_ex_input(key);
            return;
        }
        match self.mode {
            crate::Mode::Insert | crate::Mode::Replace => self.dispatch_insert(key),
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock => {
                self.dispatch_visual(key)
            }
            crate::Mode::Normal => self.dispatch_normal(key),
        }
    }

    // -- search / ex cmdline inputs ------------------------------------

    fn dispatch_search_input(&mut self, key: Key) {
        let mut input = self.pending_search.take().unwrap();
        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.cursor = input.origin;
                self.sync_goal();
                // pending dropped (cancel)
            }
            Key::Enter => {
                let dir = input.dir;
                let count = input.count.unwrap_or(1);
                let pat = std::mem::take(&mut input.buf);
                if pat.is_empty() {
                    // Empty pattern: reuse the previous one (Vim).
                    if let Some(m) = self.search.next_dir(&self.text, input.origin, dir, count) {
                        self.cursor = m.0;
                    }
                } else {
                    match self.search.set_pattern(&pat, dir) {
                        Ok(()) => {
                            self.registers.set_search_text(pat.clone());
                            let preview = if self.search.options().incsearch && count == 1 {
                                self.search
                                    .incsearch_match(&self.text, input.origin, &pat, dir)
                            } else {
                                None
                            };
                            let found = preview.or_else(|| {
                                self.search.next_dir(&self.text, input.origin, dir, count)
                            });
                            match found {
                                Some((start, _)) => {
                                    self.cursor = start;
                                    self.sync_goal();
                                }
                                None => {
                                    self.effects.push(VimEffect::Message(format!(
                                        "E486: Pattern not found: {pat}"
                                    )));
                                    self.cursor = input.origin;
                                    self.sync_goal();
                                }
                            }
                        }
                        Err(e) => {
                            self.effects.push(VimEffect::Message(e));
                            self.cursor = input.origin;
                            self.sync_goal();
                        }
                    }
                }
            }
            Key::Backspace => {
                input.buf.pop();
                self.cursor = input.origin;
                self.sync_goal();
                self.pending_search = Some(input);
            }
            Key::Char(c) => {
                input.buf.push(c);
                if self.search.options().incsearch {
                    if let Some((start, _)) =
                        self.search
                            .incsearch_match(&self.text, input.origin, &input.buf, input.dir)
                    {
                        // Preview moves the cursor; origin is kept for
                        // cancel/accept math. Zero-width guard: incsearch
                        // match at origin is fine.
                        self.cursor = start;
                    }
                }
                self.pending_search = Some(input);
            }
            Key::Tab => {
                // No cmdline completion in the core; ignore.
                self.pending_search = Some(input);
            }
            Key::Ctrl(_) => {
                self.pending_search = Some(input);
            }
        }
    }

    fn dispatch_ex_input(&mut self, key: Key) {
        let mut buf = self.pending_ex.take().unwrap();
        match key {
            Key::Esc | Key::Ctrl('c') => {}
            Key::Enter => {
                self.run_ex(&buf);
            }
            Key::Backspace => {
                buf.pop();
                self.pending_ex = Some(buf);
            }
            Key::Char(c) => {
                buf.push(c);
                self.pending_ex = Some(buf);
            }
            Key::Tab | Key::Ctrl(_) => {
                self.pending_ex = Some(buf);
            }
        }
    }

    fn run_ex(&mut self, input: &str) {
        let cmd = match parse_ex(input) {
            Ok(c) => c,
            Err(e) => {
                self.effects.push(VimEffect::Message(e));
                return;
            }
        };
        let pre_text = self.text.clone();
        let pre_cursor = self.cursor;
        let ctx = ExContext {
            filename: self.filename.as_deref(),
            modified: self.modified,
            last_substitute: self.last_substitute.as_deref(),
        };
        let mut confirmations = std::mem::take(&mut self.confirmations);
        let out = {
            let mut confirmer =
                |_: usize, _: &str, _: &str| confirmations.pop_front().unwrap_or(false);
            execute_ex(
                &self.text,
                self.cursor,
                &mut self.search,
                &cmd,
                &ctx,
                &mut confirmer,
            )
        };
        self.confirmations = confirmations;
        self.registers
            .set_search_text(self.search.pattern().to_string());
        if out.text != pre_text {
            self.push_undo_snapshot(pre_text, pre_cursor);
            self.text = out.text;
            self.modified = true;
        }
        self.cursor = out.cursor;
        self.sync_goal();
        if let Some(body) = &out.last_substitute {
            self.last_substitute = Some(body.clone());
        }
        for fx in &out.effects {
            match fx {
                ExEffect::ClearHighlight => {}
                other => self.effects.push(VimEffect::from(other)),
            }
        }
        if matches!(
            out.effects.first(),
            Some(ExEffect::Write { .. } | ExEffect::WriteQuit { .. })
        ) {
            self.modified = false;
        }
        if let Some(msg) = out.message {
            self.effects.push(VimEffect::Message(msg));
        }
    }

    // -- insert / replace ------------------------------------------------

    fn dispatch_insert(&mut self, key: Key) {
        match key {
            Key::Esc | Key::Ctrl('c') => self.leave_insert(),
            Key::Enter => {
                self.insert_char('\n', key);
            }
            Key::Backspace => {
                if let Some(session) = &mut self.insert_session {
                    if session.block.is_some() {
                        if let Some(b) = &mut session.block {
                            b.typed.pop();
                        }
                        if let Some(d) = &mut session.dot {
                            d.insert.pop();
                        }
                        return;
                    }
                }
                if self.cursor > 0 {
                    let mut chars = to_chars(&self.text);
                    chars.remove(self.cursor - 1);
                    self.text = chars.iter().collect();
                    self.cursor -= 1;
                }
                self.note_insert_key(key);
            }
            Key::Char(c) => self.insert_char(c, key),
            Key::Tab => self.insert_char('\t', key),
            Key::Ctrl(_) => {
                // Shell keys (completion etc.) are not core-inserted.
            }
        }
    }

    fn insert_char(&mut self, c: char, key: Key) {
        // Block-insert sessions accumulate instead of editing.
        let is_block = self
            .insert_session
            .as_ref()
            .map(|s| s.block.is_some())
            .unwrap_or(false);
        if is_block {
            if let Some(session) = &mut self.insert_session {
                if let Some(b) = &mut session.block {
                    b.typed.push(c);
                }
                if let Some(d) = &mut session.dot {
                    d.insert.push(c);
                }
            }
            return;
        }
        if self.mode == crate::Mode::Replace {
            let mut chars = to_chars(&self.text);
            if self.cursor < chars.len() {
                chars[self.cursor] = c;
            } else {
                chars.push(c);
            }
            self.text = chars.iter().collect();
            self.cursor += 1;
            self.note_insert_key(key);
            return;
        }
        let mut chars = to_chars(&self.text);
        let at = self.cursor.min(chars.len());
        chars.insert(at, c);
        self.text = chars.iter().collect();
        self.cursor = at + 1;
        self.note_insert_key(key);
    }

    fn note_insert_key(&mut self, key: Key) {
        if let Some(session) = &mut self.insert_session {
            if let Some(d) = &mut session.dot {
                d.insert.push_str(&key.notation());
            }
        }
    }

    fn leave_insert(&mut self) {
        let Some(mut session) = self.insert_session.take() else {
            self.mode = crate::Mode::Normal;
            return;
        };
        let was_replace = self.mode == crate::Mode::Replace;
        if let Some(block) = &session.block {
            self.apply_block_insert(block);
            if self.text != session.undo_snapshot.0 {
                self.push_undo_snapshot_taken(session.undo_snapshot.clone());
                self.modified = true;
            }
            self.mode = crate::Mode::Normal;
            self.cursor = clamp_normal_cursor(&to_chars(&self.text), self.cursor);
            self.sync_goal();
            return;
        }
        // Count repetition (`3i...<Esc>`): repeat the typed segment.
        if session.repeat > 1 && !was_replace {
            let chars_before: Vec<char> = session.undo_snapshot.0.chars().collect();
            let _ = chars_before;
            let start = session.insert_start.min(self.cursor);
            if self.cursor > start {
                let segment: String = self
                    .text
                    .chars()
                    .skip(start)
                    .take(self.cursor - start)
                    .collect();
                let extra = segment.repeat(session.repeat - 1);
                let extra_chars: Vec<char> = extra.chars().collect();
                let mut chars = to_chars(&self.text);
                let extra_len = extra_chars.len();
                for (i, ch) in extra_chars.into_iter().enumerate() {
                    chars.insert(self.cursor + i, ch);
                }
                self.text = chars.iter().collect();
                self.cursor += extra_len;
            }
        }
        let changed = self.text != session.undo_snapshot.0;
        if changed {
            self.push_undo_snapshot_taken(session.undo_snapshot.clone());
            self.modified = true;
        }
        if let Some(mut dot) = session.dot.take() {
            dot.enter_insert = true;
            self.last_change = Some(dot);
        }
        self.mode = crate::Mode::Normal;
        // Vim steps the cursor back one char on leaving Insert.
        let chars = to_chars(&self.text);
        let ls = line_start(&chars, self.cursor);
        if self.cursor > ls {
            self.cursor -= 1;
        }
        self.cursor = clamp_normal_cursor(&chars, self.cursor);
        self.sync_goal();
    }

    fn apply_block_insert(&mut self, block: &BlockInsert) {
        let mut chars = to_chars(&self.text);
        let typed: Vec<char> = block.typed.chars().collect();
        for &li in block.lines.iter().rev() {
            let ranges = line_ranges(&chars);
            if li >= ranges.len() {
                continue;
            }
            let (ls, mut le) = ranges[li];
            let mut at = (ls + block.column).min(le);
            if block.column > le - ls {
                // Pad short lines with spaces up to the block column.
                while le - ls < block.column {
                    chars.insert(le, ' ');
                    le += 1;
                }
                at = ls + block.column;
            }
            for (i, ch) in typed.iter().enumerate() {
                chars.insert(at + i, *ch);
            }
        }
        self.text = chars.iter().collect();
    }

    fn start_insert_session(&mut self, dot: Option<DotChange>, insert_start: usize, repeat: usize) {
        self.insert_session = Some(InsertSession {
            dot,
            undo_snapshot: (self.text.clone(), self.cursor),
            insert_start,
            repeat,
            block: None,
        });
        self.mode = crate::Mode::Insert;
    }

    // -- normal mode ------------------------------------------------------

    fn dispatch_normal(&mut self, key: Key) {
        // Macro register selection.
        if let Some(kind) = self.pending_macro.take() {
            if let Key::Char(reg) = key {
                match kind {
                    MacroKind::Record => {
                        self.recording = Some(reg);
                        self.macros.insert(reg, Vec::new());
                    }
                    MacroKind::Play => self.play_macro(reg),
                }
            }
            return;
        }
        // Register name selection.
        if self.pending_register_name {
            self.pending_register_name = false;
            if let Key::Char(c) = key {
                match RegisterName::from_char(c) {
                    Some(name) => {
                        let prefix = format!("\"{c}");
                        self.register_prefix = Some((name, prefix));
                    }
                    None => self.effects.push(VimEffect::Message(format!(
                        "E354: Invalid register name: '{c}'"
                    ))),
                }
            }
            return;
        }
        // Pending find target char.
        if let Some(find) = self.pending_find.take() {
            match key {
                Key::Char(c) => {
                    let motion = match find.kind {
                        FindOf::ToNext => Motion::FindChar(c),
                        FindOf::ToPrev => Motion::FindCharBackward(c),
                        FindOf::TillNext => Motion::TillChar(c),
                        FindOf::TillPrev => Motion::TillCharBackward(c),
                    };
                    let spec = MotionSpec {
                        motion,
                        count: find.motion_count.and_then(NonZeroUsize::new),
                    };
                    match find.commentary {
                        Some(ctx) => self.complete_commentary_motion(spec, ctx),
                        None => {
                            self.pending_operator = find.op;
                            self.complete_motion(spec);
                        }
                    }
                }
                Key::Esc | Key::Ctrl('c') => {
                    self.cancel_pending();
                }
                _ => self.cancel_pending(),
            }
            return;
        }
        // Pending text object second char.
        if let Some((outer, op, motion_count)) = self.pending_textobj.take() {
            match key {
                Key::Char(c) => {
                    let mut buf = String::new();
                    buf.push(if outer { 'a' } else { 'i' });
                    buf.push(c);
                    match TextObjectSpec::parse(&buf) {
                        Some((spec, _)) => {
                            self.pending_operator = op;
                            self.take_op_motion_count = motion_count;
                            self.complete_text_object(spec);
                            self.take_op_motion_count = None;
                        }
                        None => self.cancel_pending(),
                    }
                }
                _ => self.cancel_pending(),
            }
            return;
        }
        // Pending commentary text-object second char (`gci…`).
        if let Some((outer, ctx, motion_count)) = self.pending_commentary_textobj.take() {
            match key {
                Key::Char(c) => {
                    let mut buf = String::new();
                    buf.push(if outer { 'a' } else { 'i' });
                    buf.push(c);
                    match TextObjectSpec::parse(&buf) {
                        Some((spec, _)) => {
                            self.complete_commentary_text_object(spec, ctx, motion_count)
                        }
                        None => self.cancel_pending(),
                    }
                }
                _ => self.cancel_pending(),
            }
            return;
        }
        // Pending surround alias (`gsa`/`gsd`/`gsr`, #98): the `s`
        // after `g` set the flag; this key picks the gesture, which
        // then rides the pending-operator machinery like `ys`/`ds`/`cs`.
        if self.pending_gs_surround {
            self.pending_gs_surround = false;
            let gesture = match key {
                Key::Char('a') => Some((Operator::Yank, SurroundState::Add)),
                Key::Char('d') => Some((Operator::Delete, SurroundState::DeleteAwaitChar)),
                Key::Char('r') => Some((Operator::Change, SurroundState::ChangeAwaitOld)),
                _ => None,
            };
            match gesture {
                Some((op, surround)) => {
                    let (prefix, register) = self.take_register();
                    let op_count = self.count.take();
                    self.pending_operator = Some(OpCtx {
                        op,
                        op_count,
                        register,
                        prefix_keys: prefix,
                        surround: Some(surround),
                    });
                }
                None => self.cancel_pending(),
            }
            return;
        }
        // Pending `g` prefix.
        if self.pending_g {
            self.dispatch_g_normal(key);
            return;
        }
        // Pending commentary operator (`gc…`): doubled `gcc`, a
        // motion, a text object, or a find motion.
        if let Some(ctx) = self.pending_commentary.take() {
            match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.cancel_pending();
                }
                Key::Char(c) if c.is_ascii_digit() && (self.count.is_some() || c != '0') => {
                    self.pending_commentary = Some(ctx);
                    self.push_count_digit(c);
                }
                Key::Char('c') => {
                    let total = multiply_counts(ctx.op_count, self.count.take()).unwrap_or(1);
                    let range = linewise_range(&self.text, self.cursor, total);
                    let chars = to_chars(&self.text);
                    let first = line_of(&chars, range.start);
                    let last = line_of(&chars, range.end.min(chars.len()));
                    self.do_commentary(ctx, first, last, "gcc".into());
                }
                Key::Char('g') => {
                    self.pending_commentary = Some(ctx);
                    self.pending_g = true;
                }
                Key::Char('i') | Key::Char('a') => {
                    self.pending_commentary_textobj =
                        Some((key == Key::Char('a'), ctx, self.count.take()));
                }
                Key::Char('f') | Key::Char('F') | Key::Char('t') | Key::Char('T') => {
                    let kind = match key {
                        Key::Char('f') => FindOf::ToNext,
                        Key::Char('F') => FindOf::ToPrev,
                        Key::Char('t') => FindOf::TillNext,
                        _ => FindOf::TillPrev,
                    };
                    self.pending_find = Some(PendingFind {
                        kind,
                        op: None,
                        motion_count: self.count.take(),
                        commentary: Some(ctx),
                    });
                }
                Key::Char(c) => match parse_motion(&c.to_string()) {
                    Some(mut spec) => {
                        spec.count = self.count.take().and_then(NonZeroUsize::new);
                        self.complete_commentary_motion(spec, ctx);
                    }
                    None => self.cancel_pending(),
                },
                _ => {
                    self.cancel_pending();
                }
            }
            return;
        }
        // Pending replace char.
        if self.pending_replace {
            self.pending_replace = false;
            if let Key::Char(c) = key {
                self.do_replace_char(c);
            }
            return;
        }
        // Page-scroll keys work with a pending operator too (d<C-D>).
        match key {
            Key::Ctrl('d') => return self.do_page(true),
            Key::Ctrl('u') => return self.do_page(false),
            Key::Ctrl('f') => return self.do_page_full(true),
            Key::Ctrl('b') => return self.do_page_full(false),
            Key::Ctrl('v') => return self.enter_visual(VisualKind::Block),
            _ => {}
        }
        // Operator-pending mode.
        if self.pending_operator.is_some() {
            self.dispatch_operator_pending(key);
            return;
        }

        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.cancel_pending();
            }
            Key::Ctrl('r') => {
                self.count = None;
                self.do_redo();
            }
            Key::Ctrl('d') => self.do_page(true),
            Key::Ctrl('u') => self.do_page(false),
            Key::Ctrl('f') => self.do_page_full(true),
            Key::Ctrl('b') => self.do_page_full(false),
            Key::Char(c) => self.dispatch_normal_char(c),
            _ => {}
        }
    }

    // `take_op_motion_count` is a scratch slot used to pass the motion
    // count into complete_text_object without widening every signature.
    // (Field declared via the struct literal below through a wrapper.)

    fn dispatch_normal_char(&mut self, c: char) {
        // Count digits (a leading 0 is the LineStart motion).
        if c.is_ascii_digit() && (self.count.is_some() || c != '0') {
            self.push_count_digit(c);
            return;
        }
        if self.recording.is_some() && c == 'q' {
            // Terminating q (we did not record it).
            self.recording = None;
            self.cancel_pending_counts();
            return;
        }
        match c {
            '"' => {
                self.pending_register_name = true;
            }
            'q' => {
                if self.recording.is_none() {
                    self.pending_macro = Some(MacroKind::Record);
                }
            }
            '@' => {
                self.pending_macro = Some(MacroKind::Play);
            }
            'g' => {
                self.pending_g = true;
            }
            'f' | 'F' | 't' | 'T' => {
                let kind = match c {
                    'f' => FindOf::ToNext,
                    'F' => FindOf::ToPrev,
                    't' => FindOf::TillNext,
                    _ => FindOf::TillPrev,
                };
                self.pending_find = Some(PendingFind {
                    kind,
                    op: None,
                    motion_count: self.count.take(),
                    commentary: None,
                });
            }
            'd' | 'c' | 'y' | '>' | '<' | '=' | '~' => {
                if c == '~' {
                    // Normal-mode `~` toggles case on chars (not an
                    // operator in Normal mode).
                    self.do_toggle_chars();
                    return;
                }
                let op = Operator::from_char(c).unwrap();
                self.begin_operator(op);
            }
            'v' => {
                self.enter_visual(VisualKind::Char);
            }
            'V' => {
                self.enter_visual(VisualKind::Line);
            }
            'i' => self.enter_insert_simple(InsertEntry::BeforeCursor),
            'a' => self.enter_insert_simple(InsertEntry::AfterCursor),
            'I' => self.enter_insert_simple(InsertEntry::FirstNonBlank),
            'A' => self.enter_insert_simple(InsertEntry::EndOfLine),
            'o' => self.enter_insert_simple(InsertEntry::NewLineBelow),
            'O' => self.enter_insert_simple(InsertEntry::NewLineAbove),
            'R' => {
                let count = self.count.take();
                let dot = DotChange {
                    prefix: self.take_register_prefix(),
                    count,
                    body: "R".into(),
                    insert: String::new(),
                    enter_insert: true,
                };
                self.start_insert_session(Some(dot), self.cursor, 1);
                self.mode = crate::Mode::Replace;
            }
            'x' => self.do_x(false),
            'X' => self.do_x(true),
            's' => self.do_substitute_char(),
            'S' => self.do_change_lines(),
            'D' => self.do_dollar_change(false),
            'C' => self.do_dollar_change(true),
            'Y' => self.do_yank_lines(),
            'p' => self.do_put(true),
            'P' => self.do_put(false),
            'u' => {
                self.count = None;
                self.do_undo();
            }
            '.' => self.do_dot(),
            'r' => {
                self.pending_replace = true;
            }
            'J' => self.do_join(false),
            ':' => {
                self.pending_ex = Some(String::new());
            }
            '/' => self.begin_search(SearchDirection::Forward),
            '?' => self.begin_search(SearchDirection::Backward),
            'n' => self.do_search_repeat(false),
            'N' => self.do_search_repeat(true),
            '*' => self.do_word_search(true, SearchDirection::Forward),
            '#' => self.do_word_search(true, SearchDirection::Backward),
            _ => {
                if let Some(spec) = parse_motion(&format!("{}{c}", self.count_prefix())) {
                    let motion_count = self.count.take();
                    let _ = motion_count;
                    self.complete_motion(spec);
                } else {
                    self.cancel_pending_counts();
                }
            }
        }
    }

    fn dispatch_g_normal(&mut self, key: Key) {
        self.pending_g = false;
        let Key::Char(c) = key else {
            self.cancel_pending();
            return;
        };
        // Commentary `gcgg`/`gcge` motions (pending `gc` operator).
        if let Some(ctx) = self.pending_commentary.take() {
            match c {
                'g' | 'e' | 'E' => {
                    let motion = match c {
                        'g' => Motion::FirstLine,
                        'e' => Motion::WordEndBackward,
                        _ => Motion::WordEndBackwardBig,
                    };
                    let spec = MotionSpec {
                        motion,
                        count: self.count.take().and_then(NonZeroUsize::new),
                    };
                    self.complete_commentary_motion(spec, ctx);
                }
                _ => self.cancel_pending(),
            }
            return;
        }
        // Commentary operator `gc` when no operator is pending (#98).
        if self.pending_operator.is_none() && c == 'c' {
            self.pending_commentary = Some(CommentCtx {
                op_count: self.count.take(),
                prefix: self.take_register_prefix(),
            });
            return;
        }
        // Operator `g~`/`gu`/`gU` when no operator is pending.
        if self.pending_operator.is_none() && matches!(c, '~' | 'u' | 'U') {
            let op = match c {
                '~' => Operator::ToggleCase,
                'u' => Operator::Lowercase,
                _ => Operator::Uppercase,
            };
            self.begin_operator(op);
            return;
        }
        match c {
            'g' => {
                let spec = MotionSpec {
                    motion: Motion::FirstLine,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            'e' | 'E' => {
                let motion = if c == 'e' {
                    Motion::WordEndBackward
                } else {
                    Motion::WordEndBackwardBig
                };
                let spec = MotionSpec {
                    motion,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            'v' => {
                self.count = None;
                self.do_gv();
            }
            '*' => self.do_word_search(false, SearchDirection::Forward),
            '#' => self.do_word_search(false, SearchDirection::Backward),
            's' => {
                // Surround aliases `gsa`/`gsd`/`gsr` (#98), only
                // with no operator already pending.
                if self.pending_operator.is_none() {
                    self.pending_gs_surround = true;
                } else {
                    self.cancel_pending();
                }
            }
            'J' => self.do_join(true),
            'U' | 'u' | '~' => {
                // Reached only with an operator pending (handled
                // above otherwise): `dgu`-style is not a Vim form;
                // cancel.
                self.cancel_pending();
            }
            _ => self.cancel_pending(),
        }
    }

    fn dispatch_operator_pending(&mut self, key: Key) {
        // Surround gestures awaiting their delimiter character
        // consume any character key literally (`ys…{char}`,
        // `ds{char}`, `cs{old}{new}`).
        let awaiting_delimiter = matches!(
            self.pending_operator
                .as_ref()
                .and_then(|o| o.surround.as_ref()),
            Some(
                SurroundState::AddAwaitChar { .. }
                    | SurroundState::DeleteAwaitChar
                    | SurroundState::ChangeAwaitOld
                    | SurroundState::ChangeAwaitNew { .. }
            )
        );
        if awaiting_delimiter {
            match key {
                Key::Char(c) => self.complete_surround_char(c),
                _ => self.cancel_pending(),
            }
            return;
        }
        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.cancel_pending();
            }
            Key::Char(c) if c.is_ascii_digit() && (self.count.is_some() || c != '0') => {
                self.push_count_digit(c);
            }
            Key::Char('g') => {
                self.pending_g = true;
            }
            Key::Char('f') | Key::Char('F') | Key::Char('t') | Key::Char('T') => {
                let kind = match key {
                    Key::Char('f') => FindOf::ToNext,
                    Key::Char('F') => FindOf::ToPrev,
                    Key::Char('t') => FindOf::TillNext,
                    _ => FindOf::TillPrev,
                };
                let op = self.pending_operator.take();
                self.pending_find = Some(PendingFind {
                    kind,
                    op,
                    motion_count: self.count.take(),
                    commentary: None,
                });
            }
            Key::Char('i') | Key::Char('a') => {
                let op = self.pending_operator.take();
                self.pending_textobj = Some((key == Key::Char('a'), op, self.count.take()));
            }
            // vim-surround entry points: `ys` (add), `ds` (delete),
            // `cs` (change) ride on the pending operator. With a
            // surround already in flight (`yss`, `ysS`) the guard
            // falls through to the motion arm's linewise handling.
            Key::Char('s')
                if self
                    .pending_operator
                    .as_ref()
                    .is_some_and(|o| o.surround.is_none()) =>
            {
                let surround = match self.pending_operator.as_ref().unwrap().op {
                    Operator::Yank => Some(SurroundState::Add),
                    Operator::Delete => Some(SurroundState::DeleteAwaitChar),
                    Operator::Change => Some(SurroundState::ChangeAwaitOld),
                    _ => None,
                };
                match surround {
                    Some(state) => {
                        if let Some(ctx) = &mut self.pending_operator {
                            ctx.surround = Some(state);
                        }
                    }
                    None => self.cancel_pending(),
                }
            }
            Key::Char(c) => {
                // `yss`/`ysS`: surround whole line(s) (vim-surround).
                let op_ctx = self.pending_operator.clone().unwrap();
                if matches!(op_ctx.surround, Some(SurroundState::Add)) && (c == 's' || c == 'S') {
                    let motion_count = self.count.take();
                    let total = multiply_counts(op_ctx.op_count, motion_count).unwrap_or(1);
                    let range = linewise_range(&self.text, self.cursor, total);
                    let motion_digits = motion_count.map(|n| n.to_string()).unwrap_or_default();
                    let body_after = format!("ys{motion_digits}{c}");
                    if let Some(ctx) = &mut self.pending_operator {
                        ctx.surround = Some(SurroundState::AddAwaitChar { range, body_after });
                    }
                    return;
                }
                // Doubled operator?
                if is_doubled(op_ctx.op, c) {
                    self.pending_operator = None;
                    let total = multiply_counts(op_ctx.op_count, self.count.take());
                    let range = linewise_range(&self.text, self.cursor, total.unwrap_or(1));
                    let body = format!("{}{}", op_ctx.op.keys(), op_ctx.op.char_key());
                    self.execute_operator(
                        op_ctx.op,
                        range,
                        op_ctx.register,
                        DotParts {
                            prefix: op_ctx.prefix_keys.clone(),
                            count: op_ctx.op_count,
                            body_after: body,
                        },
                    );
                    return;
                }
                let spec = MotionSpec {
                    motion: match parse_motion(&format!("{c}")) {
                        Some(s) => s.motion,
                        None => {
                            self.cancel_pending();
                            return;
                        }
                    },
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            _ => {
                self.cancel_pending();
            }
        }
    }

    // -- visual mode ------------------------------------------------------

    fn dispatch_visual(&mut self, key: Key) {
        if self.pending_register_name {
            self.pending_register_name = false;
            if let Key::Char(c) = key {
                if let Some(name) = RegisterName::from_char(c) {
                    self.register_prefix = Some((name, format!("\"{c}")));
                }
            }
            return;
        }
        // Pending visual surround target (`S{char}` / `gsa{char}`,
        // #98): any character key is the delimiter; other keys just
        // clear the pending state, staying in visual (mirrors the
        // text-object pending behaviour below).
        if self.pending_visual_surround {
            self.pending_visual_surround = false;
            if let Key::Char(c) = key {
                self.do_visual_surround(c);
            }
            return;
        }
        if self.pending_gs_visual {
            self.pending_gs_visual = false;
            if key == Key::Char('a') {
                self.pending_visual_surround = true;
            }
            return;
        }
        // Pending inputs shared with Normal: find chars, text objects, g.
        if let Some(find) = self.pending_find.take() {
            match key {
                Key::Char(c) => {
                    let motion = match find.kind {
                        FindOf::ToNext => Motion::FindChar(c),
                        FindOf::ToPrev => Motion::FindCharBackward(c),
                        FindOf::TillNext => Motion::TillChar(c),
                        FindOf::TillPrev => Motion::TillCharBackward(c),
                    };
                    let spec = MotionSpec {
                        motion,
                        count: find.motion_count.and_then(NonZeroUsize::new),
                    };
                    self.complete_motion(spec);
                }
                _ => self.cancel_visual_pending(),
            }
            return;
        }
        if let Some((outer, _, motion_count)) = self.pending_textobj.take() {
            if let Key::Char(c) = key {
                let mut buf = String::new();
                buf.push(if outer { 'a' } else { 'i' });
                buf.push(c);
                if let Some((spec, _)) = TextObjectSpec::parse(&buf) {
                    self.take_op_motion_count = motion_count;
                    self.select_text_object(spec);
                    self.take_op_motion_count = None;
                }
            }
            return;
        }
        if self.pending_g {
            self.pending_g = false;
            if let Key::Char(c) = key {
                match c {
                    'g' => {
                        let spec = MotionSpec {
                            motion: Motion::FirstLine,
                            count: self.count.take().and_then(NonZeroUsize::new),
                        };
                        self.complete_motion(spec);
                    }
                    'e' | 'E' => {
                        let motion = if c == 'e' {
                            Motion::WordEndBackward
                        } else {
                            Motion::WordEndBackwardBig
                        };
                        let spec = MotionSpec {
                            motion,
                            count: self.count.take().and_then(NonZeroUsize::new),
                        };
                        self.complete_motion(spec);
                    }
                    'v' => {
                        self.count = None;
                        self.do_gv();
                    }
                    'c' => {
                        self.do_visual_commentary();
                    }
                    's' => {
                        // Visual surround alias `gsa` (#98): await `a`.
                        self.pending_gs_visual = true;
                    }
                    _ => self.cancel_visual_pending(),
                }
            }
            return;
        }

        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.exit_visual();
                self.pending_register_name = false;
                self.cancel_pending_counts();
            }
            Key::Ctrl('v') => {
                if let Some(v) = &mut self.visual {
                    v.kind = match v.kind {
                        VisualKind::Block => VisualKind::Char,
                        _ => VisualKind::Block,
                    };
                    v.to_eol = false;
                    self.mode = visual_mode_of(v.kind);
                }
            }
            Key::Char(c) if c.is_ascii_digit() && (self.count.is_some() || c != '0') => {
                self.push_count_digit(c);
            }
            Key::Char('"') => {
                self.pending_register_name = true;
                // Visual register prefix completes on next dispatch
                // through the normal-mode register path: reuse by
                // routing: set a flag consumed in dispatch_visual_char.
            }
            Key::Char(c) => self.dispatch_visual_char(c),
            _ => {}
        }
    }

    fn dispatch_visual_char(&mut self, c: char) {
        if self.pending_register_name {
            self.pending_register_name = false;
            if let Some(name) = RegisterName::from_char(c) {
                self.register_prefix = Some((name, format!("\"{c}")));
            }
            return;
        }
        match c {
            'v' => {
                if self.visual.map(|v| v.kind) == Some(VisualKind::Char) {
                    self.exit_visual();
                } else if let Some(v) = &mut self.visual {
                    v.kind = VisualKind::Char;
                    self.mode = crate::Mode::Visual;
                }
            }
            'V' => {
                if self.visual.map(|v| v.kind) == Some(VisualKind::Line) {
                    self.exit_visual();
                } else if let Some(v) = &mut self.visual {
                    v.kind = VisualKind::Line;
                    v.to_eol = false;
                    self.mode = crate::Mode::VisualLine;
                }
            }
            'o' => {
                if let Some(v) = &mut self.visual {
                    std::mem::swap(&mut v.anchor, &mut self.cursor);
                    self.sync_goal();
                }
            }
            'O' => {
                self.visual_swap_corner();
            }
            'd' | 'x' => self.do_visual_operator(Operator::Delete),
            'y' => self.do_visual_operator(Operator::Yank),
            'c' => self.do_visual_operator(Operator::Change),
            'S' => {
                // Visual surround (`S{char}`, #98): await the target.
                self.count = None;
                self.pending_visual_surround = true;
            }
            '>' => self.do_visual_operator(Operator::IndentRight),
            '<' => self.do_visual_operator(Operator::IndentLeft),
            'u' => self.do_visual_operator(Operator::Lowercase),
            'U' => self.do_visual_operator(Operator::Uppercase),
            '~' => self.do_visual_operator(Operator::ToggleCase),
            'g' => {
                self.pending_g = true;
            }
            'f' | 'F' | 't' | 'T' => {
                let kind = match c {
                    'f' => FindOf::ToNext,
                    'F' => FindOf::ToPrev,
                    't' => FindOf::TillNext,
                    _ => FindOf::TillPrev,
                };
                self.pending_find = Some(PendingFind {
                    kind,
                    op: None,
                    motion_count: self.count.take(),
                    commentary: None,
                });
            }
            'i' | 'a' => {
                self.pending_textobj = Some((c == 'a', None, self.count.take()));
            }
            'I' | 'A' => {
                self.do_visual_block_insert(c == 'A');
            }
            'p' => {
                // Visual put replaces the selection with register
                // content (Vim stores the replaced text in the
                // register too). Implemented as delete-then-put at the
                // selection start — good enough for replay fidelity
                // on the common yank-then-visual-paste idiom.
                self.do_visual_put();
            }
            ':' => {
                self.pending_ex = Some(String::new());
            }
            '/' => self.begin_search(SearchDirection::Forward),
            'n' | 'N' => {
                // In visual, Vim's n keeps the selection extending to
                // the next match. Approximate: move head to next match.
                self.do_search_repeat(c == 'N');
            }
            _ => {
                if let Some(spec) = parse_motion(&format!("{}{c}", self.count_prefix())) {
                    self.count = None;
                    self.complete_motion(spec);
                } else {
                    self.cancel_pending_counts();
                }
            }
        }
    }

    // -- completion helpers ------------------------------------------------

    fn complete_motion(&mut self, raw_spec: MotionSpec) {
        // Operator-pending?
        if let Some(op_ctx) = self.pending_operator.take() {
            // vim-surround add (`ys{motion}`): capture the range and
            // await the target delimiter instead of operating.
            if matches!(op_ctx.surround, Some(SurroundState::Add)) {
                let motion = raw_spec.motion;
                let motion_digits = raw_spec
                    .count
                    .map(|n| n.get().to_string())
                    .unwrap_or_default();
                let spec = effective_spec(raw_spec, op_ctx.op_count);
                let Some(mut range) =
                    range_for_motion(&self.text, self.cursor, spec, &mut self.motion_ctx)
                else {
                    self.cancel_pending_counts();
                    return;
                };
                // Motion-sourced ranges drop trailing blanks the way
                // the plugin does (`ys2w` wraps "hello there", not
                // "hello there "); text-object ranges (`ysaw`) keep
                // them, matching the corpus cases for both forms.
                if range.kind == RangeKind::Charwise {
                    let chars = to_chars(&self.text);
                    while range.end > range.start
                        && matches!(chars.get(range.end - 1), Some(' ' | '\t'))
                    {
                        range.end -= 1;
                    }
                }
                let body_after = format!("ys{}{}", motion_digits, motion_body_keys(motion));
                let mut op_ctx = op_ctx;
                op_ctx.surround = Some(SurroundState::AddAwaitChar { range, body_after });
                self.pending_operator = Some(op_ctx);
                return;
            }
            // Vim quirk: `cw`/`cW` behave like `ce`/`cE` (change to the
            // end of the word, not including following blanks), unlike
            // `dw` which deletes the trailing blanks too.
            let raw_spec = if op_ctx.op == Operator::Change {
                let motion = match raw_spec.motion {
                    Motion::WordForward => Motion::WordEndForward,
                    Motion::WordForwardBig => Motion::WordEndForwardBig,
                    m => m,
                };
                MotionSpec {
                    motion,
                    count: raw_spec.count,
                }
            } else {
                raw_spec
            };
            let spec = effective_spec(raw_spec, op_ctx.op_count);
            let Some(range) = range_for_motion(&self.text, self.cursor, spec, &mut self.motion_ctx)
            else {
                self.cancel_pending_counts();
                return;
            };
            let motion_count_digits = raw_spec
                .count
                .map(|n| n.get().to_string())
                .unwrap_or_default();
            let body_after = format!(
                "{}{}{}",
                op_ctx.op.keys(),
                motion_count_digits,
                motion_body_keys(spec.motion)
            );
            self.execute_operator(
                op_ctx.op,
                range,
                op_ctx.register,
                DotParts {
                    prefix: op_ctx.prefix_keys.clone(),
                    count: op_ctx.op_count,
                    body_after,
                },
            );
            return;
        }
        // Plain motion (Normal or visual head extension).
        let target = apply_motion(&self.text, self.cursor, raw_spec, &mut self.motion_ctx);
        if let Some(target) = target {
            self.cursor = target;
            if let Some(v) = &mut self.visual {
                if v.kind == VisualKind::Block {
                    match raw_spec.motion {
                        Motion::LineEnd => v.to_eol = true,
                        Motion::Left
                        | Motion::Right
                        | Motion::WordForward
                        | Motion::WordForwardBig
                        | Motion::WordBackward
                        | Motion::WordBackwardBig
                        | Motion::WordEndForward
                        | Motion::WordEndForwardBig
                        | Motion::WordEndBackward
                        | Motion::WordEndBackwardBig
                        | Motion::LineStart
                        | Motion::FirstNonBlank => v.to_eol = false,
                        _ => {}
                    }
                }
            }
        }
        self.clamp_cursor();
    }

    fn complete_text_object(&mut self, spec: TextObjectSpec) {
        if let Some(op_ctx) = self.pending_operator.take() {
            // vim-surround add (`ys{text-object}`): capture the range
            // and await the target delimiter, as for motions.
            if matches!(op_ctx.surround, Some(SurroundState::Add)) {
                let count =
                    multiply_counts(op_ctx.op_count, self.take_op_motion_count).unwrap_or(1);
                let Some(range) = range_for_text_object(&self.text, self.cursor, spec, count)
                else {
                    self.cancel_pending_counts();
                    return;
                };
                let motion_digits = self
                    .take_op_motion_count
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let body_after = format!("ys{}{}", motion_digits, text_object_keys(spec));
                let mut op_ctx = op_ctx;
                op_ctx.surround = Some(SurroundState::AddAwaitChar { range, body_after });
                self.pending_operator = Some(op_ctx);
                return;
            }
            let count = multiply_counts(op_ctx.op_count, self.take_op_motion_count).unwrap_or(1);
            let Some(range) = range_for_text_object(&self.text, self.cursor, spec, count) else {
                self.cancel_pending_counts();
                return;
            };
            let mut body_after = op_ctx.op.keys().to_string();
            if let Some(mc) = self.take_op_motion_count {
                body_after.push_str(&mc.to_string());
            }
            body_after.push_str(&text_object_keys(spec));
            let op = op_ctx.op;
            self.execute_operator(
                op,
                range,
                op_ctx.register,
                DotParts {
                    prefix: op_ctx.prefix_keys.clone(),
                    count: op_ctx.op_count,
                    body_after,
                },
            );
            if op == Operator::Yank && range.kind == RangeKind::Linewise {
                // Paragraph-object yank: cursor to the object start
                // (see `apply_operator_text_object`).
                let chars = to_chars(&self.text);
                self.cursor = clamp_normal_cursor(&chars, range.start);
            }
        }
    }

    /// Consumes the delimiter character of a surround gesture
    /// (`ys…{c}`, `ds{c}`, `cs{old}{c}`); `cs` takes two steps.
    fn complete_surround_char(&mut self, c: char) {
        let Some(op_ctx) = self.pending_operator.take() else {
            return;
        };
        match op_ctx.surround {
            Some(SurroundState::ChangeAwaitOld) => {
                let mut op_ctx = op_ctx;
                op_ctx.surround = Some(SurroundState::ChangeAwaitNew { old: c });
                self.pending_operator = Some(op_ctx);
            }
            Some(SurroundState::DeleteAwaitChar) => {
                let chars = to_chars(&self.text);
                let Some(pair) = surround_pair(&chars, self.cursor, c) else {
                    self.cancel_pending_counts();
                    return;
                };
                let (text, cursor) = delete_surround(&self.text, self.cursor, pair);
                self.finish_surround(
                    text,
                    cursor,
                    op_ctx.prefix_keys.clone(),
                    op_ctx.op_count,
                    format!("ds{c}"),
                );
            }
            Some(SurroundState::ChangeAwaitNew { old }) => {
                let chars = to_chars(&self.text);
                let Some(pair) = surround_pair(&chars, self.cursor, old) else {
                    self.cancel_pending_counts();
                    return;
                };
                let (text, cursor) = change_surround(&self.text, self.cursor, pair, c);
                self.finish_surround(
                    text,
                    cursor,
                    op_ctx.prefix_keys.clone(),
                    op_ctx.op_count,
                    format!("cs{old}{c}"),
                );
            }
            Some(SurroundState::AddAwaitChar { range, body_after }) => {
                let (text, cursor) = add_surround(&self.text, range.start, range.end, c);
                let body = format!("{body_after}{c}");
                self.finish_surround(
                    text,
                    cursor,
                    op_ctx.prefix_keys.clone(),
                    op_ctx.op_count,
                    body,
                );
            }
            _ => self.cancel_pending(),
        }
    }

    fn finish_surround(
        &mut self,
        new_text: String,
        new_cursor: usize,
        prefix: String,
        count: Option<usize>,
        body: String,
    ) {
        let changed = new_text != self.text;
        let pre = (self.text.clone(), self.cursor);
        self.text = new_text;
        self.cursor = new_cursor;
        if changed {
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
            self.last_change = Some(DotChange {
                prefix,
                count,
                body,
                insert: String::new(),
                enter_insert: false,
            });
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    fn complete_commentary_motion(&mut self, raw_spec: MotionSpec, ctx: CommentCtx) {
        let spec = effective_spec(raw_spec, ctx.op_count);
        let Some(range) = range_for_motion(&self.text, self.cursor, spec, &mut self.motion_ctx)
        else {
            self.cancel_pending_counts();
            return;
        };
        let (first, last) = range_line_span(&self.text, &range);
        let motion_digits = raw_spec
            .count
            .map(|n| n.get().to_string())
            .unwrap_or_default();
        let body = format!("gc{}{}", motion_digits, motion_body_keys(spec.motion));
        self.do_commentary(ctx, first, last, body);
    }

    fn complete_commentary_text_object(
        &mut self,
        spec: TextObjectSpec,
        ctx: CommentCtx,
        motion_count: Option<usize>,
    ) {
        let count = multiply_counts(ctx.op_count, motion_count).unwrap_or(1);
        let Some(range) = range_for_text_object(&self.text, self.cursor, spec, count) else {
            self.cancel_pending_counts();
            return;
        };
        let (first, last) = range_line_span(&self.text, &range);
        let mut body = format!(
            "gc{}",
            motion_count.map(|n| n.to_string()).unwrap_or_default()
        );
        body.push_str(&text_object_keys(spec));
        self.do_commentary(ctx, first, last, body);
    }

    fn do_commentary(
        &mut self,
        ctx: CommentCtx,
        first_line: usize,
        last_line: usize,
        body: String,
    ) {
        let pre = (self.text.clone(), self.cursor);
        let cs = CommentString::parse(&self.commentstring);
        let out = toggle_comment(&self.text, self.cursor, first_line, last_line, &cs);
        if !out.changed {
            self.sync_goal();
            return;
        }
        self.text = out.text;
        self.cursor = out.cursor;
        self.modified = true;
        self.push_undo_snapshot_taken(pre);
        self.last_change = Some(DotChange {
            prefix: ctx.prefix,
            count: ctx.op_count,
            body,
            insert: String::new(),
            enter_insert: false,
        });
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_visual_surround(&mut self, target: char) {
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
        let pre = (self.text.clone(), self.cursor);
        let (new_text, new_cursor) = match v.kind {
            VisualKind::Char => {
                let r = &sel.ranges[0];
                add_surround(&self.text, r.start, r.end, target)
            }
            VisualKind::Line => {
                let chars = to_chars(&self.text);
                let first = line_of(&chars, sel.ranges[0].start);
                let last_end = sel.ranges[0].end;
                let last = line_of(&chars, last_end.saturating_sub(1).min(chars.len()));
                surround_lines(&self.text, first, last, target)
            }
            VisualKind::Block => {
                // Block `S` wraps each selected segment (like
                // linewise `S` wraps each line); cursor parks on the
                // first segment's first content character.
                let mut text = self.text.clone();
                let mut first_cursor = self.cursor;
                for (i, r) in sel.ranges.iter().enumerate().rev() {
                    let (t, c) = add_surround(&text, r.start, r.end, target);
                    text = t;
                    if i == 0 {
                        first_cursor = c;
                    }
                }
                (text, first_cursor)
            }
        };
        self.visual = None;
        self.mode = crate::Mode::Normal;
        if new_text != pre.0 {
            self.text = new_text;
            self.cursor = new_cursor;
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_visual_commentary(&mut self) {
        let Some(v) = self.visual else { return };
        self.count = None;
        let sel = v.selection(&self.text, self.cursor);
        let chars = to_chars(&self.text);
        let first_line = line_of(&chars, sel.ranges[0].start);
        let last_seg_end = sel.ranges[sel.ranges.len() - 1].end;
        let last_line = line_of(&chars, last_seg_end.saturating_sub(1).min(chars.len()));
        self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
        let pre = (self.text.clone(), self.cursor);
        let cs = CommentString::parse(&self.commentstring);
        let out = toggle_comment(&self.text, self.cursor, first_line, last_line, &cs);
        self.visual = None;
        self.mode = crate::Mode::Normal;
        if out.changed {
            self.text = out.text;
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        // Visual operators park the cursor at the start of the
        // selection (first affected line's start in new coordinates).
        let new_chars = to_chars(&self.text);
        let ranges = line_ranges(&new_chars);
        let li = first_line.min(ranges.len() - 1);
        self.cursor = ranges[li].0;
        self.sync_goal();
        self.clamp_cursor();
    }

    fn select_text_object(&mut self, spec: TextObjectSpec) {
        let count = self.take_op_motion_count.unwrap_or(1);
        let Some(range) = range_for_text_object(&self.text, self.cursor, spec, count) else {
            return;
        };
        let chars = to_chars(&self.text);
        if range.kind == RangeKind::Linewise {
            if let Some(v) = &mut self.visual {
                v.kind = VisualKind::Line;
                v.anchor = range.start;
                v.to_eol = false;
            }
            self.mode = crate::Mode::VisualLine;
            self.cursor = clamp_normal_cursor(&chars, range.end.saturating_sub(1));
            // Head on the last line of the paragraph: park at its end.
            let le = line_end(&chars, self.cursor);
            if le > line_start(&chars, self.cursor) {
                self.cursor = le - 1;
            }
        } else {
            if let Some(v) = &mut self.visual {
                v.kind = VisualKind::Char;
                v.anchor = range.start;
                v.to_eol = false;
            }
            self.mode = crate::Mode::Visual;
            self.cursor = clamp_normal_cursor(&chars, range.end.saturating_sub(1));
        }
        self.sync_goal();
    }

    fn execute_operator(
        &mut self,
        op: Operator,
        range: OpRange,
        register: RegisterName,
        dot: DotParts,
    ) {
        let pre = (self.text.clone(), self.cursor);
        let pre_chars = to_chars(&self.text);
        let large = range.is_large(&pre_chars);
        let out = apply_operator(&self.text, self.cursor, op, range, self.shiftwidth);
        let changed = out.changed || out.text != self.text;
        self.text = out.text;
        self.cursor = out.cursor;
        if op.modifies_text() && changed {
            self.modified = true;
        }
        match op {
            Operator::Delete | Operator::Change | Operator::Yank => {
                if let Some(content) = out.content.clone() {
                    let action = match op {
                        Operator::Yank => Action::Yank,
                        Operator::Delete => Action::Delete,
                        _ => Action::Change,
                    };
                    self.registers.store(register, content, action, large);
                }
            }
            _ => {}
        }
        if op.modifies_text() && changed {
            if op.enters_insert() {
                let dot_change = DotChange {
                    prefix: dot.prefix.clone(),
                    count: dot.count,
                    body: dot.body_after.clone(),
                    insert: String::new(),
                    enter_insert: true,
                };
                self.start_insert_session(Some(dot_change), self.cursor, 1);
                // Single undo unit back to the pre-change text (the
                // session snapshot would otherwise be post-delete).
                if let Some(session) = &mut self.insert_session {
                    session.undo_snapshot = pre;
                }
            } else {
                self.push_undo_snapshot_taken(pre);
                self.last_change = Some(DotChange {
                    prefix: dot.prefix,
                    count: dot.count,
                    body: dot.body_after,
                    insert: String::new(),
                    enter_insert: false,
                });
            }
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    // -- small commands -----------------------------------------------------

    fn do_x(&mut self, backward: bool) {
        let count = self.count.take().unwrap_or(1);
        let (prefix, register) = self.take_register();
        let chars = to_chars(&self.text);
        let range = if backward {
            let ls = line_start(&chars, self.cursor);
            let start = (self.cursor.saturating_sub(count)).max(ls);
            if start == self.cursor {
                return;
            }
            OpRange {
                start,
                end: self.cursor,
                kind: RangeKind::Charwise,
            }
        } else {
            let le = line_end(&chars, self.cursor);
            let end = (self.cursor + count).min(le);
            if end == self.cursor {
                return;
            }
            OpRange {
                start: self.cursor,
                end,
                kind: RangeKind::Charwise,
            }
        };
        let body = if backward {
            "X".to_string()
        } else {
            "x".to_string()
        };
        self.execute_operator(
            Operator::Delete,
            range,
            register,
            DotParts {
                prefix,
                count: Some(count),
                body_after: body,
            },
        );
    }

    fn do_substitute_char(&mut self) {
        // `s` = delete count chars (like x) then insert.
        let count = self.count.take().unwrap_or(1);
        let chars = to_chars(&self.text);
        let le = line_end(&chars, self.cursor);
        if self.cursor >= le && !chars.is_empty() {
            return;
        }
        let end = (self.cursor + count).min(le);
        let (prefix, register) = self.take_register();
        let range = OpRange {
            start: self.cursor,
            end: end.max(self.cursor + 1).min(chars.len()),
            kind: RangeKind::Charwise,
        };
        self.execute_operator(
            Operator::Change,
            range,
            register,
            DotParts {
                prefix,
                count: Some(count),
                body_after: "s".into(),
            },
        );
    }

    fn do_change_lines(&mut self) {
        // `S` = `cc` over count lines.
        let count = self.count.take().unwrap_or(1);
        let (prefix, register) = self.take_register();
        let range = linewise_range(&self.text, self.cursor, count);
        self.execute_operator(
            Operator::Change,
            range,
            register,
            DotParts {
                prefix,
                count: Some(count),
                body_after: "S".into(),
            },
        );
    }

    fn do_dollar_change(&mut self, change: bool) {
        let (prefix, register) = self.take_register();
        let op = if change {
            Operator::Change
        } else {
            Operator::Delete
        };
        let mut ctx = self.motion_ctx;
        let Some(range) = range_for_motion(
            &self.text,
            self.cursor,
            MotionSpec {
                motion: Motion::LineEnd,
                count: None,
            },
            &mut ctx,
        ) else {
            return;
        };
        self.motion_ctx = ctx;
        self.execute_operator(
            op,
            range,
            register,
            DotParts {
                prefix,
                count: None,
                body_after: if change { "C".into() } else { "D".into() },
            },
        );
    }

    fn do_yank_lines(&mut self) {
        let count = self.count.take().unwrap_or(1);
        let (_, register) = self.take_register();
        let range = linewise_range(&self.text, self.cursor, count);
        self.execute_operator(
            Operator::Yank,
            range,
            register,
            DotParts {
                prefix: String::new(),
                count: None,
                body_after: String::new(),
            },
        );
    }

    fn do_toggle_chars(&mut self) {
        let count = self.count.take().unwrap_or(1);
        let mut chars = to_chars(&self.text);
        let le = line_end(&chars, self.cursor);
        let end = (self.cursor + count)
            .min(le)
            .max(self.cursor + 1)
            .min(chars.len());
        let mut changed = false;
        for c in &mut chars[self.cursor..end] {
            let mapped = if c.is_lowercase() {
                c.to_uppercase().next().unwrap_or(*c)
            } else if c.is_uppercase() {
                c.to_lowercase().next().unwrap_or(*c)
            } else {
                *c
            };
            if mapped != *c {
                changed = true;
            }
            *c = mapped;
        }
        if changed {
            self.push_undo();
            self.text = chars.iter().collect();
            self.modified = true;
            self.cursor = (self.cursor + count).min(le.saturating_sub(1).max(self.cursor));
            self.clamp_cursor();
            self.last_change = Some(DotChange {
                prefix: String::new(),
                count: Some(count),
                body: "~".into(),
                insert: String::new(),
                enter_insert: false,
            });
        }
    }

    fn do_replace_char(&mut self, c: char) {
        let count = self.count.take().unwrap_or(1);
        let chars = to_chars(&self.text);
        let le = line_end(&chars, self.cursor);
        if self.cursor >= le {
            return;
        }
        // Vim fails the whole `r` when the count runs past the end of
        // the line (no partial replace); probed against Vim 9.1.
        if self.cursor + count > le {
            return;
        }
        let end = self.cursor + count;
        self.push_undo();
        let mut out = chars.clone();
        for slot in &mut out[self.cursor..end] {
            *slot = c;
        }
        self.text = out.iter().collect();
        self.modified = true;
        // Cursor lands on the last replaced char.
        self.cursor = end - 1;
        self.last_change = Some(DotChange {
            prefix: String::new(),
            count: Some(count),
            body: format!("r{c}"),
            insert: String::new(),
            enter_insert: false,
        });
    }

    fn do_join(&mut self, no_space: bool) {
        let count = self.count.take().unwrap_or(2);
        let chars = to_chars(&self.text);
        let ranges = line_ranges(&chars);
        let first = line_of(&chars, self.cursor).min(ranges.len() - 1);
        let last = (first + count.saturating_sub(1)).min(ranges.len() - 1);
        if last == first {
            return;
        }
        self.push_undo();
        let mut joined: Vec<char> = Vec::new();
        // Join-point cursor (relative to `joined`), updated at every
        // join so a counted join lands on the last one.
        let mut joined_cursor = 0usize;
        for (i, li) in (first..=last).enumerate() {
            let (ls, le) = ranges[li];
            let seg = &chars[ls..le];
            if i == 0 {
                joined.extend_from_slice(seg);
            } else {
                let trimmed: &[char] = {
                    let mut t = seg;
                    while !t.is_empty() && is_blank(t[0]) {
                        t = &t[1..];
                    }
                    t
                };
                let join_pos = joined.len();
                if !no_space
                    && !joined.is_empty()
                    && !is_blank(*joined.last().unwrap())
                    && !trimmed.is_empty()
                {
                    joined.push(' ');
                }
                joined.extend_from_slice(trimmed);
                // Vim parks the cursor at the join point: on the
                // inserted space, or on the first char of the joined
                // segment; joining an empty segment lands on the last
                // char before the join (all probed against Vim 9.1).
                joined_cursor = if trimmed.is_empty() {
                    join_pos.saturating_sub(1)
                } else {
                    join_pos
                };
            }
        }
        let (start, _end) = ranges[first];
        let delete_end = ranges[last].1;
        let mut out: Vec<char> = chars[..start].to_vec();
        out.extend_from_slice(&joined);
        out.extend_from_slice(&chars[delete_end..]);
        self.text = out.iter().collect();
        self.modified = true;
        self.cursor = start + joined_cursor;
        self.clamp_cursor();
        self.last_change = Some(DotChange {
            prefix: String::new(),
            count: Some(count),
            body: if no_space { "gJ".into() } else { "J".into() },
            insert: String::new(),
            enter_insert: false,
        });
    }

    fn do_put(&mut self, after: bool) {
        let count = self.count.take().unwrap_or(1);
        let (prefix, register) = self.take_register();
        let Some(content) = self.registers.get(register) else {
            return;
        };
        self.push_undo();
        let (text, cursor) = apply_put(&self.text, self.cursor, &content, after, count);
        self.text = text;
        self.cursor = cursor;
        self.modified = true;
        // `p`/`P` are dot-repeatable changes (Vim): replay re-reads
        // the named register at repeat time, and a count before `.`
        // replaces the original count (handled by `do_dot`).
        self.last_change = Some(DotChange {
            prefix,
            count: Some(count),
            body: if after { "p".into() } else { "P".into() },
            insert: String::new(),
            enter_insert: false,
        });
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_visual_put(&mut self) {
        // Replace selection with register content.
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        let (_, register) = self.take_register();
        let replaced = sel.content(&self.text);
        let action_large = matches!(sel.kind, VisualKind::Line) || replaced.is_large();
        self.push_undo();
        // Delete selection (char/line/block), then put at its start.
        let out = apply_visual_operator(&self.text, &sel, Operator::Delete, self.shiftwidth);
        self.text = out.text;
        self.cursor = out.cursor;
        if let Some(content) = self.registers.get(register) {
            let after = matches!(content.kind, crate::register::RegisterKind::Charwise)
                && matches!(sel.kind, VisualKind::Char);
            let (text, cursor) = apply_put(&self.text, self.cursor, &content, after, 1);
            self.text = text;
            self.cursor = cursor;
        }
        self.registers
            .store(register, replaced, Action::Delete, action_large);
        self.modified = true;
        self.exit_visual();
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_undo(&mut self) {
        if let Some((text, cursor)) = self.undo_stack.pop() {
            self.redo_stack.push((self.text.clone(), self.cursor));
            self.text = text;
            self.cursor = cursor;
            self.modified = true;
            self.sync_goal();
            self.clamp_cursor();
        }
    }

    fn do_redo(&mut self) {
        if let Some((text, cursor)) = self.redo_stack.pop() {
            self.undo_stack.push((self.text.clone(), self.cursor));
            self.text = text;
            self.cursor = cursor;
            self.modified = true;
            self.sync_goal();
            self.clamp_cursor();
        }
    }

    fn do_dot(&mut self) {
        let Some(change) = self.last_change.clone() else {
            return;
        };
        let dot_count = self.count.take();
        let _ = self.take_register();
        let count = dot_count.or(change.count);
        let mut notation = String::new();
        if let Some(n) = count {
            notation.push_str(&n.to_string());
        }
        notation.push_str(&change.prefix);
        notation.push_str(&change.body);
        notation.push_str(&change.insert);
        if change.enter_insert {
            notation.push_str("<Esc>");
        }
        for key in parse_keys(&notation) {
            if self.key_budget == 0 {
                break;
            }
            self.feed_key_inner(key);
        }
    }

    fn do_search_repeat(&mut self, reverse: bool) {
        let count = self.count.take().unwrap_or(1);
        let dir = if reverse {
            self.search.direction().opposite()
        } else {
            self.search.direction()
        };
        let last_dir = self.search.direction();
        let pat = self.search.pattern().to_string();
        match self.search.next_dir(&self.text, self.cursor, dir, count) {
            Some((start, _)) => {
                self.cursor = start;
                // Re-highlight (n/N after :noh highlights again) while
                // keeping the last-search direction for the next n.
                if !pat.is_empty() {
                    let _ = self.search.set_pattern(&pat, last_dir);
                }
                self.sync_goal();
            }
            None => {
                if !pat.is_empty() {
                    self.effects.push(VimEffect::Message(format!(
                        "E486: Pattern not found: {pat}"
                    )));
                }
            }
        }
    }

    fn do_word_search(&mut self, anchored: bool, dir: SearchDirection) {
        let count = self.count.take().unwrap_or(1);
        let Some((_, _, word)) = word_at(&self.text, self.cursor) else {
            return;
        };
        let pat = word_search_pattern(&word, anchored);
        self.search.set_word_pattern(pat.clone(), dir);
        self.registers.set_search_text(pat);
        if let Some((start, _)) = self.search.next_dir(&self.text, self.cursor, dir, count) {
            self.cursor = start;
            self.sync_goal();
        }
    }

    fn do_page(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        let lines = (self.page_lines / 2 * count).max(1);
        self.page_motion(down, lines);
    }

    fn do_page_full(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        let lines = (self.page_lines * count).max(1);
        self.page_motion(down, lines);
    }

    fn page_motion(&mut self, down: bool, lines: usize) {
        let motion = if down { Motion::Down } else { Motion::Up };
        let spec = MotionSpec {
            motion,
            count: NonZeroUsize::new(lines),
        };
        if let Some(op) = self.pending_operator.take() {
            let eff = effective_spec(spec, op.op_count);
            if let Some(range) =
                range_for_motion(&self.text, self.cursor, eff, &mut self.motion_ctx)
            {
                self.execute_operator(
                    op.op,
                    range,
                    op.register,
                    DotParts {
                        prefix: op.prefix_keys.clone(),
                        count: op.op_count,
                        body_after: format!(
                            "{}{}",
                            op.op.keys(),
                            if down { "<C-D>" } else { "<C-U>" }
                        ),
                    },
                );
            }
            return;
        }
        self.complete_motion(spec);
    }

    fn do_gv(&mut self) {
        if let Some(last) = self.last_visual {
            let anchor = offset_of_line_col(&self.text, last.anchor);
            self.visual = Some(VisualState {
                kind: last.kind,
                anchor,
                to_eol: last.to_eol,
            });
            self.mode = visual_mode_of(last.kind);
            self.cursor = offset_of_line_col(&self.text, last.head);
            self.clamp_cursor();
            self.sync_goal();
        }
    }

    fn play_macro(&mut self, reg: char) {
        let keys = match reg {
            '@' => self
                .last_macro
                .and_then(|r| self.macros.get(&r).cloned())
                .unwrap_or_default(),
            r => {
                self.last_macro = Some(r);
                self.macros.get(&r).cloned().unwrap_or_default()
            }
        };
        self.macro_depth += 1;
        for key in keys {
            if self.key_budget == 0 {
                break;
            }
            self.feed_key_inner(key);
        }
        self.macro_depth = self.macro_depth.saturating_sub(1);
    }

    // -- visual helpers -----------------------------------------------------

    fn enter_visual(&mut self, kind: VisualKind) {
        self.count = None;
        if self.visual.map(|v| v.kind) == Some(kind) {
            self.exit_visual();
            return;
        }
        if let Some(v) = &mut self.visual {
            v.kind = kind;
            v.to_eol = false;
            v.anchor = self.cursor;
        } else {
            self.visual = Some(VisualState::new(kind, self.cursor));
        }
        self.mode = visual_mode_of(kind);
    }

    fn exit_visual(&mut self) {
        self.pending_visual_surround = false;
        self.pending_gs_visual = false;
        if let Some(v) = self.visual.take() {
            self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
        }
        if matches!(
            self.mode,
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock
        ) {
            self.mode = crate::Mode::Normal;
        }
    }

    fn visual_swap_corner(&mut self) {
        let Some(v) = self.visual else { return };
        if v.kind != VisualKind::Block {
            let anchor = v.anchor;
            self.visual = Some(VisualState {
                anchor: self.cursor,
                ..v
            });
            self.cursor = anchor;
            self.sync_goal();
            return;
        }
        // Block O: move the anchor to the cursor's line at the anchor
        // column (the other diagonal corner); rectangle unchanged.
        let chars = to_chars(&self.text);
        let anchor_col = col_of(&chars, v.anchor);
        let head_line_start = line_start(&chars, self.cursor);
        let le = line_end(&chars, self.cursor);
        let new_anchor = (head_line_start + anchor_col).min(le.max(head_line_start));
        if let Some(vv) = &mut self.visual {
            vv.anchor = clamp_normal_cursor(&chars, new_anchor);
        }
        self.sync_goal();
    }

    fn do_visual_operator(&mut self, op: Operator) {
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        let (_, register) = self.take_register();
        self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
        let pre = (self.text.clone(), self.cursor);
        let out = apply_visual_operator(&self.text, &sel, op, self.shiftwidth);
        let changed = out.changed || out.text != self.text;
        self.text = out.text;
        self.cursor = out.cursor;
        if let Some(content) = out.content.clone() {
            let action = match op {
                Operator::Yank => Action::Yank,
                Operator::Delete => Action::Delete,
                Operator::Change => Action::Change,
                _ => Action::Delete,
            };
            let large = matches!(op, Operator::Delete | Operator::Change)
                && (matches!(sel.kind, VisualKind::Line) || content.is_large());
            if matches!(op, Operator::Delete | Operator::Change | Operator::Yank) {
                self.registers.store(register, content, action, large);
            }
        }
        if changed && op.modifies_text() {
            self.modified = true;
        }
        self.visual = None;
        if out.enter_insert {
            // Visual change does not dot-repeat in Vim. The insert
            // session's undo snapshot is the pre-change text, so one
            // `u` after typing restores the visual selection's text.
            self.start_insert_session(None, self.cursor, 1);
            if let Some(session) = &mut self.insert_session {
                session.undo_snapshot = pre;
            }
        } else {
            if changed && op.modifies_text() {
                self.push_undo_snapshot_taken(pre);
            }
            self.mode = crate::Mode::Normal;
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_visual_block_insert(&mut self, right: bool) {
        let Some(v) = self.visual else { return };
        if v.kind != VisualKind::Block {
            // Char/line visual I/A: insert at the selection start (or
            // end for A). Documented simplification.
            let sel = v.selection(&self.text, self.cursor);
            self.cursor = if right {
                sel.ranges[0].end.saturating_sub(1)
            } else {
                sel.ranges[0].start
            };
            self.visual = None;
            self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
            self.mode = crate::Mode::Normal;
            self.start_insert_session(None, self.cursor, 1);
            return;
        }
        let sel = v.selection(&self.text, self.cursor);
        let chars = to_chars(&self.text);
        let lines: Vec<usize> = sel
            .ranges
            .iter()
            .map(|r| line_of(&chars, r.start))
            .collect();
        let column = if right {
            sel.ranges
                .iter()
                .map(|r| {
                    let (ls, le) = {
                        let rs = line_ranges(&chars);
                        rs[line_of(&chars, r.start)]
                    };
                    let _ = ls;
                    le - line_start(&chars, r.start)
                })
                .max()
                .unwrap_or(sel.block_left)
        } else {
            sel.block_left
        };
        // Park cursor at the insertion point (first line, column).
        let first_ls = line_start(&chars, sel.ranges[0].start);
        self.cursor = (first_ls + column).min(line_end(&chars, sel.ranges[0].start));
        self.visual = None;
        self.last_visual = Some(capture_visual(&v, self.cursor, &self.text));
        let mut session = InsertSession {
            dot: None,
            undo_snapshot: (self.text.clone(), self.cursor),
            insert_start: self.cursor,
            repeat: 1,
            block: Some(BlockInsert {
                column,
                lines,
                typed: String::new(),
            }),
        };
        session.dot = None;
        self.insert_session = Some(session);
        self.mode = crate::Mode::Insert;
    }

    // -- insert entries -------------------------------------------------------

    fn enter_insert_simple(&mut self, entry: InsertEntry) {
        let count = self.count.take().unwrap_or(1);
        let (prefix, _reg) = self.take_register();
        let body = entry.key().to_string();
        let dot = DotChange {
            prefix,
            count: Some(count),
            body,
            insert: String::new(),
            enter_insert: true,
        };
        let chars = to_chars(&self.text);
        let (insert_start, _) = match entry {
            InsertEntry::BeforeCursor => (self.cursor, ()),
            InsertEntry::AfterCursor => {
                let le = line_end(&chars, self.cursor);
                self.cursor = (self.cursor + 1).min(le);
                (self.cursor, ())
            }
            InsertEntry::FirstNonBlank => {
                let ranges = line_ranges(&chars);
                let li = line_of(&chars, self.cursor).min(ranges.len() - 1);
                self.cursor = first_nonblank(&chars, ranges[li]);
                (self.cursor, ())
            }
            InsertEntry::EndOfLine => {
                self.cursor = line_end(&chars, self.cursor);
                (self.cursor, ())
            }
            InsertEntry::NewLineBelow => {
                let le = line_end(&chars, self.cursor);
                let indent: Vec<char> = chars[line_start(&chars, self.cursor)..le]
                    .iter()
                    .take_while(|&&c| is_blank(c))
                    .copied()
                    .collect();
                let mut out = chars.clone();
                out.insert(le, '\n');
                for (i, ch) in indent.iter().enumerate() {
                    out.insert(le + 1 + i, *ch);
                }
                self.text = out.iter().collect();
                self.cursor = le + 1 + indent.len();
                (self.cursor, ())
            }
            InsertEntry::NewLineAbove => {
                let ls = line_start(&chars, self.cursor);
                let indent: Vec<char> = chars[ls..line_end(&chars, self.cursor)]
                    .iter()
                    .take_while(|&&c| is_blank(c))
                    .copied()
                    .collect();
                let mut out = chars.clone();
                for (i, ch) in indent.iter().enumerate() {
                    out.insert(ls + i, *ch);
                }
                out.insert(ls + indent.len(), '\n');
                self.text = out.iter().collect();
                self.cursor = ls + indent.len();
                (self.cursor, ())
            }
        };
        self.push_undo();
        // start_insert_session snapshots current (post-o/O) text; the
        // undo entry above already holds pre-entry text, so clear the
        // session snapshot duplication by popping our just-pushed
        // entry into the session.
        let undo_entry = self
            .undo_stack
            .pop()
            .unwrap_or_else(|| (self.text.clone(), self.cursor));
        self.insert_session = Some(InsertSession {
            dot: Some(dot),
            undo_snapshot: undo_entry,
            insert_start,
            repeat: count,
            block: None,
        });
        self.mode = crate::Mode::Insert;
        self.modified =
            self.modified || matches!(entry, InsertEntry::NewLineBelow | InsertEntry::NewLineAbove);
    }

    fn begin_search(&mut self, dir: SearchDirection) {
        let count = self.count.take();
        let _ = self.take_register();
        self.pending_search = Some(SearchInput {
            dir,
            origin: self.cursor,
            buf: String::new(),
            count,
        });
    }

    // -- bookkeeping -----------------------------------------------------------

    fn begin_operator(&mut self, op: Operator) {
        let (prefix_keys, register) = self.take_register();
        self.pending_operator = Some(OpCtx {
            op,
            op_count: self.count.take(),
            register,
            prefix_keys,
            surround: None,
        });
    }

    fn take_register(&mut self) -> (String, RegisterName) {
        match self.register_prefix.take() {
            Some((name, keys)) => (keys, name),
            None => (String::new(), RegisterName::Unnamed),
        }
    }

    fn take_register_prefix(&mut self) -> String {
        self.register_prefix
            .take()
            .map(|(_, k)| k)
            .unwrap_or_default()
    }

    fn push_count_digit(&mut self, c: char) {
        let d = (c as u8 - b'0') as usize;
        self.count = Some(match self.count {
            Some(n) => n.saturating_mul(10).saturating_add(d),
            None => d,
        });
    }

    fn count_prefix(&self) -> String {
        self.count.map(|n| n.to_string()).unwrap_or_default()
    }

    fn cancel_pending(&mut self) {
        self.cancel_pending_counts();
        self.pending_operator = None;
        self.pending_find = None;
        self.pending_g = false;
        self.pending_textobj = None;
        self.pending_commentary = None;
        self.pending_commentary_textobj = None;
        self.pending_gs_surround = false;
        self.pending_replace = false;
        self.register_prefix = None;
    }

    fn cancel_visual_pending(&mut self) {
        self.pending_find = None;
        self.pending_textobj = None;
        self.pending_g = false;
        self.pending_visual_surround = false;
        self.pending_gs_visual = false;
        self.count = None;
    }

    fn cancel_pending_counts(&mut self) {
        self.count = None;
        self.op_count = None;
    }

    fn push_undo(&mut self) {
        self.push_undo_snapshot_taken((self.text.clone(), self.cursor));
    }

    fn push_undo_snapshot(&mut self, text: String, cursor: usize) {
        self.push_undo_snapshot_taken((text, cursor));
    }

    fn push_undo_snapshot_taken(&mut self, snap: (String, usize)) {
        self.undo_stack.push(snap);
        if self.undo_stack.len() > 1000 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn clamp_cursor(&mut self) {
        let chars = to_chars(&self.text);
        if self.mode == crate::Mode::Insert || self.mode == crate::Mode::Replace {
            self.cursor = self.cursor.min(chars.len());
        } else {
            self.cursor = clamp_normal_cursor(&chars, self.cursor);
        }
    }

    fn sync_goal(&mut self) {
        let chars = to_chars(&self.text);
        let col = col_of(&chars, self.cursor);
        if self.motion_ctx.goal_column != GoalColumn::EndOfLine {
            self.motion_ctx.goal_column = GoalColumn::Column(col);
        }
    }
}

/// First/last 0-based lines touched by an operated range (the last
/// line is the line of the range's final character).
fn range_line_span(text: &str, range: &OpRange) -> (usize, usize) {
    let chars = to_chars(text);
    let last_pos = range.end.saturating_sub(1).min(chars.len());
    let first = line_of(&chars, range.start.min(chars.len()));
    let last = line_of(&chars, last_pos).max(first);
    (first, last)
}

fn line_col_of(text: &str, pos: usize) -> (usize, usize) {
    let chars = to_chars(text);
    let pos = clamp_normal_cursor(&chars, pos);
    (line_of(&chars, pos), col_of(&chars, pos))
}

fn offset_of_line_col(text: &str, line_col: (usize, usize)) -> usize {
    let chars = to_chars(text);
    let ranges = line_ranges(&chars);
    let li = line_col.0.min(ranges.len() - 1);
    let (ls, le) = ranges[li];
    let max_col = le.saturating_sub(ls).saturating_sub(1);
    let col = if le > ls { line_col.1.min(max_col) } else { 0 };
    ls + col
}

fn capture_visual(v: &VisualState, head: usize, text: &str) -> LastVisual {
    LastVisual {
        kind: v.kind,
        anchor: line_col_of(text, v.anchor),
        head: line_col_of(text, head),
        to_eol: v.to_eol,
    }
}

/// How a plain insert entry positions the cursor.
#[derive(Debug, Clone, Copy)]
enum InsertEntry {
    BeforeCursor,
    AfterCursor,
    FirstNonBlank,
    EndOfLine,
    NewLineBelow,
    NewLineAbove,
}

impl InsertEntry {
    fn key(&self) -> char {
        match self {
            InsertEntry::BeforeCursor => 'i',
            InsertEntry::AfterCursor => 'a',
            InsertEntry::FirstNonBlank => 'I',
            InsertEntry::EndOfLine => 'A',
            InsertEntry::NewLineBelow => 'o',
            InsertEntry::NewLineAbove => 'O',
        }
    }
}

/// Scratch parts for building a [`DotChange`] from an operator run.
struct DotParts {
    prefix: String,
    count: Option<usize>,
    body_after: String,
}

fn multiply_counts(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_mul(y).max(1)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn is_doubled(op: Operator, c: char) -> bool {
    matches!(
        (op, c),
        (Operator::Delete, 'd')
            | (Operator::Change, 'c')
            | (Operator::Yank, 'y')
            | (Operator::IndentRight, '>')
            | (Operator::IndentLeft, '<')
            | (Operator::Equal, '=')
            | (Operator::Uppercase, 'U')
            | (Operator::Lowercase, 'u')
            | (Operator::ToggleCase, '~')
    )
}

fn visual_mode_of(kind: VisualKind) -> crate::Mode {
    match kind {
        VisualKind::Char => crate::Mode::Visual,
        VisualKind::Line => crate::Mode::VisualLine,
        VisualKind::Block => crate::Mode::VisualBlock,
    }
}

/// The effective spec for an operator+motion pair (see module docs on
/// counts): repetition counts multiply; `gg`/`G`/counted `%` take the
/// motion count, falling back to the operator count.
fn effective_spec(raw: MotionSpec, op_count: Option<usize>) -> MotionSpec {
    let total = multiply_counts(op_count, raw.count.map(NonZeroUsize::get));
    let count = match raw.motion {
        Motion::FirstLine | Motion::LastLine | Motion::Percent => {
            raw.count
                .or_else(|| op_count.and_then(NonZeroUsize::new))
                .or_else(|| {
                    // A multiplied count still targets: 2d50% uses 50
                    // (motion count present above); the fallback here is
                    // unreachable for those arms.
                    total
                        .and_then(NonZeroUsize::new)
                        .filter(|_| raw.count.is_some())
                })
        }
        _ => total.and_then(NonZeroUsize::new),
    };
    MotionSpec {
        motion: raw.motion,
        count,
    }
}

fn motion_body_keys(motion: Motion) -> String {
    match motion {
        Motion::Left => "h".into(),
        Motion::Down => "j".into(),
        Motion::Up => "k".into(),
        Motion::Right => "l".into(),
        Motion::WordForward => "w".into(),
        Motion::WordForwardBig => "W".into(),
        Motion::WordBackward => "b".into(),
        Motion::WordBackwardBig => "B".into(),
        Motion::WordEndForward => "e".into(),
        Motion::WordEndForwardBig => "E".into(),
        Motion::WordEndBackward => "ge".into(),
        Motion::WordEndBackwardBig => "gE".into(),
        Motion::LineStart => "0".into(),
        Motion::FirstNonBlank => "^".into(),
        Motion::LineEnd => "$".into(),
        Motion::FirstLine => "gg".into(),
        Motion::LastLine => "G".into(),
        Motion::FindChar(c) => format!("f{c}"),
        Motion::FindCharBackward(c) => format!("F{c}"),
        Motion::TillChar(c) => format!("t{c}"),
        Motion::TillCharBackward(c) => format!("T{c}"),
        Motion::RepeatFind => ";".into(),
        Motion::RepeatFindReverse => ",".into(),
        Motion::Percent => "%".into(),
        Motion::ParagraphForward => "}".into(),
        Motion::ParagraphBackward => "{".into(),
    }
}

fn text_object_keys(spec: TextObjectSpec) -> String {
    let inner = if spec.outer { 'a' } else { 'i' };
    let c = match spec.kind {
        crate::operator::TextObjectKind::Word => 'w',
        crate::operator::TextObjectKind::BigWord => 'W',
        crate::operator::TextObjectKind::Paragraph => 'p',
        crate::operator::TextObjectKind::Sentence => 's',
        crate::operator::TextObjectKind::Quote(q) => q,
        crate::operator::TextObjectKind::Bracket(o) => o,
        crate::operator::TextObjectKind::AnyQuote => 'q',
        crate::operator::TextObjectKind::AnyBracket => 'b',
        crate::operator::TextObjectKind::Argument => 'a',
    };
    format!("{inner}{c}")
}

trait OpKeys {
    fn keys(&self) -> &'static str;
    fn char_key(&self) -> char;
}

impl OpKeys for Operator {
    fn keys(&self) -> &'static str {
        match self {
            Operator::Delete => "d",
            Operator::Change => "c",
            Operator::Yank => "y",
            Operator::IndentRight => ">",
            Operator::IndentLeft => "<",
            Operator::Equal => "=",
            Operator::ToggleCase => "g~",
            Operator::Lowercase => "gu",
            Operator::Uppercase => "gU",
        }
    }

    fn char_key(&self) -> char {
        // The doubling key: the operator's last key char (`d` for
        // `dd`, `~` for `g~~`, `u` for `guu`, `U` for `gUU`).
        self.keys().chars().last().unwrap_or('d')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(text: &str) -> VimState {
        VimState::new(text)
    }

    #[test]
    fn replay_change_and_dot() {
        let mut s = st("hello world\nfoo bar baz");
        s.feed("cwbye<Esc>");
        assert_eq!(s.text(), "bye world\nfoo bar baz");
        // `cw` is `ce`-like (no trailing blank deleted), verified above
        // by the surviving space. Dot-repeat with a text object is
        // position-independent within the word:
        let mut s = st("hello world\nfoo bar baz");
        s.feed("ciwbye<Esc>");
        assert_eq!(s.text(), "bye world\nfoo bar baz");
        s.feed("j.");
        assert_eq!(s.text(), "bye world\nbye bar baz");
    }

    #[test]
    fn replay_counts_multiply_and_dot_count() {
        let mut s = st("a b c d e f g h");
        s.feed("2d2w");
        assert_eq!(s.text(), "e f g h");
        let mut s = st("a b c d e f");
        s.feed("dw");
        assert_eq!(s.text(), "b c d e f");
        s.feed("2.");
        assert_eq!(s.text(), "d e f");
    }

    #[test]
    fn replay_visual_block_delete_and_yank_put() {
        let mut s = st("abcd\nefgh\nijkl");
        s.feed("<C-V>jld");
        assert_eq!(s.text(), "cd\ngh\nijkl");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "ab\nef"
        );
        let mut s = st("abcd\nefgh\nijkl");
        s.feed("<C-V>jly");
        // Yank leaves view unchanged; block put at line 3 col 0.
        s.feed("j0p");
        assert_eq!(s.text(), "abcd\nabefgh\nefijkl");
    }

    #[test]
    fn replay_visual_line_indent_and_reselect() {
        let mut s = VimState::new("a\nb\nc");
        s.set_shiftwidth(4);
        s.feed("Vj>");
        assert_eq!(s.text(), "    a\n    b\nc");
        assert_eq!(s.mode(), crate::Mode::Normal);
        s.feed("gv");
        assert_eq!(s.mode(), crate::Mode::VisualLine);
        assert_eq!(s.visual_selections().len(), 1);
        s.feed("<");
        assert_eq!(s.text(), "a\nb\nc");
    }

    #[test]
    fn replay_search_directions() {
        let mut s = st("one two one two one");
        s.feed("/two<CR>");
        assert_eq!(s.cursor(), 4);
        s.feed("n");
        assert_eq!(s.cursor(), 12);
        s.feed("N");
        assert_eq!(s.cursor(), 4);
        let mut s = st("one two one two one");
        s.feed("?one<CR>");
        assert_eq!(s.cursor(), 16);
        s.feed("n");
        assert_eq!(s.cursor(), 8);
    }

    #[test]
    fn replay_ex_commands() {
        let mut s = st("foo bar foo\nfoo baz");
        s.feed(":%s/foo/qux/g<CR>");
        assert_eq!(s.text(), "qux bar qux\nqux baz");
        let mut s = st("one\ntwo\nthree");
        s.feed(":2<CR>");
        assert_eq!(s.cursor(), 4);
        s.feed(":$<CR>");
        assert_eq!(s.cursor(), 8);
        let mut s = st("one one");
        s.feed("/one<CR>");
        s.search_mut().set_options(SearchOptions {
            hlsearch: true,
            ..SearchOptions::default()
        });
        // highlight needs a fresh search to activate under hlsearch
        s.feed("n");
        assert!(s.search().highlight_active());
        s.feed(":noh<CR>");
        assert!(!s.search().highlight_active());
        assert_eq!(s.search().pattern(), "one");
    }

    #[test]
    fn replay_registers_and_unnamedplus() {
        let mut s = st("hello world\nsecond line");
        s.registers_mut().set_unnamedplus(true);
        s.feed("yw");
        assert_eq!(
            s.registers().get(RegisterName::Plus).unwrap().text,
            "hello "
        );
        assert_eq!(
            s.registers().get(RegisterName::Yank0).unwrap().text,
            "hello "
        );
        s.feed("j");
        s.feed("dw");
        // Small delete -> `-`, unnamed (and clipboard via unnamedplus).
        assert_eq!(
            s.registers().get(RegisterName::Plus).unwrap().text,
            "second "
        );
        let mut s = st("one\ntwo\nthree");
        s.feed("dd");
        assert_eq!(
            s.registers().get(RegisterName::Numbered(1)).unwrap().text,
            "one"
        );
        assert_eq!(s.text(), "two\nthree");
        s.feed("\"_dd");
        assert_eq!(
            s.registers().get(RegisterName::Numbered(1)).unwrap().text,
            "one"
        );
    }

    #[test]
    fn replay_insert_entries_and_counts() {
        let mut s = st("hello");
        s.feed("aX<Esc>");
        assert_eq!(s.text(), "hXello");
        assert_eq!(s.cursor(), 1);
        let mut s = st("hello");
        s.feed("A!<Esc>");
        assert_eq!(s.text(), "hello!");
        let mut s = st("one\ntwo");
        s.feed("oNew<Esc>");
        assert_eq!(s.text(), "one\nNew\ntwo");
        let mut s = st("x");
        s.feed("3iab<Esc>");
        assert_eq!(s.text(), "abababx");
    }

    #[test]
    fn replay_block_insert_replicates() {
        let mut s = st("abcd\nefgh\nijkl");
        s.feed("<C-V>jjIX<Esc>");
        assert_eq!(s.text(), "Xabcd\nXefgh\nXijkl");
    }

    #[test]
    fn replay_simple_commands() {
        let mut s = st("abcdef");
        s.feed("3x");
        assert_eq!(s.text(), "def");
        assert_eq!(
            s.registers().get(RegisterName::SmallDelete).unwrap().text,
            "abc"
        );
        let mut s = st("hello world");
        s.feed("viwU");
        assert_eq!(s.text(), "HELLO world");
        let mut s = st("HELLO world");
        s.feed("viwu");
        assert_eq!(s.text(), "hello world");
        let mut s = st("hello World");
        s.feed("gUU");
        assert_eq!(s.text(), "HELLO WORLD");
        let mut s = st("one two\nthree four");
        s.feed("J");
        assert_eq!(s.text(), "one two three four");
    }

    #[test]
    fn replay_undo_redo() {
        let mut s = st("hello world");
        s.feed("dw");
        assert_eq!(s.text(), "world");
        s.feed("u");
        assert_eq!(s.text(), "hello world");
        s.feed("<C-R>");
        assert_eq!(s.text(), "world");
    }

    #[test]
    fn replay_macro_record_play() {
        let mut s = st("a b\nc d");
        s.feed("qaxjq");
        s.feed("@a");
        // Recording `x` deleted "a"; playback `x` on "c d" deletes "c".
        assert_eq!(s.text(), " b\n d");
    }

    #[test]
    fn replay_text_objects() {
        let mut s = st("hello world");
        s.feed("diw");
        assert_eq!(s.text(), " world");
        let mut s = st("say \"hi there\" ok");
        s.feed("f\"ci\"bye<Esc>");
        assert_eq!(s.text(), "say \"bye\" ok");
        let mut s = st("f(a, b) g");
        s.feed("f(da(");
        assert_eq!(s.text(), "f g");
    }

    #[test]
    fn replay_mini_ai_text_objects() {
        // `iq` picks the quote pair of any quote character (#98).
        let mut s = st("x = \"hello\" + 'world' end");
        s.set_cursor(6);
        s.feed("diq");
        assert_eq!(s.text(), "x = \"\" + 'world' end");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "hello"
        );
        // Between pairs, `iq` takes the nearest forward pair.
        let mut s = st("x = \"hello\" + 'world' end");
        s.set_cursor(12);
        s.feed("diq");
        assert_eq!(s.text(), "x = \"hello\" + '' end");
        // `ib` picks the innermost bracket pair of any type.
        let mut s = st("cfg = {key: [1, 2], other: 3}");
        s.set_cursor(16);
        s.feed("dib");
        assert_eq!(s.text(), "cfg = {key: [], other: 3}");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "1, 2"
        );
        // Visual `iq` selects without an operator.
        let mut s = st("run `make build` now");
        s.set_cursor(6);
        s.feed("viq");
        assert_eq!(s.mode(), crate::Mode::Visual);
        assert_eq!(s.visual_selections(), vec![5..15]);
        s.feed("d");
        assert_eq!(s.text(), "run `` now");
    }

    #[test]
    fn replay_argtextobj() {
        // `ia` deletes the trimmed current argument only.
        let mut s = st("result = compute(alpha, beta, gamma)");
        s.set_cursor(25);
        s.feed("dia");
        assert_eq!(s.text(), "result = compute(alpha, , gamma)");
        assert_eq!(s.cursor(), 24);
        // `aa` on the last argument leaves the preceding comma behind.
        let mut s = st("result = compute(alpha, beta, gamma)");
        s.set_cursor(31);
        s.feed("daa");
        assert_eq!(s.text(), "result = compute(alpha, beta,)");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            " gamma"
        );
        // Quote-aware splitting: the quoted comma does not split.
        let mut s = st("log(\"value, with comma\", other)");
        s.set_cursor(26);
        s.feed("dia");
        assert_eq!(s.text(), "log(\"value, with comma\", )");
        // Visual `ia` selects the argument.
        let mut s = st("vals = [one, two, three]");
        s.set_cursor(14);
        s.feed("via");
        assert_eq!(s.visual_selections(), vec![13..16]);
        s.feed("c");
        assert_eq!(s.text(), "vals = [one, , three]");
        assert_eq!(s.mode(), crate::Mode::Insert);
    }

    #[test]
    fn replay_commentary() {
        // `gcc` at column 0 keeps the cursor on the marker.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.feed("gcc");
        assert_eq!(s.text(), "// int x = 1;\nint y = 2;\nint z = 3;");
        assert_eq!(s.cursor(), 0);
        // Mid-line: cursor tracks its character.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.set_cursor(15);
        s.feed("gcc");
        assert_eq!(s.text(), "int x = 1;\n// int y = 2;\nint z = 3;");
        assert_eq!(s.cursor(), 18);
        // Toggle back off.
        s.feed("gcc");
        assert_eq!(s.text(), "int x = 1;\nint y = 2;\nint z = 3;");
        assert_eq!(s.cursor(), 15);
        // Counts comment from the cursor line downward.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.set_cursor(11);
        s.feed("3gcc");
        assert_eq!(s.text(), "int x = 1;\n// int y = 2;\n// int z = 3;");
        assert_eq!(s.cursor(), 11);
        // `gc{motion}` over the touched lines.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.feed("gcj");
        assert_eq!(s.text(), "// int x = 1;\n// int y = 2;\nint z = 3;");
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.set_cursor(13);
        s.feed("gck");
        assert_eq!(s.text(), "// int x = 1;\n// int y = 2;\nint z = 3;");
        assert_eq!(s.cursor(), 19);
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.set_cursor(4);
        s.feed("gcw");
        assert_eq!(s.text(), "// int x = 1;\nint y = 2;\nint z = 3;");
        assert_eq!(s.cursor(), 7);
        // Text-object and find forms.
        let mut s = st("int x = 1;\nint y = 2;");
        s.set_cursor(15);
        s.feed("gciw");
        assert_eq!(s.text(), "int x = 1;\n// int y = 2;");
        let mut s = st("int x = 1;\nint y = 2;");
        s.feed("gcf ");
        assert_eq!(s.text(), "// int x = 1;\nint y = 2;");
        // Visual `gc` comments the selected lines and exits visual.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.feed("Vjgc");
        assert_eq!(s.text(), "// int x = 1;\n// int y = 2;\nint z = 3;");
        assert_eq!(s.mode(), crate::Mode::Normal);
        assert_eq!(s.cursor(), 0);
        // Dot-repeat replays the toggle.
        let mut s = st("int x = 1;\nint y = 2;\nint z = 3;");
        s.feed("gcc");
        s.feed("j.");
        assert_eq!(s.text(), "// int x = 1;\n// int y = 2;\nint z = 3;");
        // Empty line: no-op, no undo entry.
        let mut s = st("int x;\n\nint y;");
        s.set_cursor(7);
        s.feed("gcc");
        assert_eq!(s.text(), "int x;\n\nint y;");
        assert_eq!(s.cursor(), 7);
        // A different commentstring (shell-supplied) round-trips.
        let mut s = st("int x;");
        s.set_commentstring("/* %s */");
        s.feed("gcc");
        assert_eq!(s.text(), "/* int x; */");
        s.feed("gcc");
        assert_eq!(s.text(), "int x;");
    }

    #[test]
    fn replay_surround() {
        // `ys{motion}{char}` with text objects, motions and counts.
        let mut s = st("say hello there friend");
        s.set_cursor(4);
        s.feed("ysiw\"");
        assert_eq!(s.text(), "say \"hello\" there friend");
        assert_eq!(s.cursor(), 5);
        let mut s = st("say hello there friend");
        s.set_cursor(4);
        s.feed("ys2w\"");
        assert_eq!(s.text(), "say \"hello there\" friend");
        let mut s = st("say hello there friend");
        s.set_cursor(4);
        s.feed("2ysw\"");
        assert_eq!(s.text(), "say \"hello there\" friend");
        // Opening-bracket targets pad with spaces.
        let mut s = st("say hello there friend");
        s.set_cursor(4);
        s.feed("ysiw(");
        assert_eq!(s.text(), "say ( hello ) there friend");
        assert_eq!(s.cursor(), 6);
        // `yss` surrounds the whole line.
        let mut s = st("say hello there friend");
        s.feed("yss\"");
        assert_eq!(s.text(), "\"say hello there friend\"");
        assert_eq!(s.cursor(), 1);
        // `ds` removes the pair and tracks the cursor character.
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("ds\"");
        assert_eq!(s.text(), "say hello there");
        assert_eq!(s.cursor(), 4);
        let mut s = st("f(a, (b, c), d)");
        s.set_cursor(6);
        s.feed("ds(");
        assert_eq!(s.text(), "f(a, b, c, d)");
        assert_eq!(s.cursor(), 5);
        // Dot-repeat replays `ds`.
        let mut s = st("say \"hello\" there\nsay \"hi\" there");
        s.set_cursor(5);
        s.feed("ds\"");
        s.feed("j.");
        assert_eq!(s.text(), "say hello there\nsay hi there");
        // `cs` swaps delimiters, padding per the new target.
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("cs\"'");
        assert_eq!(s.text(), "say 'hello' there");
        assert_eq!(s.cursor(), 5);
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("cs\"(");
        assert_eq!(s.text(), "say ( hello ) there");
        assert_eq!(s.cursor(), 6);
        // `gsa`/`gsd`/`gsr` aliases (Will's config).
        let mut s = st("say hello there friend");
        s.set_cursor(4);
        s.feed("gsaiw\"");
        assert_eq!(s.text(), "say \"hello\" there friend");
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("gsd\"");
        assert_eq!(s.text(), "say hello there");
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("gsr\")");
        assert_eq!(s.text(), "say (hello) there");
        // Visual `S` and `gsa` wrap the selection.
        let mut s = st("say hello there");
        s.set_cursor(4);
        s.feed("vllS\"");
        assert_eq!(s.text(), "say \"hel\"lo there");
        assert_eq!(s.cursor(), 5);
        assert_eq!(s.mode(), crate::Mode::Normal);
        let mut s = st("say hello there");
        s.set_cursor(4);
        s.feed("vllgsa\"");
        assert_eq!(s.text(), "say \"hel\"lo there");
        // Visual-line `S` wraps each line and parks at line start.
        let mut s = st("one\ntwo");
        s.feed("VjS\"");
        assert_eq!(s.text(), "\"one\"\n\"two\"");
        assert_eq!(s.cursor(), 0);
        // Esc cancels a pending surround without edits.
        let mut s = st("say \"hello\" there");
        s.set_cursor(5);
        s.feed("ds<Esc>");
        assert_eq!(s.text(), "say \"hello\" there");
        assert_eq!(s.cursor(), 5);
        // `ds` with no pair around is a no-op.
        let mut s = st("say hello there");
        s.set_cursor(5);
        s.feed("ds\"");
        assert_eq!(s.text(), "say hello there");
    }

    #[test]
    fn replay_star_search() {
        let mut s = st("hello world hello world");
        s.feed("w*");
        assert_eq!(s.cursor(), 18);
        assert_eq!(s.search().pattern(), r"\<world\>");
        s.feed("#");
        assert_eq!(s.cursor(), 6);
    }
}
