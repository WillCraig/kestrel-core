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
//! * Insert mode handles chars, `<CR>`, `<BS>`, and the vanilla
//!   `<C-H>` (= `<BS>`), `<C-W>` (delete word before cursor) and
//!   `<C-U>` (delete to line start) kills, recorded for dot-repeat
//!   like typed deletions (#352). Any other unmapped Ctrl key in
//!   Insert/Replace is not core-inserted: it surfaces as
//!   [`VimEffect::UnconsumedKey`] (and
//!   [`VimState::last_unconsumed_key`]) so the shell can fall back
//!   to its own handling (completion, `<C-^>` last-inserted text).
//!   Mapped keys (the mapping layer runs first) never reach that
//!   fallthrough.
//! * Macros `q`/`@`/`@@` are recorded as normalized notation and
//!   replayed with a hard budget (100k keys per top-level feed) plus
//!   a nesting-depth cap, so a self-referential macro cannot hang
//!   the editor or overflow the stack. A shared per-feed expansion
//!   budget across macro playback, dot-repeat and recursive
//!   mappings additionally bounds total work when playback
//!   *branches* (a recorded macro containing `@a` twice), which
//!   depth caps alone cannot (#494).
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
use crate::config::{Diagnostic, VimConfig};
use crate::easymotion::{
    candidates as easymotion_candidates, valid_target as easymotion_valid_target, EasymotionBegin,
    EasymotionCandidate, EasymotionKind,
};
use crate::ex::{execute_ex, parse_ex, AddressRange, ExCommand, ExContext, ExEffect};
use crate::keymap_vim::{
    action_to_command, Mapping, MappingTable, RhsToken, SCOPE_INSERT, SCOPE_NORMAL, SCOPE_OPERATOR,
    SCOPE_SELECT, SCOPE_VISUAL,
};
use crate::motion::{
    apply_motion, hidden_header_line, hidden_range_containing, hidden_total_lines,
    normalize_visible_line, opens_folds_on_land, parse_motion, visible_line_at_index,
    visible_line_index, GoalColumn, Motion, MotionContext, MotionSpec,
};
use crate::operator::{
    apply_operator_in_place, expand_range_over_folds, linewise_range, range_for_motion,
    range_for_text_object, OpRange, Operator, RangeKind, TextObjectKind, TextObjectSpec,
};
use crate::options::VimOptions;
use crate::plugins::{self, SurroundTarget};
use crate::register::{apply_put, Action, RegisterContent, RegisterName, Registers};
use crate::search::{word_at, word_search_pattern, SearchDirection, SearchOptions, SearchState};
use crate::sneak::sneak_target;
use crate::surround::{
    add_surround, change_surround, delete_surround, surround_lines, surround_pair,
};
use crate::text::*;
use crate::visual::{
    apply_visual_operator, block_span_hidden_lines, expand_visual_selection_over_folds, VisualKind,
    VisualState,
};
use crate::whichkey::WhichKeyEntry;
use std::collections::{HashMap, VecDeque};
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
    /// `<A-x>` (Alt/Option; letter stored lowercase).
    Alt(char),
    /// `<Left>`.
    Left,
    /// `<Right>`.
    Right,
    /// `<Up>`.
    Up,
    /// `<Down>`.
    Down,
    /// `<Home>`.
    Home,
    /// `<End>`.
    End,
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
            Key::Alt(c) => format!("<A-{}>", c.to_ascii_lowercase()),
            Key::Left => "<Left>".into(),
            Key::Right => "<Right>".into(),
            Key::Up => "<Up>".into(),
            Key::Down => "<Down>".into(),
            Key::Home => "<Home>".into(),
            Key::End => "<End>".into(),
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
        "left" => Some(Key::Left),
        "right" => Some(Key::Right),
        "up" => Some(Key::Up),
        "down" => Some(Key::Down),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "space" => Some(Key::Char(' ')),
        "lt" => Some(Key::Char('<')),
        "bar" => Some(Key::Char('|')),
        _ => {
            let mut it = lower.chars();
            match (it.next(), it.next()) {
                (Some('c'), Some('-')) => {
                    let c = it.next()?;
                    if it.next().is_none() {
                        return Some(Key::Ctrl(c));
                    }
                    None
                }
                (Some('a') | Some('m'), Some('-')) => {
                    let c = it.next()?;
                    if it.next().is_none() {
                        return Some(Key::Alt(c));
                    }
                    None
                }
                _ => None,
            }
        }
    }
}

// `FoldAction` lives with the editor's pure fold model so both engines
// run one transition (issue #741); re-exported here for existing paths.
pub use kestrel_editor::{FoldAction, FoldState, FOLD_LEVEL_ALL_OPEN};

/// Newlines in the byte span `range` of `text` (clamped); used to
/// compute a fold-remap hunk's line delta.
fn newline_count_in(text: &str, range: std::ops::Range<usize>) -> usize {
    let start = range.start.min(text.len());
    let end = range.end.min(text.len()).max(start);
    text.as_bytes()[start..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

/// The [`FoldAction`] for the second char of a `z…` fold command, or
/// `None` when `c` is not a fold command char (`zt`/`zz`/`zb` scroll
/// instead; anything else stays a consumed no-op).
fn fold_action(c: char) -> Option<FoldAction> {
    Some(match c {
        'c' => FoldAction::Close,
        'o' => FoldAction::Open,
        'a' => FoldAction::Toggle,
        'C' => FoldAction::CloseRecursive,
        'O' => FoldAction::OpenRecursive,
        'A' => FoldAction::ToggleRecursive,
        'v' => FoldAction::OpenAtCursor,
        'x' => FoldAction::Update,
        'X' => FoldAction::Reset,
        'm' => FoldAction::FoldMore,
        'r' => FoldAction::FoldLess,
        'M' => FoldAction::CloseAll,
        'R' => FoldAction::OpenAll,
        _ => return None,
    })
}

/// Side effects the shell must perform (file ops) or display (messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VimEffect {
    /// `:w` — write the buffer (optionally to `path`).
    Write {
        /// Optional `:w file` path.
        path: Option<String>,
        /// 0-based inclusive line range for a ranged write
        /// (`:1,2w`); `None` writes the whole buffer (issue #645).
        range: Option<(usize, usize)>,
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
        /// Resolved line range to write (see [`VimEffect::Write`]).
        range: Option<(usize, usize)>,
    },
    /// `:e` — open/reload a file.
    Edit {
        /// Path to open (`None` = reload current).
        path: Option<String>,
        /// `!` discards changes.
        force: bool,
    },
    /// `gf`/`gF` — open the file named under the cursor (#531).
    /// The engine never touches the filesystem: it extracts the
    /// file name at the cursor and resolves it lexically, and the
    /// shell opens the result (reporting its own error when the
    /// file does not exist, like Vim's `E447`).
    OpenFile {
        /// Lexically resolved path: the raw name joined onto the
        /// current file's directory, else onto the workspace root
        /// ([`VimState::set_workspace_root`]), else as written
        /// (`./` stripped). Absolute names are normalised and
        /// `~`/`~/…` names pass through for the shell to expand.
        path: String,
        /// The file name exactly as written under the cursor,
        /// before resolution. The shell can join this onto the
        /// workspace root itself when `path` does not open (e.g.
        /// a project-relative mention seen from a file in a
        /// subdirectory).
        raw: String,
    },
    /// `gx` — open the URL under the cursor (#740, following the
    /// `gf` precedent of #531). The engine never opens anything
    /// itself: it extracts the `scheme://…` span at the cursor and
    /// the shell opens the result in a browser (reporting its own
    /// failure when no handler exists).
    OpenUrl {
        /// The URL exactly as written under the cursor (any
        /// surrounding quotes/brackets and trailing sentence
        /// punctuation excluded).
        url: String,
    },
    /// `:bd[elete]` — delete a buffer (#532). The target is carried
    /// verbatim for the shell, which owns the buffer list: `range`
    /// is the leading buffer-number address (`:2bd`, `:%bd`), `name`
    /// the buffer-name argument (`:bd foo.txt`); both `None` means
    /// the current buffer. `force` is `!`. (Replaces the former
    /// argument-discarding `buffer.close` command emission, which
    /// closed the current buffer even for `:bd <file>`.)
    BufferDelete {
        /// Leading buffer-number address range, if typed.
        range: Option<AddressRange>,
        /// Verbatim buffer-name argument, if typed.
        name: Option<String>,
        /// `!` was given.
        force: bool,
    },
    /// `:buffer {name}` — switch to a buffer (#739). Same
    /// verbatim-target contract as [`VimEffect::BufferDelete`]:
    /// `range` is the leading buffer-number address (`:2buffer`),
    /// `name` the buffer-name argument; both `None` means the
    /// current buffer.
    BufferSwitch {
        /// Leading buffer-number address range, if typed.
        range: Option<AddressRange>,
        /// Verbatim buffer-name argument, if typed.
        name: Option<String>,
        /// `!` was given.
        force: bool,
    },
    /// A status-bar message (errors, counts).
    Message(String),
    /// A Kestrel command for the shell to run (tab/window switching,
    /// `<Action>` translations, history/register listings, …).
    /// (`:bd` is the typed [`VimEffect::BufferDelete`] since #532.)
    /// Command ids are the registry ids in
    /// [`crate::keymap_vim::ideavim_command_specs`].
    Command(String),
    /// A key the engine did not consume: an unmapped Ctrl key in
    /// Insert/Replace mode (issue #352). The key changed nothing —
    /// the shell may handle it itself (completion next/prev when
    /// unmapped, `<C-^>` insert-last-inserted-text, …) instead of
    /// the key being silently swallowed. Mapped keys and the
    /// built-in Insert Ctrl keys (`<C-H>`/`<C-W>`/`<C-U>`/`<C-C>`)
    /// never produce this effect.
    UnconsumedKey(Key),
    /// A completed yank under `set highlightedyank` (#459): the
    /// shell flashes these char ranges briefly. Only emitted when
    /// the option is on; ranges are `[start, end)` char offsets in
    /// the (unchanged) buffer, one per visual segment.
    YankHighlight {
        /// Yanked char ranges.
        ranges: Vec<(usize, usize)>,
    },
    /// A `z…` fold command (issue #741): the engine applied the action
    /// to its own fold snapshot immediately and still reports it to the
    /// shell, which owns fold state and rendering (the follow-up half of
    /// #741). Text, cursor and viewport are unchanged. `line` is the
    /// 0-based cursor line when the command dispatched — for the
    /// buffer-wide actions ([`FoldAction::CloseAll`]/
    /// [`FoldAction::OpenAll`]/[`FoldAction::FoldMore`]/
    /// [`FoldAction::FoldLess`]) it is carried for uniformity and the
    /// shell may ignore it. `count` is the typed count (`count` before
    /// the command), if any.
    Fold {
        /// The fold operation the typed command denotes.
        action: FoldAction,
        /// 0-based cursor line at dispatch.
        line: usize,
        /// Typed count before the command, if any.
        count: Option<NonZeroUsize>,
    },
}

impl From<&ExEffect> for VimEffect {
    fn from(e: &ExEffect) -> Self {
        match e {
            ExEffect::Write { path, range } => VimEffect::Write {
                path: path.clone(),
                range: *range,
            },
            ExEffect::Quit => VimEffect::Quit,
            ExEffect::WriteQuit {
                only_if_modified,
                force,
                path,
                range,
            } => VimEffect::WriteQuit {
                only_if_modified: *only_if_modified,
                force: *force,
                path: path.clone(),
                range: *range,
            },
            ExEffect::Edit { path, force } => VimEffect::Edit {
                path: path.clone(),
                force: *force,
            },
            ExEffect::BufferDelete { range, name, force } => VimEffect::BufferDelete {
                range: range.clone(),
                name: name.clone(),
                force: *force,
            },
            ExEffect::BufferSwitch { range, name, force } => VimEffect::BufferSwitch {
                range: range.clone(),
                name: name.clone(),
                force: *force,
            },
            ExEffect::Command(id) => VimEffect::Command((*id).to_string()),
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

/// One undo-history state: `(text, cursor, undo sequence number of
/// that state)` — see `VimState::undo_seq` (issue #737).
type UndoSnapshot = (String, usize, i64);

/// An in-flight insert session (for dot-repeat and count repetition).
#[derive(Debug, Clone)]
struct InsertSession {
    /// Dot builder (None for visual-origin inserts we do not repeat).
    dot: Option<DotChange>,
    /// Text snapshot at session start (one undo unit per session).
    undo_snapshot: UndoSnapshot,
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
    /// Motion done, `t` typed; collecting the tag input (`span`,
    /// `span class="x"`) up to `>` (#630).
    AddAwaitTag {
        range: OpRange,
        body_after: String,
        buf: String,
    },
    /// `ds`/`gsd` seen; awaiting the delimiter to remove.
    DeleteAwaitChar,
    /// `cs`/`gsr` seen; awaiting the old delimiter.
    ChangeAwaitOld,
    /// Old delimiter captured; awaiting the new one.
    ChangeAwaitNew { old: char },
    /// `t` typed for the new target; collecting its tag input up to
    /// `>` (#630). `old == 't'` means the old target is a tag pair.
    ChangeAwaitNewTag { old: char, buf: String },
}

/// Pending `f`/`F`/`t`/`T` find.
#[derive(Debug, Clone)]
struct PendingFind {
    kind: FindOf,
    op: Option<OpCtx>,
    motion_count: Option<usize>,
    /// Plug-origin `(easymotion-f)` jump (#473): completion offers
    /// labels instead of landing first-match when labels are active.
    easymotion: bool,
}

/// Pending mark jump (`'a` / `` `a `` typed, name still to come).
#[derive(Debug, Clone)]
struct PendingMark {
    /// `` `a `` (exact position) vs `'a` (line / first non-blank).
    exact: bool,
    op: Option<OpCtx>,
    motion_count: Option<usize>,
}

/// Pending sneak target: collecting the two target characters after
/// `s`/`S` (issue #209).
#[derive(Debug, Clone)]
struct PendingSneak {
    backward: bool,
    buf: String,
    op: Option<OpCtx>,
    motion_count: Option<usize>,
    /// Plug-origin `(easymotion-s)` jump (#473): completion offers
    /// labels instead of landing first-match when labels are active.
    easymotion: bool,
}

/// The last completed sneak jump, for `;`/`,` repeat (#209).
#[derive(Debug, Clone)]
struct LastSneak {
    backward: bool,
    target: String,
}

/// A pending easymotion label choice (issue #473): every match of
/// `target` ahead of the cursor carries a label and the next
/// keypress(es) resolve one. `op` is the operator captured when the
/// session began (`d<Plug>(easymotion-s)…`), if any; `body_after`
/// is the dot-repeat motion body skeleton (e.g. `saa`) with the
/// typed label appended at resolution.
#[derive(Debug, Clone)]
struct PendingEasymotion {
    kind: EasymotionKind,
    target: String,
    candidates: Vec<EasymotionCandidate>,
    /// Label prefix typed so far (two-char labels narrow stepwise).
    typed: String,
    op: Option<OpCtx>,
    body_after: String,
}

#[derive(Debug, Clone, Copy)]
enum FindOf {
    ToNext,
    ToPrev,
    TillNext,
    TillPrev,
}

/// A pending plugin operator (commentary `gc`) awaiting its motion.
#[derive(Debug, Clone, Copy)]
enum PluginOp {
    /// `gc{motion}` — toggle comments over the motion's range.
    Comment { op_count: Option<usize> },
}

/// A surround job whose target range (or old pair) is known and only
/// the delimiter/tag is still to come.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SurroundJob {
    /// Wrap this char range (`ys{motion}` / `yss`).
    WrapRange {
        start: usize,
        end: usize,
        dot: Option<String>,
    },
    /// Change an existing pair to a new one (`cs{old}` typed).
    ChangeNew { old: char },
}

/// Pending surround state (see [`VimState::dispatch_surround`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SurroundPending {
    /// `ys` typed; awaiting a motion or text object.
    Motion { count: Option<usize> },
    /// Range/old-target known; awaiting the delimiter char.
    Char(SurroundJob),
    /// Awaiting a tag name (terminated by `>` or `<CR>`).
    Tag { job: SurroundJob, buf: String },
    /// Visual `S`/`<Plug>VSurround` typed; awaiting the delimiter.
    VisualChar,
    /// Visual surround awaiting a tag name.
    VisualTag { buf: String },
    /// `ds` typed; awaiting the pair char to delete.
    DeleteChar,
    /// `cs` typed; awaiting the old-pair char.
    ChangeOld,
}

/// Pending `/` or `?` input.
#[derive(Debug, Clone)]
struct SearchInput {
    dir: SearchDirection,
    origin: usize,
    buf: String,
    count: Option<usize>,
    /// `<Up>`/`<Down>` history navigation (#623): index into the
    /// search history while a recalled entry is being edited
    /// (`None` = the in-progress line), plus that line's saved text.
    hist_pos: Option<usize>,
    hist_saved: String,
}

/// Total *nested* macro-playback / dot-repeat / recursive-mapping
/// expansions allowed per top-level feed (#494). Depth caps (50)
/// bound nesting but not branching: a macro containing `@a` twice
/// expands exponentially many times inside the 100k key budget,
/// each entry doing O(text) insert bookkeeping — a hang on one
/// keystroke feed. Counting only nested entries (depth > 0 at
/// entry) leaves repeated top-level playback (`@a` pressed many
/// times in one feed) to the key budget, where it belongs.
const MAX_EXPANSIONS_PER_FEED: usize = 512;

/// Rounds of buffered-exact-mapping execution allowed while
/// reprocessing one arriving key in `feed_mapped` (#675). The
/// re-buffering ping-pong this bounds recursed without limit
/// (depth counters reset between rounds) and overflowed the stack.
const MAX_FEED_MAPPED_ROUNDS: usize = 50;

/// The full Vim replay state over one buffer.
pub struct VimState {
    text: String,
    /// Bumped at every text mutation site (issue #410): the bridge
    /// compares it against the version at its last sync to prove
    /// "Vim text unchanged" in O(1) instead of copying + comparing
    /// the whole document per feed. Wrapping arithmetic: equality
    /// after 2^64 mutations is the only aliasing risk.
    text_version: u64,
    cursor: usize,
    mode: crate::Mode,
    motion_ctx: MotionContext,
    registers: Registers,
    search: SearchState,
    shiftwidth: usize,
    /// Whether `shiftwidth` was chosen explicitly — an ideavimrc /
    /// `:set` line (mirrored from `VimOptions`) or a
    /// `set_shiftwidth` call — as opposed to the default or the
    /// per-language width derived from the file name. A derived
    /// width only fills in while this is false.
    shiftwidth_explicit: bool,
    page_lines: usize,
    /// 0-based line at the top of the screen, for `H`/`M`/`L`
    /// and `zt`/`zz`/`zb` (#528); synced to `motion_ctx`.
    viewport_top: usize,
    visual: Option<VisualState>,
    last_visual: Option<LastVisual>,
    count: Option<usize>,
    op_count: Option<usize>,
    register_prefix: Option<(RegisterName, String)>,
    pending_operator: Option<OpCtx>,
    pending_find: Option<PendingFind>,
    pending_mark: Option<PendingMark>,
    pending_set_mark: bool,
    pending_g: bool,
    /// `[`/`]` seen, awaiting the second bracket-motion
    /// character (`[[`, `[]`, `[{`, `]]`, `][`, `]}`, #523).
    pending_bracket: Option<char>,
    pending_textobj: Option<(bool, Option<OpCtx>, Option<usize>)>,
    pending_gs_surround: bool,
    pending_visual_surround: bool,
    pending_gs_visual: bool,
    sneak_enabled: bool,
    pending_sneak: Option<PendingSneak>,
    last_sneak: Option<LastSneak>,
    /// Easymotion label overlay opt-in (#473): when on, a typed
    /// forward sneak gesture labels every match instead of landing
    /// on the first. API-level only — the `set easymotion` option
    /// belongs to the #460 plug-mapping work.
    easymotion_overlay: bool,
    pending_easymotion: Option<PendingEasymotion>,
    pending_search: Option<SearchInput>,
    pending_ex: Option<String>,
    /// The pending ex prompt was opened from Visual (`'<,'>`
    /// prefilled): Enter ends the visual selection first (Vim
    /// sets `'<`/`'>` from it), Esc returns to it untouched.
    pending_ex_from_visual: bool,
    /// `<C-V>` typed in the ex prompt: the next key is inserted
    /// literally (Vim's cmdline quoting, e.g. `<C-V><Esc>` inside
    /// a `:normal` argument).
    pending_ex_quote: bool,
    /// Executed ex commands, oldest first (#623): the `<Up>`/
    /// `<Down>` history for the `:` prompt (the search prompt uses
    /// `SearchState`'s history). Capped like the search history.
    ex_history: Vec<String>,
    /// Ex-prompt history navigation (#623): index into
    /// `ex_history` while editing a recalled entry.
    ex_hist_pos: Option<usize>,
    /// Ex-prompt line saved when history navigation started.
    ex_hist_saved: String,
    /// Non-zero while a `:g`/`:normal` range loop runs: inner undo
    /// snapshots are suppressed so the whole loop is one undo.
    undo_suppress: usize,
    pending_register_name: bool,
    pending_macro: Option<MacroKind>,
    pending_replace: bool,
    /// Insert `<C-r>` typed, awaiting the register-name key (#518).
    pending_insert_register: bool,
    /// Insert `<C-o>` typed: the next Normal command runs, then
    /// Insert resumes (#518).
    insert_normal_once: bool,
    /// Set on the `<C-o>` key itself so the resume check cannot fire
    /// before any Normal command has run (#518).
    ctrl_o_fresh: bool,
    /// Jump list positions (char offsets) + navigation index
    /// (`<C-o>`/`<C-i>`, issue #520); `None` index = at present.
    jump_list: Vec<usize>,
    jump_index: Option<usize>,
    /// Change list positions + navigation index (`g;`/`g,`,
    /// issue #520); `None` index = at present.
    change_list: Vec<usize>,
    change_index: Option<usize>,
    insert_session: Option<InsertSession>,
    /// Cursor offset where the last Insert/Replace session ended
    /// (`gi` target, issue #627); `None` until the first session.
    last_insert_pos: Option<usize>,
    last_change: Option<DotChange>,
    last_substitute: Option<String>,
    filename: Option<String>,
    /// Workspace root joined onto relative `gf` names when the
    /// current file has no directory component (#531).
    workspace_root: Option<String>,
    /// commentstring for gcc/gc (#98); default from the file name.
    commentstring: String,
    commentstring_explicit: bool,
    modified: bool,
    undo_stack: VecDeque<UndoSnapshot>,
    redo_stack: VecDeque<UndoSnapshot>,
    /// Undo sequence number of the current text state (issue
    /// #737): 0 is the initial state and each recorded change
    /// takes the next number; undone states keep their numbers
    /// on the redo stack, so `:undo {N}` can jump either
    /// direction within the retained branch. Advisory only —
    /// `u`/`<C-R>` run off the stacks themselves.
    undo_seq: i64,
    /// Highest undo sequence number ever assigned (monotonic,
    /// never reused after a branch).
    undo_seq_high: i64,
    recording: Option<char>,
    macros: HashMap<char, Vec<Key>>,
    last_macro: Option<char>,
    /// Last executed ex command, for `@:` (issue #628).
    last_ex_command: Option<String>,
    macro_depth: usize,
    dot_depth: usize,
    /// Remaining macro/dot/mapping expansions for the current
    /// top-level feed (#494): depth caps bound nesting, this bounds
    /// branching playback (`@a@a` inside `a`) whose total work is
    /// exponential in depth.
    expansion_budget: usize,
    /// Whether the expansion budget already reported `E223` in
    /// this feed (reported once, not per blocked expansion).
    expansion_capped: bool,
    key_budget: usize,
    confirmations: std::collections::VecDeque<bool>,
    take_op_motion_count: Option<usize>,
    effects: Vec<VimEffect>,
    /// IdeaVim config layer (#96): options, mappings, which-key.
    options: VimOptions,
    /// Snapshot of the editor-owned fold state (issue #741, slice 5).
    /// Kept in sync by the bridge and updated immediately by `z…` fold
    /// commands and text edits so one feed sees its own changes.
    fold_state: FoldState,
    /// Snapshot version last copied into `motion_ctx.hidden_lines`
    /// (issue #741, slice 6): rebuilt on fold-state change, not per key.
    motion_fold_version: u64,
    mapping_table: MappingTable,
    which_key_model: crate::whichkey::WhichKeyModel,
    /// Keys buffered as a possible mapping prefix.
    mapping_buffer: Vec<Key>,
    /// Fake-clock time (ms) when the mapping buffer last grew.
    mapping_since_ms: u64,
    /// Current fake-clock time (ms); advanced only by `*_at` feeds.
    now_ms: u64,
    /// Recursive-mapping expansion depth (also suppresses macro
    /// recording capture for expanded keys).
    mapping_depth: usize,
    /// The last config applied via `load_ideavimrc`/`apply_config`
    /// (#305), retained so a bridge reseed after an external edit
    /// can restore mappings/options instead of reverting to Vim
    /// defaults.
    applied_config: Option<crate::config::VimConfig>,
    /// `InsertEnter` autocmd timeout override, if configured.
    insert_timeout: Option<bool>,
    /// `InsertLeave` autocmd timeout override, if configured.
    normal_timeout: Option<bool>,
    /// `<C-w>` typed, awaiting the window command char.
    pending_ctrl_w: bool,
    /// `z` typed, awaiting the `z…` command char (scroll, or fold
    /// via [`VimEffect::Fold`], #741).
    pending_z: bool,
    /// `Z` typed, awaiting `Z` (write + quit) or `Q` (quit) (#624).
    pending_zz: bool,
    /// `gs` typed (built-in fallback), awaiting `a`/`d`/`r`.
    pending_gs: bool,
    /// Pending commentary `gc` operator.
    pending_plugin_op: Option<PluginOp>,
    /// Pending surround sequence.
    pending_surround: Option<SurroundPending>,
    /// Soft-wrap width in columns for `gj`/`gk` (0 = no wrap).
    wrap_width: usize,
    /// The most recent unconsumed key dispatched during the latest
    /// top-level feed (issue #352), cleared when a new top-level
    /// key starts. `None` when the last key was consumed — or is
    /// still buffered as a mapping prefix, not yet dispatched.
    last_unconsumed_key: Option<Key>,
}

#[derive(Debug, Clone, Copy)]
enum MacroKind {
    Record,
    Play,
}

/// Char offset of the start of the line containing `cursor`
/// (the char after the preceding `'\n'`, or 0), for insert-mode
/// line-bounded deletions (#352).
fn line_start_char(text: &str, cursor: usize) -> usize {
    let end = byte_of_char(text, cursor);
    let start_byte = text[..end].rfind('\n').map_or(0, |i| i + 1);
    text[..start_byte].chars().count()
}

/// Char class for insert-mode `<C-W>` word deletion (#352):
/// 0 blank (space/tab), 1 word (alphanumeric or `_`, Vim's default
/// `iskeyword` core), 2 other (punctuation and symbols).
fn insert_word_class(c: char) -> u8 {
    if c == ' ' || c == '\t' {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Char offset where an Insert `<C-W>` deletion starts (#352):
/// from `cursor` back over any blanks, then over the run of
/// same-class non-blank chars before them — all within the current
/// line, so at line start nothing is deleted (no line join). This
/// matches Vim: mid-word deletes to the word start; after blanks it
/// deletes the blanks and the preceding word run (word chars, or a
/// punctuation run such as `->`).
fn word_before_start(text: &str, cursor: usize) -> usize {
    let end = byte_of_char(text, cursor);
    let start_byte = text[..end].rfind('\n').map_or(0, |i| i + 1);
    let prefix: Vec<char> = text[start_byte..end].chars().collect();
    let mut i = prefix.len();
    while i > 0 && insert_word_class(prefix[i - 1]) == 0 {
        i -= 1;
    }
    if i > 0 {
        let class = insert_word_class(prefix[i - 1]);
        while i > 0 && insert_word_class(prefix[i - 1]) == class {
            i -= 1;
        }
    }
    text[..start_byte].chars().count() + i
}

/// A scalar value in a `:echo` expression (issue #737): Vim's
/// number/string/bool kinds — all the config `let` layer and
/// `&option` lookups can produce.
#[derive(Debug, Clone, PartialEq)]
enum EchoValue {
    Number(i64),
    Text(String),
    Bool(bool),
}

impl EchoValue {
    fn display(&self) -> String {
        match self {
            EchoValue::Number(n) => n.to_string(),
            EchoValue::Text(s) => s.clone(),
            EchoValue::Bool(b) => {
                if *b {
                    "v:true".to_string()
                } else {
                    "v:false".to_string()
                }
            }
        }
    }

    /// Vim coercion to number: strings parse a leading Vim
    /// integer (see [`echo_str_to_number`]), bools are 1/0.
    fn to_number(&self) -> i64 {
        match self {
            EchoValue::Number(n) => *n,
            EchoValue::Bool(b) => i64::from(*b),
            EchoValue::Text(s) => echo_str_to_number(s),
        }
    }
}

/// Saturating value of a digit run in `radix` (run must already
/// contain only digits valid for the radix).
fn radix_run_value(run: &str, radix: i64) -> i64 {
    let mut value: i64 = 0;
    for c in run.chars() {
        let digit = c.to_digit(radix as u32).unwrap_or(0) as i64;
        value = value.saturating_mul(radix).saturating_add(digit);
    }
    value
}

/// Value of a bare decimal digit run under Vim's literal rules:
/// a leading `0` reads as octal, unless the run contains `8`/`9`,
/// in which case it falls back to decimal (`019` → 19, probed).
fn bare_number_value(run: &str) -> i64 {
    if run.len() > 1 && run.starts_with('0') && run.chars().all(|c| ('0'..='7').contains(&c)) {
        radix_run_value(run, 8)
    } else {
        radix_run_value(run, 10)
    }
}

/// Vim string→number conversion (eval.txt, probed): no leading
/// whitespace is skipped (`' 12' + 0` → 0) and a leading `+` is
/// not a sign (`'+8' + 0` → 0); `-` negates. `0x`/`0o`/`0b`
/// prefixes and the leading-`0` octal rule apply, parsing stops
/// at the first invalid digit (`'0b102' + 0` → 2).
fn echo_str_to_number(s: &str) -> i64 {
    let (negative, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let magnitude = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        radix_run_value(radix_prefix(hex, 16), 16)
    } else if let Some(oct) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
        radix_run_value(radix_prefix(oct, 8), 8)
    } else if let Some(bin) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
        radix_run_value(radix_prefix(bin, 2), 2)
    } else {
        let run: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        bare_number_value(&run)
    };
    if negative {
        magnitude.wrapping_neg()
    } else {
        magnitude
    }
}

/// Whether `s` is a non-empty run of ASCII digits (a Vim `{N}`
/// undo argument is exactly this; `-1`/`+1` are E488, probed).
fn ex_all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a digit run, saturating to `i64::MAX` on overflow
/// (Vim clamps its undo number the same way, probed).
fn ex_parse_clamped(s: &str) -> i64 {
    s.parse::<i64>().unwrap_or(i64::MAX)
}

/// Leading slice of `s` containing only digits valid for `radix`.
fn radix_prefix(s: &str, radix: u32) -> &str {
    let end = s
        .char_indices()
        .take_while(|(_, c)| c.is_digit(radix))
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    &s[..end]
}

/// Recursive-descent parser for the `:echo` expression subset
/// (issue #737), probed against Vim 9.1: string/number literals
/// (decimal, leading-`0` octal with the `8`/`9` decimal fallback,
/// `0x`/`0o`/`0b`), `g:name` and bare `name` variables, `&option`,
/// unary `-`/`+`/`!`, `*` `/` `%`, and `+` `-` `.`/`..`
/// concatenation — the last three share one left-associative
/// precedence level in Vim (probed: `1 + 2 . 3` is `(1+2).3` →
/// `"33"`, but `'x' . 1 + 2` is `('x'.1)+2` → `2`). Multiple
/// space-separated expressions evaluate left to right and join
/// with single spaces, like Vim. Division by zero yields
/// ±`i64::MAX` by dividend sign and modulo by zero yields 0
/// (both Vim-probed); other arithmetic wraps.
struct EchoParser<'a> {
    chars: Vec<char>,
    pos: usize,
    source: String,
    state: &'a VimState,
}

impl<'a> EchoParser<'a> {
    fn new(text: &str, state: &'a VimState) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
            source: text.to_string(),
            state,
        }
    }

    fn invalid(&self) -> String {
        format!("E15: Invalid expression: {:?}", self.source)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.pos >= self.chars.len()
    }

    /// One top-level expression: `+`, `-` and `.`/`..`
    /// concatenation share one left-associative level.
    fn parse_expr(&mut self) -> Result<EchoValue, String> {
        let mut lhs = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(op @ ('+' | '-')) => {
                    self.bump();
                    let rhs = self.parse_term()?.to_number();
                    let l = lhs.to_number();
                    lhs = EchoValue::Number(if op == '+' {
                        l.wrapping_add(rhs)
                    } else {
                        l.wrapping_sub(rhs)
                    });
                }
                Some('.') => {
                    self.bump();
                    if self.peek() == Some('.') {
                        self.bump(); // `..` is the same operator
                    }
                    let rhs = self.parse_term()?;
                    lhs = EchoValue::Text(format!("{}{}", lhs.display(), rhs.display()));
                }
                _ => return Ok(lhs),
            }
        }
    }

    fn parse_term(&mut self) -> Result<EchoValue, String> {
        let mut lhs = self.parse_factor()?;
        loop {
            self.skip_ws();
            let op = match self.peek() {
                Some(op @ ('*' | '/' | '%')) => op,
                _ => return Ok(lhs),
            };
            self.bump();
            let rhs = self.parse_factor()?.to_number();
            let l = lhs.to_number();
            lhs = EchoValue::Number(match op {
                '*' => l.wrapping_mul(rhs),
                '/' => {
                    if rhs == 0 {
                        if l < 0 {
                            i64::MIN + 1
                        } else {
                            i64::MAX
                        }
                    } else {
                        l.wrapping_div(rhs)
                    }
                }
                _ => {
                    if rhs == 0 {
                        0
                    } else {
                        l.wrapping_rem(rhs)
                    }
                }
            });
        }
    }

    fn parse_factor(&mut self) -> Result<EchoValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('-') => {
                self.bump();
                Ok(EchoValue::Number(
                    self.parse_factor()?.to_number().wrapping_neg(),
                ))
            }
            Some('+') => {
                self.bump();
                Ok(EchoValue::Number(self.parse_factor()?.to_number()))
            }
            Some('!') => {
                self.bump();
                Ok(EchoValue::Number(
                    if self.parse_factor()?.to_number() == 0 {
                        1
                    } else {
                        0
                    },
                ))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<EchoValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('(') => {
                self.bump();
                let value = self.parse_expr()?;
                self.skip_ws();
                if self.bump() != Some(')') {
                    return Err(self.invalid());
                }
                Ok(value)
            }
            Some('"') => Ok(EchoValue::Text(self.parse_double_quoted()?)),
            Some('\'') => Ok(EchoValue::Text(self.parse_single_quoted()?)),
            Some(c) if c.is_ascii_digit() => self.parse_number_literal(),
            Some('&') => {
                self.bump();
                let name = self.take_ident(false);
                if name.is_empty() {
                    return Err(self.invalid());
                }
                self.state.option_echo(&name)
            }
            Some(c) if c.is_alphabetic() || c == '_' => {
                let name = self.take_ident(true);
                self.state.variable_echo(&name)
            }
            _ => Err(self.invalid()),
        }
    }

    /// A Vim number literal (probed): `0x` hex, `0o` octal, `0b`
    /// binary, else a decimal run with the leading-`0` octal rule
    /// ([`bare_number_value`]). A radix prefix with no digits, or
    /// a letter/digit glued to the run (`0o18`, `1e3`), is E15 —
    /// unlike string conversion, literals do not stop early.
    fn parse_number_literal(&mut self) -> Result<EchoValue, String> {
        let radix: Option<i64> = if self.peek() == Some('0') {
            match self.chars.get(self.pos + 1) {
                Some('x' | 'X') => Some(16),
                Some('o' | 'O') => Some(8),
                Some('b' | 'B') => Some(2),
                _ => None,
            }
        } else {
            None
        };
        let value = match radix {
            Some(radix) => {
                self.bump(); // leading `0`
                self.bump(); // radix letter
                let mut run = String::new();
                while let Some(c) = self.peek() {
                    if !c.is_digit(radix as u32) {
                        break;
                    }
                    run.push(c);
                    self.bump();
                }
                if run.is_empty() {
                    return Err(self.invalid());
                }
                radix_run_value(&run, radix)
            }
            None => {
                let mut run = String::new();
                while let Some(c) = self.peek() {
                    if !c.is_ascii_digit() {
                        break;
                    }
                    run.push(c);
                    self.bump();
                }
                bare_number_value(&run)
            }
        };
        if matches!(self.peek(), Some(c) if c.is_alphanumeric() || c == '_') {
            return Err(self.invalid());
        }
        Ok(EchoValue::Number(value))
    }

    fn take_ident(&mut self, colons: bool) -> String {
        let mut name = String::new();
        while let Some(c) = self.peek() {
            if c.is_alphanumeric() || c == '_' || (colons && c == ':') {
                name.push(c);
                self.bump();
            } else {
                break;
            }
        }
        name
    }

    /// Vim double-quoted string: `\n` `\t` `\r` `\e` `\\` `\"`
    /// and up-to-three-digit octal escapes; any other escaped
    /// char stands for itself (Vim-probed: `\q` → `q`).
    fn parse_double_quoted(&mut self) -> Result<String, String> {
        self.bump(); // opening quote
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.invalid()),
                Some('"') => return Ok(out),
                Some('\\') => match self.peek() {
                    None => return Err(self.invalid()),
                    Some('n') => {
                        self.bump();
                        out.push('\n');
                    }
                    Some('t') => {
                        self.bump();
                        out.push('\t');
                    }
                    Some('r') => {
                        self.bump();
                        out.push('\r');
                    }
                    Some('e') => {
                        self.bump();
                        out.push('\x1b');
                    }
                    Some('\\') => {
                        self.bump();
                        out.push('\\');
                    }
                    Some('"') => {
                        self.bump();
                        out.push('"');
                    }
                    Some('0'..='7') => {
                        let mut value: u32 = 0;
                        for _ in 0..3 {
                            match self.peek() {
                                Some(d @ '0'..='7') => {
                                    self.bump();
                                    value = value * 8 + (d as u32 - '0' as u32);
                                }
                                _ => break,
                            }
                        }
                        out.push(char::from_u32(value).unwrap_or('\0'));
                    }
                    Some(other) => {
                        self.bump();
                        out.push(other);
                    }
                },
                Some(c) => out.push(c),
            }
        }
    }

    /// Vim single-quoted string: fully literal except `''` for
    /// one quote (`'it''s'` → `it's`).
    fn parse_single_quoted(&mut self) -> Result<String, String> {
        self.bump(); // opening quote
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.invalid()),
                Some('\'') => {
                    if self.peek() == Some('\'') {
                        self.bump();
                        out.push('\'');
                    } else {
                        return Ok(out);
                    }
                }
                Some(c) => out.push(c),
            }
        }
    }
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
            text_version: 0,
            cursor: 0,
            mode: crate::Mode::Normal,
            motion_ctx: MotionContext::default(),
            registers: Registers::new(),
            search: SearchState::new(search_options),
            shiftwidth: 8,
            shiftwidth_explicit: false,
            page_lines: 10,
            viewport_top: 0,
            visual: None,
            last_visual: None,
            count: None,
            op_count: None,
            register_prefix: None,
            pending_operator: None,
            pending_find: None,
            pending_mark: None,
            pending_set_mark: false,
            pending_g: false,
            pending_bracket: None,
            pending_textobj: None,
            pending_gs_surround: false,
            pending_visual_surround: false,
            pending_gs_visual: false,
            sneak_enabled: false,
            pending_sneak: None,
            last_sneak: None,
            easymotion_overlay: false,
            pending_easymotion: None,
            pending_search: None,
            pending_ex: None,
            pending_ex_from_visual: false,
            pending_ex_quote: false,
            ex_history: Vec::new(),
            ex_hist_pos: None,
            ex_hist_saved: String::new(),
            undo_suppress: 0,
            pending_register_name: false,
            pending_macro: None,
            pending_replace: false,
            pending_insert_register: false,
            insert_normal_once: false,
            ctrl_o_fresh: false,
            jump_list: Vec::new(),
            jump_index: None,
            change_list: Vec::new(),
            change_index: None,
            insert_session: None,
            last_insert_pos: None,
            last_change: None,
            last_substitute: None,
            filename: None,
            workspace_root: None,
            commentstring: "// %s".to_string(),
            commentstring_explicit: false,
            modified: false,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            undo_seq: 0,
            undo_seq_high: 0,
            recording: None,
            macros: HashMap::new(),
            last_macro: None,
            last_ex_command: None,
            macro_depth: 0,
            dot_depth: 0,
            expansion_budget: MAX_EXPANSIONS_PER_FEED,
            expansion_capped: false,
            key_budget: 0,
            confirmations: std::collections::VecDeque::new(),
            take_op_motion_count: None,
            effects: Vec::new(),
            options: VimOptions::default(),
            fold_state: FoldState::new(),
            motion_fold_version: 0,
            mapping_table: MappingTable::new(),
            which_key_model: crate::whichkey::WhichKeyModel::default(),
            mapping_buffer: Vec::new(),
            mapping_since_ms: 0,
            now_ms: 0,
            mapping_depth: 0,
            applied_config: None,
            insert_timeout: None,
            normal_timeout: None,
            pending_ctrl_w: false,
            pending_z: false,
            pending_zz: false,
            pending_gs: false,
            pending_plugin_op: None,
            pending_surround: None,
            wrap_width: 0,
            last_unconsumed_key: None,
        }
    }

    /// The buffer text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Monotonic counter bumped at every text mutation (issue
    /// #410). Two reads with no mutation in between prove the text
    /// is byte-identical; a changed text always reads unequal
    /// (modulo 2^64 wraparound). The bridge uses this to skip the
    /// whole-document copy/compare on motion-only feeds.
    pub fn text_version(&self) -> u64 {
        self.text_version
    }

    /// Records a text mutation. Called immediately after every
    /// `self.text` assignment or in-place edit below — a missed
    /// call makes the bridge's unchanged-text fast path stale, so
    /// new mutation sites must bump here (the bridge property tests
    /// catches misses: editor text must equal Vim text after
    /// every feed).
    fn bump_text_version(&mut self) {
        self.text_version = self.text_version.wrapping_add(1);
    }

    /// Assigns new text, first remapping the fold snapshot and adjusting
    /// every mark from the old text's coordinates to the new text's
    /// (#575: marks track the text they were set on, as in Vim — they
    /// used to be stale `(line, col)` snapshots). The mark adjustment
    /// maps marks by line structure (see `adjust_marks_between`, issue
    /// #634); folds use the §3.2 anchor/affinity rule against the Vim
    /// text. Callers keep their existing `bump_text_version` (some bump
    /// unconditionally, some only on change) — this method only owns
    /// the assignment.
    fn assign_text(&mut self, new_text: String) {
        Self::remap_fold_change(&mut self.fold_state, &self.text, &new_text);
        Self::adjust_marks_between(&mut self.motion_ctx.marks, &self.text, &new_text);
        self.text = new_text;
    }

    /// Remaps the fold snapshot through one applied replacement hunk:
    /// the byte span `replaced_bytes` (pre-edit coordinates) was
    /// replaced by `new_byte_len` bytes, and `old_newlines` is the
    /// newline count of the replaced span. Call immediately after
    /// mutating `self.text`. The §3.2 affinity rule is applied against
    /// the current (post-edit) Vim text; skipped entirely when no fold
    /// ranges are installed so the no-fold keystroke path is untouched.
    fn remap_fold_edit(
        &mut self,
        replaced_bytes: std::ops::Range<usize>,
        new_byte_len: usize,
        old_newlines: usize,
    ) {
        if self.fold_state.ranges().is_empty() {
            return;
        }
        let text = &self.text;
        let a = replaced_bytes.start;
        let replacement_end = a.saturating_add(new_byte_len).min(text.len());
        let new_newlines = text
            .as_bytes()
            .get(a..replacement_end)
            .map_or(0, |bytes| bytes.iter().filter(|&&b| b == b'\n').count());
        let line_delta = new_newlines as isize - old_newlines as isize;
        self.fold_state
            .remap_edit(replaced_bytes, new_byte_len, line_delta, &|byte| {
                let end = byte.min(text.len());
                text.as_bytes()[..end]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
            });
    }

    /// Remaps the fold snapshot through a whole-buffer assignment:
    /// `old_text` -> `new_text` uses the editor's hunk-level diff
    /// (`kestrel_editor::edit::diff_hunks`, issue #741 slice 7) so the
    /// Vim snapshot remaps through the same separated hunks as the
    /// editor's installed ranges.
    fn remap_fold_change(state: &mut FoldState, old_text: &str, new_text: &str) {
        kestrel_editor::edit::remap_fold_text_change(state, old_text, new_text);
    }

    /// Adjusts marks from `old_text` coordinates to `new_text` by
    /// line structure (issue #634): lines common to both texts (the
    /// shared prefix/suffix) keep their column, suffix lines shift
    /// by the middle region's line-count delta, and marks on
    /// changed lines map to the same relative line within the
    /// changed region with their column clamped to the new line.
    ///
    /// The previous byte-diff mapping treated any whole-text
    /// replacement as one contiguous span and clamped every mark
    /// inside it to the span start — so a multi-site edit
    /// (`:%s/a/b/g`, multi-line `gU`) yanked a mark on an unchanged
    /// line between two changes to the first changed offset.
    fn adjust_marks_between(
        marks: &mut std::collections::BTreeMap<char, (usize, usize)>,
        old_text: &str,
        new_text: &str,
    ) {
        if marks.is_empty() || old_text == new_text {
            return;
        }
        let old_lines: Vec<&str> = old_text.split('\n').collect();
        let new_lines: Vec<&str> = new_text.split('\n').collect();
        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < old_lines.len() - prefix
            && suffix < new_lines.len() - prefix
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let old_mid_end = old_lines.len() - suffix;
        let new_mid_count = new_lines.len() - prefix - suffix;
        let line_delta = new_mid_count as i64 - (old_mid_end - prefix) as i64;
        let last_old_line = old_lines.len() - 1;
        for mark in marks.values_mut() {
            let (line, col) = *mark;
            let line = line.min(last_old_line);
            let mapped = if line < prefix {
                (line, col)
            } else if line >= old_mid_end {
                ((line as i64 + line_delta).max(0) as usize, col)
            } else if new_mid_count > 0 {
                let rel = (line - prefix).min(new_mid_count - 1);
                let new_line = prefix + rel;
                let new_col = col.min(new_lines[new_line].chars().count());
                (new_line, new_col)
            } else {
                // The mark's lines were deleted outright: clamp to
                // the first surviving line at the deletion point.
                let new_line = prefix.min(new_lines.len() - 1);
                let new_col = col.min(new_lines[new_line].chars().count());
                (new_line, new_col)
            };
            *mark = mapped;
        }
    }

    /// Maps every mark's offset in `old_text` through the
    /// replacement `(start, old_len) -> new_len`, returning
    /// `(name, new_offset)` pairs. Computed before an in-place
    /// edit mutates the text; pair with [`Self::install_mapped_marks`].
    fn map_mark_offsets(
        marks: &std::collections::BTreeMap<char, (usize, usize)>,
        old_text: &str,
        start: usize,
        old_len: usize,
        new_len: usize,
    ) -> Vec<(char, usize)> {
        marks
            .iter()
            .map(|(&name, &line_col)| {
                let offset = offset_of_line_col(old_text, line_col);
                let mapped = if offset < start {
                    offset
                } else if offset >= start + old_len {
                    offset - old_len + new_len
                } else {
                    start
                };
                (name, mapped)
            })
            .collect()
    }

    /// Reinstalls marks mapped by [`Self::map_mark_offsets`] as
    /// `(line, col)` pairs in the (already mutated) `new_text`.
    fn install_mapped_marks(
        marks: &mut std::collections::BTreeMap<char, (usize, usize)>,
        new_text: &str,
        mapped: Vec<(char, usize)>,
    ) {
        for (name, offset) in mapped {
            marks.insert(name, line_col_of(new_text, offset));
        }
    }

    /// Maps marks through an in-place edit at char `start`
    /// replacing `old_len` chars with `new_len` chars. Call
    /// before mutating to capture the mapped offsets, then
    /// [`Self::install_mapped_marks`] after.
    fn mapped_marks_for_edit(
        &self,
        start: usize,
        old_len: usize,
        new_len: usize,
    ) -> Vec<(char, usize)> {
        Self::map_mark_offsets(&self.motion_ctx.marks, &self.text, start, old_len, new_len)
    }

    /// Installs marks mapped by [`Self::mapped_marks_for_edit`]
    /// against the current (mutated) text.
    fn install_marks_for_edit(&mut self, mapped: Vec<(char, usize)>) {
        let marks = &mut self.motion_ctx.marks;
        let text = &self.text;
        Self::install_mapped_marks(marks, text, mapped);
    }

    /// The cursor char offset.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The key most recently dispatched without being consumed
    /// (issue #352): currently only unmapped Ctrl keys in
    /// Insert/Replace mode, which also emit
    /// [`VimEffect::UnconsumedKey`]. Cleared when a new top-level
    /// key starts, so after a feed it describes that feed's last
    /// dispatched key (`None` = consumed, or still buffered as a
    /// mapping prefix). Shells that forward one key at a time can
    /// poll this after the feed and fall back to their own handling
    /// for the key.
    pub fn last_unconsumed_key(&self) -> Option<Key> {
        self.last_unconsumed_key
    }

    /// Moves the cursor (clamped; goal column resynced). For shell
    /// clicks/taps — key-driven movement maintains goal state itself.
    pub fn set_cursor(&mut self, pos: usize) {
        let clamped = clamp_normal_cursor_str(&self.text, pos);
        self.cursor = self.snap_hidden_cursor_pos(clamped);
        self.motion_ctx.goal_column = GoalColumn::Column(col_of_char(&self.text, self.cursor));
    }

    /// Moves the cursor to exactly `pos` (clamped to the buffer),
    /// without the Normal-mode "on a character" clamp of
    /// [`Self::set_cursor`]. For shell-driven cursor placement in
    /// Insert/Replace mode (taps, arrow keys), where the cursor may
    /// sit after the last character of a line. The goal column is
    /// resynced, like `set_cursor`.
    pub fn set_cursor_exact(&mut self, pos: usize) {
        let clamped = pos.min(char_len(&self.text));
        self.cursor = self.snap_hidden_cursor_pos(clamped);
        self.motion_ctx.goal_column = GoalColumn::Column(col_of_char(&self.text, self.cursor));
    }

    /// Replaces the whole buffer text, keeping registers, search
    /// state, options and (for Insert/Replace/Normal) the mode. For
    /// shell-side edits that bypassed the engine (touch/Pencil
    /// edits, Cmd-Z undo, paste from the app keymap): the shell
    /// pushes its text here so the engine does not go stale. All
    /// transient pendings (visual selection, operator, mapping
    /// buffer, insert session, ex/search input) are dropped and the
    /// mode falls back to Normal from Visual/Select, since their
    /// anchors referred to the old text. `modified` is set when the
    /// text actually changes.
    pub fn replace_text(&mut self, text: &str, cursor: usize) {
        if text != self.text.as_str() {
            self.modified = true;
            self.bump_text_version();
        }
        self.assign_text(text.to_string());
        self.cursor = cursor.min(self.text.chars().count());
        self.visual = None;
        self.last_visual = None;
        self.pending_operator = None;
        self.pending_find = None;
        self.pending_textobj = None;
        self.pending_sneak = None;
        self.pending_easymotion = None;
        self.pending_search = None;
        self.pending_ex = None;
        self.pending_ex_from_visual = false;
        self.pending_ex_quote = false;
        self.pending_mark = None;
        self.pending_set_mark = false;
        self.pending_macro = None;
        self.pending_replace = false;
        self.pending_g = false;
        self.pending_gs = false;
        self.pending_gs_surround = false;
        self.pending_gs_visual = false;
        self.pending_visual_surround = false;
        self.pending_plugin_op = None;
        self.pending_surround = None;
        self.pending_register_name = false;
        self.pending_ctrl_w = false;
        self.pending_z = false;
        self.ex_hist_pos = None;
        self.ex_hist_saved.clear();
        self.pending_zz = false;
        self.insert_session = None;
        self.mapping_buffer.clear();
        self.count = None;
        self.op_count = None;
        self.register_prefix = None;
        if !matches!(
            self.mode,
            crate::Mode::Normal | crate::Mode::Insert | crate::Mode::Replace
        ) {
            self.mode = crate::Mode::Normal;
        }
        self.sync_goal();
    }

    /// The current mode.
    pub fn mode(&self) -> crate::Mode {
        self.mode
    }

    /// Restores a mode on a freshly reseeded state (issue #600):
    /// the bridge carries Insert/Replace across an external-edit
    /// reseed so in-flight typing continues in mode. Crate-only —
    /// shells drive modes through keys, never this setter.
    pub(crate) fn set_mode(&mut self, mode: crate::Mode) {
        self.mode = mode;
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
        // A language indent width fills in the shiftwidth only
        // when the user never chose one explicitly (ideavimrc /
        // `:set` / `set_shiftwidth`); mirrors the commentstring
        // derivation below. `sync_options` mirrors an explicit
        // options width into `shiftwidth_explicit`, and
        // `set_shiftwidth` sets it directly, so this one flag
        // covers every explicit path.
        if !self.shiftwidth_explicit {
            if let Some(w) = plugins::indent_width_for_path(&name) {
                self.shiftwidth = w;
                // Keep the options view in step so `:set
                // shiftwidth?` reports the effective width; the
                // derivation is not an explicit user choice, so
                // `shiftwidth_explicit` stays false.
                self.options.shiftwidth = w;
            }
        }
        self.filename = Some(name);
        if !self.commentstring_explicit {
            let syn = plugins::comment_syntax_for_path(self.filename.as_deref().unwrap_or(""));
            self.commentstring = if syn.prefix.is_empty() && syn.suffix.is_empty() {
                // Comment-less language (JSON, #533): an empty
                // commentstring parses inactive, so gcc no-ops.
                String::new()
            } else if syn.suffix.is_empty() {
                format!("{} %s", syn.prefix)
            } else {
                format!("{} %s {}", syn.prefix, syn.suffix)
            };
        }
    }

    /// Sets the workspace root used to resolve `gf` file names
    /// when the current file has no directory component (issue
    /// #531). An empty string clears it. The root is only joined
    /// lexically — no filesystem access happens in the engine;
    /// the shell opens (or reports) the resulting path.
    pub fn set_workspace_root(&mut self, root: impl Into<String>) {
        let root = root.into();
        self.workspace_root = if root.is_empty() { None } else { Some(root) };
    }

    /// Sets the `>`/`<` shift width in columns (Vim default 8).
    /// An explicit call counts as a user choice: the per-language
    /// width derived in `set_filename` will not override it.
    pub fn set_shiftwidth(&mut self, n: usize) {
        // Clamp absurd values (shiftwidth is config-file input): an
        // uncapped width becomes a capacity-overflow panic at the
        // first indent operation.
        self.shiftwidth = n.clamp(1, 1024);
        self.shiftwidth_explicit = true;
    }

    /// Sets the full-page line count for `<C-F>`/`<C-B>` (half-page
    /// `<C-D>`/`<C-U>` use half of it). Default 10.
    /// Sets the commentstring used by gcc/gc{motion}/visual gc (#98),
    /// e.g. "// %s" (the default) or the C block-comment form wrapping
    /// `%s` between its delimiters. The shell passes the buffer
    /// language's comment token here; an explicit value wins over
    /// the one derived from the file name.
    pub fn set_commentstring(&mut self, v: impl Into<String>) {
        self.commentstring = v.into();
        self.commentstring_explicit = true;
    }

    /// Enables (`set sneak`) or disables the two-character sneak
    /// motion on `s`/`S` (issue #209). Default off: `s`/`S` keep
    /// their substitute/line-change meanings. `sync_options`
    /// calls this from the `sneak` option, so `set sneak` in an
    /// ideavimrc (via `apply_config`/`load_ideavimrc`) gates it.
    pub fn set_sneak(&mut self, on: bool) {
        self.sneak_enabled = on;
        if !on {
            self.pending_sneak = None;
            self.last_sneak = None;
        }
    }

    /// Whether the sneak motion currently owns `s`/`S`.
    pub fn sneak_enabled(&self) -> bool {
        self.sneak_enabled
    }

    /// Opts in/out of the easymotion label overlay (#473): when on,
    /// a typed forward sneak gesture (`s{aa}`, sneak enabled)
    /// labels every match and waits for a label keypress instead of
    /// landing on the first match. Backward sneak, sneak repeats
    /// (`;`/`,`), and surround (`ys…s`) keep first-match semantics,
    /// and counts are superseded by the labels. This API opt-in
    /// also labels `<Plug>(easymotion-…)` jumps; `set easymotion`
    /// (#460) activates plug-jump labels on its own. Turning it
    /// off drops any pending label session.
    pub fn set_easymotion_overlay(&mut self, on: bool) {
        self.easymotion_overlay = on;
        if !on {
            self.pending_easymotion = None;
        }
    }

    /// Whether the easymotion label overlay is opted in (#473).
    pub fn easymotion_overlay_enabled(&self) -> bool {
        self.easymotion_overlay
    }

    /// Whether a completed jump offers easymotion labels (#473):
    /// the API overlay opt-in labels typed sneak jumps and
    /// `<Plug>(easymotion-…)` jumps alike; `set easymotion`
    /// additionally activates labels for plug-origin jumps. With
    /// neither, plug jumps keep the #460 first-match landing.
    fn easymotion_labels_active(&self, plug_origin: bool) -> bool {
        self.easymotion_overlay || (plug_origin && self.options.easymotion)
    }

    /// Whether an easymotion label choice is pending (the shell
    /// should draw [`Self::easymotion_labels`] and route the next
    /// keypress as a label).
    pub fn easymotion_pending(&self) -> bool {
        self.pending_easymotion.is_some()
    }

    /// The currently offered easymotion labels (empty when no
    /// session is pending), narrowed by any label prefix already
    /// typed. Offsets are char offsets for the shell overlay.
    pub fn easymotion_labels(&self) -> Vec<EasymotionCandidate> {
        match &self.pending_easymotion {
            Some(session) => session
                .candidates
                .iter()
                .filter(|c| c.label.starts_with(&session.typed))
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// Begins an easymotion label session for `target` ahead of the
    /// cursor (#473) — the entry point the `(easymotion-s)` /
    /// `(easymotion-f)` plug routing (and the C API) call once the
    /// target characters are known. A pending operator
    /// (`pending_operator`, e.g. after feeding `d`) is captured and
    /// applied to the resolved candidate; typed counts are dropped
    /// in favour of the labels. With several matches the session
    /// pends for a label keypress ([`EasymotionBegin::Pending`]);
    /// with exactly one the jump/operator runs immediately
    /// ([`EasymotionBegin::Jumped`]); with none (or an invalid
    /// target length, which changes nothing) it is
    /// [`EasymotionBegin::NoMatch`].
    pub fn begin_easymotion(&mut self, kind: EasymotionKind, target: &str) -> EasymotionBegin {
        if !easymotion_valid_target(kind, target) {
            return EasymotionBegin::NoMatch;
        }
        let op = self.pending_operator.take();
        let body_after = match kind {
            EasymotionKind::TwoChar => format!("s{target}"),
            EasymotionKind::OneChar => format!("f{target}"),
        };
        self.begin_easymotion_inner(kind, target, op, body_after)
    }

    /// Shared session start for [`Self::begin_easymotion`] and the
    /// typed-sneak overlay hook in `complete_sneak`.
    fn begin_easymotion_inner(
        &mut self,
        kind: EasymotionKind,
        target: &str,
        op: Option<OpCtx>,
        body_after: String,
    ) -> EasymotionBegin {
        self.cancel_pending_counts();
        let candidates = easymotion_candidates(&self.text, self.cursor, target, kind);
        match candidates.len() {
            0 => EasymotionBegin::NoMatch,
            1 => {
                let offset = candidates[0].offset;
                self.resolve_easymotion(kind, target, offset, "", op, &body_after);
                EasymotionBegin::Jumped
            }
            _ => {
                self.pending_easymotion = Some(PendingEasymotion {
                    kind,
                    target: target.to_string(),
                    candidates,
                    typed: String::new(),
                    op,
                    body_after,
                });
                EasymotionBegin::Pending
            }
        }
    }

    /// Lands (or operates to) the chosen candidate. Operator ranges
    /// mirror the sneak/find motions: forward and inclusive of the
    /// whole target (both chars for `s`, the char for `f`). A
    /// two-char resolution records the jump for `;` repeat exactly
    /// like a sneak landing (#473); one-char leaves find repeat
    /// untouched.
    fn resolve_easymotion(
        &mut self,
        kind: EasymotionKind,
        target: &str,
        offset: usize,
        typed_label: &str,
        op: Option<OpCtx>,
        body_after: &str,
    ) {
        if kind == EasymotionKind::TwoChar {
            self.last_sneak = Some(LastSneak {
                backward: false,
                target: target.to_string(),
            });
        }
        if let Some(op_ctx) = op {
            let chars_len = self.text.chars().count();
            let range = OpRange {
                start: self.cursor,
                end: (offset + target.chars().count()).min(chars_len),
                kind: RangeKind::Charwise,
            };
            let body = format!("{}{}{}", op_ctx.op.keys(), body_after, typed_label);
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
        self.cursor = offset;
        self.sync_goal();
    }

    /// Consumes label keypresses while an easymotion session is
    /// pending (#473): a label character narrows/resolves, `<Esc>`
    /// cancels back to the pre-gesture state, and anything else
    /// (including an unknown label) cancels and swallows the key —
    /// the cursor and any captured operator simply drop.
    fn dispatch_easymotion_input(&mut self, key: Key) {
        let mut session = self.pending_easymotion.take().unwrap();
        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.cancel_pending_counts();
            }
            Key::Char(c) => {
                session.typed.push(c);
                let narrowed: Vec<EasymotionCandidate> = session
                    .candidates
                    .iter()
                    .filter(|cand| cand.label.starts_with(&session.typed))
                    .cloned()
                    .collect();
                if narrowed.is_empty() {
                    self.cancel_pending_counts();
                    return;
                }
                if narrowed.len() == 1 && narrowed[0].label == session.typed {
                    let candidate = narrowed.into_iter().next().unwrap();
                    let PendingEasymotion {
                        kind,
                        target,
                        typed,
                        op,
                        body_after,
                        ..
                    } = session;
                    self.resolve_easymotion(
                        kind,
                        &target,
                        candidate.offset,
                        &typed,
                        op,
                        &body_after,
                    );
                    return;
                }
                self.pending_easymotion = Some(session);
            }
            _ => {
                self.cancel_pending_counts();
            }
        }
    }

    /// Whether `set easymotion` is in force (#460). The option is
    /// accepted and stored; `<Plug>(easymotion-…)` resolution is
    /// not gated on it (see `enter_plug`).
    pub fn easymotion_enabled(&self) -> bool {
        self.options.easymotion
    }

    /// Whether a vim-surround operator (`ys`/`ds`/`cs`, #98) is
    /// currently awaiting its delimiter — easymotion plugs must
    /// not hijack that pending state (#460).
    fn pending_operator_surround_active(&self) -> bool {
        matches!(&self.pending_operator, Some(o) if o.surround.is_some())
    }
    /// The current commentstring value.
    pub fn commentstring(&self) -> &str {
        &self.commentstring
    }

    pub fn set_page_lines(&mut self, n: usize) {
        self.page_lines = n.max(2);
        self.motion_ctx.page_lines = self.page_lines;
    }

    /// Sets the 0-based line at the top of the screen, which
    /// `H`/`M`/`L` measure from (#528). The editor shell syncs
    /// this (and the page height) from its frame viewport; the
    /// standalone path takes it from `kestrel_vim_set_viewport_top`.
    ///
    /// Ownership contract (#632): on the editor path the shell's
    /// per-frame `first_row` is authoritative — each frame syncs
    /// it here, overwriting any engine-driven scroll. Engine
    /// scrolls (`<C-e>`/`<C-y>`, `scrolloff` adjustment after
    /// cursor motions) update this value and report it as
    /// `viewport_top` in the status JSON; a shell that wants to
    /// follow them adopts that value as the next frame's
    /// `first_row` (or calls `kestrel_editor_vim_set_viewport_top`).
    pub fn set_viewport_top(&mut self, line: usize) {
        // `viewport_top` is always a visible logical line (§1.6): a
        // hidden input normalizes to its enclosing closed fold's header.
        let line = hidden_header_line(self.fold_state.hidden_lines(), line).unwrap_or(line);
        self.viewport_top = line;
        self.motion_ctx.viewport_top = line;
    }

    /// The current viewport-top line (#528).
    pub fn viewport_top(&self) -> usize {
        self.viewport_top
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

    /// Executed ex commands, oldest first (#623) — the `:` prompt's
    /// `<Up>`/`<Down>` history and the shell's `:history` listing.
    pub fn ex_history(&self) -> &[String] {
        &self.ex_history
    }

    /// Mutable search state (e.g. change options from `:set` handling
    /// in the shell / #96 config layer).
    pub fn search_mut(&mut self) -> &mut SearchState {
        &mut self.search
    }

    /// The IdeaVim-config options currently in force.
    pub fn options(&self) -> &VimOptions {
        &self.options
    }

    /// The Vim-side fold-state snapshot (issue #741, slice 5): the
    /// bridge installs the editor's authoritative state here, and
    /// `z…` fold commands apply actions to it immediately.
    pub fn fold_state(&self) -> &FoldState {
        &self.fold_state
    }

    /// Replaces the fold-state snapshot and mirrors its `foldlevel` and
    /// `foldenable` into the option record.
    pub fn set_fold_state(&mut self, state: FoldState) {
        self.fold_state = state;
        self.options.foldlevel = self.fold_state.foldlevel();
        self.options.foldenable = self.fold_state.enabled();
        self.motion_ctx.hidden_lines = self.fold_state.hidden_lines().to_vec();
        self.motion_fold_version = self.fold_state.version();
    }

    /// Sorted, disjoint hidden logical-line ranges from the fold
    /// snapshot (empty when folds are disabled or no fold is closed).
    /// Slice 6 copies this into `MotionContext.hidden_lines`.
    pub fn fold_hidden_lines(&self) -> &[std::ops::Range<usize>] {
        self.fold_state.hidden_lines()
    }

    /// Refreshes `motion_ctx.hidden_lines` only when the fold snapshot
    /// version changed (`docs/vim-folds.md` §4.2): one `Vec` clone per
    /// fold-state change, never per keystroke.
    fn sync_motion_fold_view(&mut self) {
        let version = self.fold_state.version();
        if version != self.motion_fold_version {
            self.motion_ctx.hidden_lines = self.fold_state.hidden_lines().to_vec();
            self.motion_fold_version = version;
        }
    }

    /// Bridge helper (slice 6, §4.2): snaps a normal-mode cursor landing
    /// on a hidden line to its enclosing closed fold's header line start.
    pub(crate) fn snap_hidden_cursor(&self, pos: usize) -> usize {
        self.snap_hidden_cursor_pos(pos)
    }

    /// Snaps `pos` (a char offset) on a hidden logical line to its
    /// enclosing closed fold's header line start (§3.4). Visible
    /// positions are returned unchanged.
    fn snap_hidden_cursor_pos(&self, pos: usize) -> usize {
        let hidden = self.fold_state.hidden_lines();
        if hidden.is_empty() {
            return pos;
        }
        let line = line_of_char(&self.text, pos);
        match hidden_header_line(hidden, line) {
            Some(header) => line_range_by_index_char(&self.text, header).0,
            None => pos,
        }
    }

    /// Class B landing hook: opens every closed fold hiding the cursor
    /// line so the landing is visible (§4.1/§4.2). No-op on visible lines.
    fn reveal_cursor_if_hidden(&mut self) {
        let line = line_of_char(&self.text, self.cursor);
        if hidden_range_containing(self.fold_state.hidden_lines(), line).is_some() {
            self.fold_state.reveal_line(line);
            self.sync_motion_fold_view();
        }
    }

    /// Visual block opens the closed folds covering hidden lines inside
    /// its line span (`foldopen=block`, §4.5) before block segments
    /// materialize.
    fn open_block_visual_folds(&mut self) {
        let Some(v) = self.visual else { return };
        if v.kind != VisualKind::Block {
            return;
        }
        let hidden: Vec<std::ops::Range<usize>> = self.fold_state.hidden_lines().to_vec();
        let hidden_lines = block_span_hidden_lines(&self.text, v.anchor, self.cursor, &hidden);
        if hidden_lines.is_empty() {
            return;
        }
        for line in hidden_lines {
            self.fold_state.reveal_line(line);
        }
        self.sync_motion_fold_view();
    }

    /// The mapping table currently in force.
    pub fn mappings(&self) -> &MappingTable {
        &self.mapping_table
    }

    /// Applies a parsed config: options (synced into search options,
    /// registers and shift width), mappings, Which-Key model and the
    /// autocmd timeout overrides.
    pub fn apply_config(&mut self, config: VimConfig) {
        self.applied_config = Some(config.clone());
        self.options = config.options;
        self.mapping_table = config.mappings;
        self.which_key_model = config.which_key;
        self.insert_timeout = config.insert_timeout;
        self.normal_timeout = config.normal_timeout;
        self.mapping_buffer.clear();
        self.pending_plugin_op = None;
        self.pending_surround = None;
        self.sync_options();
    }

    /// Loads an ideavimrc text and applies it; returns the loader
    /// diagnostics (empty for Will's shipped file).
    pub fn load_ideavimrc(&mut self, text: &str) -> Vec<Diagnostic> {
        let config = VimConfig::load(text);
        let diagnostics = config.diagnostics.clone();
        self.apply_config(config);
        diagnostics
    }

    /// Loads Will's shipped default ideavimrc.
    pub fn load_shipped_ideavimrc(&mut self) -> Vec<Diagnostic> {
        self.load_ideavimrc(crate::config::SHIPPED_IDEAVIMRC)
    }

    /// Replaces the options and re-syncs the derived state.
    pub fn set_options(&mut self, options: VimOptions) {
        self.options = options;
        self.sync_options();
        if let Some(config) = &mut self.applied_config {
            config.options = self.options.clone();
        }
    }

    /// The config last applied via [`Self::load_ideavimrc`] /
    /// [`Self::apply_config`], if any (#305). The bridge re-applies
    /// it after an external-edit reseed.
    pub fn applied_config(&self) -> Option<&crate::config::VimConfig> {
        self.applied_config.as_ref()
    }

    /// The buffer filename set via [`Self::set_filename`], if any.
    pub fn filename(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// The workspace root set via [`Self::set_workspace_root`], if any.
    pub fn workspace_root(&self) -> Option<&str> {
        self.workspace_root.as_deref()
    }

    /// Whether the commentstring was set explicitly (vs derived
    /// from the filename).
    pub fn commentstring_is_explicit(&self) -> bool {
        self.commentstring_explicit
    }

    /// The indent width in columns.
    pub fn shiftwidth(&self) -> usize {
        self.shiftwidth
    }

    /// The `kestrel-syntax` language detected from the buffer file
    /// name, if any (issue #595). Newline entry (`o`/`O`/insert
    /// `<CR>`) asks [`Self::suggested_newline_indent`] only for a
    /// known language — mirroring the editor, whose `InsertNewline`
    /// falls back to a plain break when it has no indent language
    /// (`Editor::indent_language`) — so plain/non-code files keep
    /// the legacy copy-indent (and plain-`<CR>`) behaviour.
    fn indent_language(&self) -> Option<kestrel_syntax::Language> {
        let name = self.filename.as_ref()?;
        kestrel_syntax::Language::from_path(std::path::Path::new(name))
    }

    /// The indentation the editor's own Enter would insert for a
    /// break at byte offset `byte_offset` in the current text
    /// (issue #595): `kestrel_syntax::indent::suggest_indent` over
    /// this buffer, with one level = this state's `shiftwidth`
    /// (the filename-derived width, or an explicit user choice).
    /// Reusing the editor's rules — opener-ended lines gain a
    /// level, a closer-first remainder dedents, Python `:`/Java
    /// arrow continuations and Java text blocks are handled, and
    /// tab-indented files stay tab-indented — instead of duplicating
    /// them here. `None` when no language is detected from the
    /// file name (callers keep the legacy behaviour).
    fn suggested_newline_indent(&self, byte_offset: usize) -> Option<String> {
        let language = self.indent_language()?;
        let options = kestrel_syntax::indent::IndentOptions::spaces(self.shiftwidth.max(1));
        Some(kestrel_syntax::indent::suggest_indent(
            &self.text,
            byte_offset,
            language,
            &options,
        ))
    }

    /// The page size (lines) for `<C-f>`/`<C-b>`.
    pub fn page_lines(&self) -> usize {
        self.page_lines
    }

    fn sync_options(&mut self) {
        let search_options = self.options.search_options();
        let unnamedplus = self.options.unnamedplus;
        self.search.set_options(search_options);
        // Only an explicit options width overwrites the state's
        // shiftwidth. The options default (8) must not clobber a
        // width the state already holds — a user `set_shiftwidth`
        // call or the per-language width derived in `set_filename`
        // — every time an unrelated `:set` (e.g. `:set number`)
        // re-syncs the options.
        if self.options.shiftwidth_explicit {
            self.shiftwidth = self.options.shiftwidth.clamp(1, 1024);
            self.shiftwidth_explicit = true;
        }
        self.registers.set_unnamedplus(unnamedplus);
        // `set sneak` gates the two-char motion engine (#209).
        self.set_sneak(self.options.sneak);
        // Option-level fold changes reach the snapshot here; `z…`
        // actions update the option mirrors themselves so unrelated
        // `:set` calls see no difference and keep manual folds.
        self.sync_fold_option_mirrors(false);
    }

    /// Pushes option-level fold changes into the snapshot: a changed
    /// `foldlevel` clears manual overrides (`:set foldlevel` semantics)
    /// and `foldenable` toggles visibility without clearing manual state.
    /// `level_assigned` forces the level re-apply even when numerically
    /// unchanged, because Vim clears manual folds on `:set foldlevel=`.
    fn sync_fold_option_mirrors(&mut self, level_assigned: bool) {
        let level = self.options.foldlevel.clamp(0, FOLD_LEVEL_ALL_OPEN);
        self.options.foldlevel = level;
        if level_assigned || self.fold_state.foldlevel() != level {
            self.fold_state.set_foldlevel_clear_manual(level);
        }
        if self.fold_state.enabled() != self.options.foldenable {
            self.fold_state.set_enabled(self.options.foldenable);
        }
    }

    /// Sets the soft-wrap width (columns) used by `gj`/`gk`; 0 (the
    /// default) means lines are not wrapped, so display motions fall
    /// back to real-line motions. The shell sets this from its
    /// viewport width; `wrap` off also disables it.
    pub fn set_wrap_width(&mut self, columns: usize) {
        self.wrap_width = columns;
    }

    /// The soft-wrap width for `gj`/`gk` (0 = unwrapped).
    pub fn wrap_width(&self) -> usize {
        self.wrap_width
    }

    /// Keys currently buffered as a possible mapping prefix
    /// (empty when no mapping is pending).
    pub fn pending_mapping(&self) -> &[Key] {
        &self.mapping_buffer
    }

    /// Which-Key hints for the currently buffered mapping prefix,
    /// when `which-key` is enabled; empty otherwise.
    pub fn which_key_hints(&self) -> Vec<WhichKeyEntry> {
        if !self.options.which_key {
            return Vec::new();
        }
        if self.mapping_buffer.is_empty() {
            self.which_key_model.pending(self.mapping_table.leader())
        } else {
            self.which_key_model.pending(&self.mapping_buffer)
        }
    }

    /// The Which-Key popup delay in milliseconds
    /// (`g:WhichKey_DefaultDelay`, default 200), for the shell to
    /// schedule its hint popup after a leader prefix goes pending.
    pub fn which_key_delay_ms(&self) -> u64 {
        self.which_key_model.default_delay_ms
    }

    /// Whether the status bar should show the mode (`showmode`).
    pub fn show_mode(&self) -> bool {
        self.options.showmode
    }

    /// Whether the status bar should show the pending command
    /// (`showcmd`): the buffered mapping keys, count and operator.
    pub fn show_cmd(&self) -> bool {
        self.options.showcmd
    }

    /// The pending operator, for the shell's status line (`showcmd`).
    pub fn pending_operator(&self) -> Option<Operator> {
        self.pending_operator.as_ref().map(|c| c.op)
    }

    /// The pending mark-jump key (`'` for linewise, `` ` `` for exact)
    /// waiting for its mark name, if any. Unlike most pending input this
    /// can be `Some` while the mode is Insert (an Insert `<C-o>'` resumed
    /// Insert with the mark still pending), so shells resyncing from the
    /// status JSON should trust this value rather than the mode alone.
    pub fn pending_mark(&self) -> Option<char> {
        self.pending_mark
            .as_ref()
            .map(|pm| if pm.exact { '`' } else { '\'' })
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
    /// in a visual or select mode.
    pub fn visual_selections(&self) -> Vec<std::ops::Range<usize>> {
        match (&self.visual, self.mode) {
            (
                Some(v),
                crate::Mode::Visual
                | crate::Mode::VisualLine
                | crate::Mode::VisualBlock
                | crate::Mode::Select
                | crate::Mode::SelectLine
                | crate::Mode::SelectBlock,
            ) => v.selections(&self.text, self.cursor),
            _ => Vec::new(),
        }
    }

    /// The mapping scope for the current state, for map layers that
    /// dispatch by mode (`nmap`/`xmap`/`omap`/`imap`/`smap`): `'n'`
    /// Normal, `'o'` operator-pending, `'i'` Insert/Replace, `'x'`
    /// Visual, `'s'` Select. This is the scope an `smap` binding
    /// matches against (issue #208).
    pub fn map_scope(&self) -> char {
        match self.mode {
            crate::Mode::Normal => {
                if self.pending_operator.is_some() {
                    'o'
                } else {
                    'n'
                }
            }
            crate::Mode::Insert | crate::Mode::Replace => 'i',
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock => 'x',
            crate::Mode::Select | crate::Mode::SelectLine | crate::Mode::SelectBlock => 's',
        }
    }

    /// Feeds a notation string (`"dw"`, `"ciwbye<Esc>"`, `"<C-V>jld"`,
    /// `"2/pat<CR>"`, `":%s/a/b/g<CR>"`). Returns effects produced.
    /// The fake clock does not advance, so mapping timeouts only
    /// expire via [`Self::feed_at`]/[`Self::poll_at`].
    pub fn feed(&mut self, notation: &str) -> Vec<VimEffect> {
        let keys = parse_keys(notation);
        self.feed_keys(keys)
    }

    /// Feeds a notation string as of `at_ms` on the fake clock
    /// (mapping timeouts, e.g. Insert `jj`, honour `timeoutlen`).
    pub fn feed_at(&mut self, notation: &str, at_ms: u64) -> Vec<VimEffect> {
        self.now_ms = at_ms;
        let keys = parse_keys(notation);
        self.feed_keys(keys)
    }

    /// Advances the fake clock and expires a pending mapping buffer
    /// whose timeout has elapsed (firing its exact binding if any,
    /// otherwise replaying the buffered keys unmapped — so a lone
    /// Insert `j` lands as text after `timeoutlen`). Returns effects.
    pub fn poll_at(&mut self, at_ms: u64) -> Vec<VimEffect> {
        self.now_ms = at_ms;
        self.reset_expansions();
        if !self.mapping_buffer.is_empty() && self.mapping_expired() {
            self.flush_mapping_buffer();
        }
        std::mem::take(&mut self.effects)
    }

    /// Current fake-clock time in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Fresh per-feed expansion budget (#494): branching playback
    /// (`@a@a` inside `a`, dot-repeat inside a macro, ...) is bounded
    /// in total, not just in nesting depth.
    fn reset_expansions(&mut self) {
        self.expansion_budget = MAX_EXPANSIONS_PER_FEED;
        self.expansion_capped = false;
    }

    /// Spends one *nested* expansion, if any remain. Entries at
    /// depth 0 are top-level user keys (bounded by the key budget)
    /// and are not counted; branching playback explodes through
    /// nested entries, which this bounds in total (#494). Callers
    /// report via [`Self::expansion_exhausted`] and skip expanding.
    fn take_expansion(&mut self) -> bool {
        if self.macro_depth == 0 && self.dot_depth == 0 && self.mapping_depth == 0 {
            return true;
        }
        if self.expansion_budget == 0 {
            return false;
        }
        self.expansion_budget -= 1;
        true
    }

    /// Reports an exhausted expansion budget once per feed.
    fn expansion_exhausted(&mut self, message: &str) {
        if !self.expansion_capped {
            self.expansion_capped = true;
            self.effects.push(VimEffect::Message(message.to_string()));
        }
    }

    /// Feeds parsed keys. Returns effects produced.
    pub fn feed_keys(&mut self, keys: Vec<Key>) -> Vec<VimEffect> {
        self.key_budget = 100_000;
        self.reset_expansions();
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
        self.reset_expansions();
        self.feed_key_inner(key);
        std::mem::take(&mut self.effects)
    }

    /// Insert `<C-o>` (#518): once the single Normal command it
    /// started has completed (nothing pending, still Normal mode), resume
    /// Insert. A command that itself entered Insert/Visual consumes
    /// the `<C-o>` instead. Runs at the end of each top-level key
    /// (`feed_keys` batches bypass `feed_key`), but not while a
    /// mapping/macro/dot expansion is replaying keys recursively,
    /// so an expansion cannot resume Insert mid-sequence.
    fn maybe_resume_insert_after_ctrl_o(&mut self) {
        if !self.insert_normal_once
            || self.mapping_depth > 0
            || self.macro_depth > 0
            || self.dot_depth > 0
        {
            return;
        }
        if self.ctrl_o_fresh {
            self.ctrl_o_fresh = false;
            return;
        }
        if self.mode != crate::Mode::Normal {
            self.insert_normal_once = false;
            return;
        }
        let busy = self.pending_operator.is_some()
            || self.pending_plugin_op.is_some()
            || self.pending_surround.is_some()
            || self.pending_sneak.is_some()
            || self.pending_replace
            || self.pending_ctrl_w
            || self.pending_z
            || self.pending_gs
            || self.pending_g
            || self.pending_bracket.is_some()
            || self.pending_register_name
            || self.pending_macro.is_some()
            || self.pending_find.is_some()
            || self.pending_textobj.is_some()
            || self.pending_search.is_some()
            || self.pending_ex.is_some()
            || self.count.is_some()
            || !self.mapping_buffer.is_empty();
        if !busy {
            self.insert_normal_once = false;
            self.mode = crate::Mode::Insert;
        }
    }

    /// Feeds one key as of `at_ms` on the fake clock.
    pub fn feed_key_at(&mut self, key: Key, at_ms: u64) -> Vec<VimEffect> {
        self.now_ms = at_ms;
        self.feed_key(key)
    }

    fn feed_key_inner(&mut self, key: Key) {
        if self.key_budget == 0 {
            return;
        }
        self.key_budget -= 1;
        self.sync_motion_fold_view();
        // Change-list watch (#520): at the outermost key only, note
        // the pre-key version/cursor so a text-changing key records
        // one entry at its starting position. Insert-session typing
        // is recorded by `leave_insert` instead (one entry per
        // session, at its start), not per typed character.
        let change_watch = (self.mapping_depth == 0
            && self.macro_depth == 0
            && self.dot_depth == 0)
            .then_some((self.text_version, self.cursor, self.mode));
        // Per-key unconsumed signal (#352): reset before dispatch so
        // `last_unconsumed_key()` after a feed describes its final
        // key. Mapping expansions drive this recursively; their last
        // dispatched key wins, which matches the same reading.
        self.last_unconsumed_key = None;
        // Macro recording captures typed keys (not playback, not the
        // `q` that stops it — handled in the dispatch below by
        // checking before appending there). We approximate Vim here:
        // record every key except the terminating `q` in Normal mode
        // with nothing pending.
        let recording_terminates = self.recording.is_some()
            && self.macro_depth == 0
            && self.mapping_depth == 0
            && self.mode == crate::Mode::Normal
            && key == Key::Char('q')
            && self.pending_search.is_none()
            && self.pending_ex.is_none()
            && self.insert_session.is_none();
        if self.recording.is_some()
            && self.macro_depth == 0
            && self.mapping_depth == 0
            && !recording_terminates
        {
            if let Some(reg) = self.recording {
                let buf = self.macros.entry(reg).or_default();
                buf.push(key);
            }
        }
        self.feed_mapped(key);
        self.maybe_resume_insert_after_ctrl_o();
        if let Some((ver, cur, start_mode)) = change_watch {
            if start_mode != crate::Mode::Insert
                && start_mode != crate::Mode::Replace
                && self.text_version != ver
            {
                self.record_change(cur);
            }
        }
    }

    /// Whether mappings must not intercept this key: data-entry
    /// pendings (search/ex input, register/macro/find/text-object
    /// target chars, plugin operators, `<C-w>`/`z`/`gs` second chars)
    /// consume keys literally.
    ///
    /// `pending_sneak` is included for the same reason (#734):
    /// sneak target chars are data, like find chars. Omitting it
    /// let Will's shipped `nmap cs <Plug>CSurround` buffer the
    /// third sneak key (`s…c…`) as a mapping prefix, so sneak
    /// never landed under the shipped config. The other
    /// one-literal-char pendings (bracket second char, mark names,
    /// `ZZ`/`ZQ` second char) are also literal in Vim (probed
    /// against Vim 9.1) and are included too (#801); bypassing
    /// them perturbs the fuzz-calibrated mapping ping-pong bound,
    /// recalibrated in the #675 test with justification.
    fn mapping_bypass(&self) -> bool {
        self.pending_search.is_some()
            || self.pending_ex.is_some()
            || self.pending_macro.is_some()
            || self.pending_register_name
            || self.pending_easymotion.is_some()
            || self.pending_find.is_some()
            || self.pending_textobj.is_some()
            || self.pending_replace
            || self.pending_g
            || self.pending_plugin_op.is_some()
            || self.pending_surround.is_some()
            // Typed-path tag collection (`ys…t{tag}>`, #630): the tag
            // input is data (spaces, quotes, …), never a mapping.
            || matches!(
                self.pending_operator
                    .as_ref()
                    .and_then(|o| o.surround.as_ref()),
                Some(SurroundState::AddAwaitTag { .. } | SurroundState::ChangeAwaitNewTag { .. })
            )
            || self.pending_ctrl_w
            || self.pending_z
            || self.pending_gs
            || self.pending_insert_register
            || self.pending_sneak.is_some()
            // One-literal-char pendings (#801): bracket-motion
            // second char, mark set/jump names, `ZZ`/`ZQ` second
            // char — all data in Vim, like sneak targets.
            || self.pending_bracket.is_some()
            || self.pending_mark.is_some()
            || self.pending_set_mark
            || self.pending_zz
            || self
                .insert_session
                .as_ref()
                .is_some_and(|s| s.block.is_some())
    }

    fn current_scope(&self) -> u8 {
        match self.mode {
            crate::Mode::Insert | crate::Mode::Replace => SCOPE_INSERT,
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock => {
                SCOPE_VISUAL
            }
            crate::Mode::Select | crate::Mode::SelectLine | crate::Mode::SelectBlock => {
                SCOPE_SELECT
            }
            crate::Mode::Normal => {
                if self.pending_operator.is_some() {
                    SCOPE_OPERATOR
                } else {
                    SCOPE_NORMAL
                }
            }
        }
    }

    /// Whether pending mappings currently expire after
    /// `timeoutlen`: the base `timeout` option, unless an
    /// `InsertEnter`/`InsertLeave` autocmd override is in force for
    /// the current mode (the shipped ideavimrc derives exactly
    /// that switching, #461). The shell reads this rather than the
    /// base option when driving expiry UI.
    pub fn effective_timeout(&self) -> bool {
        match self.mode {
            crate::Mode::Insert | crate::Mode::Replace => {
                self.insert_timeout.unwrap_or(self.options.timeout)
            }
            _ => self.normal_timeout.unwrap_or(self.options.timeout),
        }
    }

    fn mapping_expired(&self) -> bool {
        self.effective_timeout()
            && self.now_ms
                >= self
                    .mapping_since_ms
                    .saturating_add(self.options.timeoutlen)
    }

    fn flush_mapping_buffer(&mut self) {
        let buffered = std::mem::take(&mut self.mapping_buffer);
        if buffered.is_empty() {
            return;
        }
        let scope = self.current_scope();
        if let Some(mapping) = self.mapping_table.exact(scope, &buffered).cloned() {
            self.execute_mapping(mapping);
        } else {
            for key in buffered {
                self.dispatch(key);
            }
        }
    }

    /// Mapping-aware entry point: buffers keys that are a mapping
    /// prefix, fires exact mappings, and on mismatch replays the
    /// buffered keys unmapped followed by the current key as a
    /// built-in continuation (so `dw`, `gg`, Insert `jx` all work
    /// when `d`/`g`/`j` are also mapping prefixes).
    fn feed_mapped(&mut self, key: Key) {
        if self.mapping_table.is_empty() || self.mapping_bypass() {
            self.dispatch(key);
            return;
        }
        // Bounded loop, not tail recursion (#675): when the buffered
        // keys exactly match a mapping, executing it can re-buffer
        // the same prefix (its RHS starts with those keys), so
        // reprocessing the arriving key used to recurse once per
        // execution — with `mapping_depth` back at 0 between rounds,
        // the depth cap never trips and the stack overflows (found
        // by the vimrc_parse fuzz target on a corrupted ideavimrc
        // mapping). Each round executes at most one buffered
        // mapping; legit chains need a handful.
        for _round in 0..MAX_FEED_MAPPED_ROUNDS {
            if self.mapping_bypass() {
                self.dispatch(key);
                return;
            }
            if !self.mapping_buffer.is_empty() && self.mapping_expired() {
                self.flush_mapping_buffer();
                if self.mapping_bypass() {
                    self.dispatch(key);
                    return;
                }
            }
            let scope = self.current_scope();
            let mut candidate = self.mapping_buffer.clone();
            candidate.push(key);
            if self.mapping_table.has_longer(scope, &candidate) {
                self.mapping_buffer = candidate;
                self.mapping_since_ms = self.now_ms;
                return;
            }
            if let Some(mapping) = self.mapping_table.exact(scope, &candidate).cloned() {
                self.mapping_buffer.clear();
                self.execute_mapping(mapping);
                return;
            }
            if self.mapping_buffer.is_empty() {
                self.dispatch(key);
                return;
            }
            if let Some(mapping) = self
                .mapping_table
                .exact(scope, &self.mapping_buffer.clone())
                .cloned()
            {
                self.mapping_buffer.clear();
                self.execute_mapping(mapping);
                // The arriving key is fresh input after the exact
                // mapping fired (it may now be data for a plugin/ex
                // state the mapping opened; the next round handles
                // that, including the bypass check above).
                continue;
            }
            let buffered = std::mem::take(&mut self.mapping_buffer);
            for buffered_key in buffered {
                self.dispatch(buffered_key);
            }
            // Resolve the arriving key through the mapping layer in
            // the state the buffered keys left behind, not unmapped:
            // a `d` buffered behind the shipped `ds` mapping starts
            // operator-pending, so an arriving `n` must still find
            // the `onoremap n` LazyVim mapping (`?foo<CR>dn`), and a
            // prefix mismatch can likewise enter a new mode/scope.
            // The next bounded round rechecks bypass/expiry and
            // either buffers, fires a mapping, or dispatches.
            continue;
        }
        self.effects
            .push(VimEffect::Message("E223: recursive mapping".into()));
        self.dispatch(key);
    }

    fn execute_mapping(&mut self, mapping: Mapping) {
        if self.mapping_depth > 50 {
            self.effects
                .push(VimEffect::Message("E223: recursive mapping".into()));
            return;
        }
        if !self.take_expansion() {
            self.expansion_exhausted("E223: recursive mapping");
            return;
        }
        self.mapping_depth += 1;
        let tokens: Vec<RhsToken> = if let Some(expr) = &mapping.expr {
            let count = self.count.or(self.op_count).unwrap_or(0);
            let search_forward = self.search.direction() == SearchDirection::Forward;
            expr.evaluate(count, search_forward).to_vec()
        } else {
            mapping.rhs.clone()
        };
        for token in tokens {
            match token {
                RhsToken::Nop => {}
                RhsToken::Action(id) => self.emit_action(&id),
                RhsToken::Plug(name) => self.enter_plug(&name),
                RhsToken::Key(k) => {
                    if mapping.recursive {
                        self.feed_key_inner(k);
                    } else {
                        self.dispatch(k);
                    }
                }
            }
        }
        self.mapping_depth -= 1;
    }

    fn emit_action(&mut self, action_id: &str) {
        // Move-line actions resolve to the engine's built-in
        // move-line (#210, issue #457): the editor has no
        // move-lines command for the shell to fulfil, and a bare
        // command effect would shadow the built-in `<A-j>`/`<A-k>`
        // gestures the mapping exists to invoke.
        match action_id {
            "MoveLineDown" => {
                self.do_move_line_key('j');
                return;
            }
            "MoveLineUp" => {
                self.do_move_line_key('k');
                return;
            }
            _ => {}
        }
        match action_to_command(action_id) {
            Some(info) if info.stub => {
                self.effects.push(VimEffect::Message(format!(
                    "Not available yet: {}",
                    info.title
                )));
            }
            Some(info) => {
                self.effects
                    .push(VimEffect::Command(info.command_id.to_string()));
            }
            None => {
                self.effects.push(VimEffect::Message(format!(
                    "Unknown IntelliJ action: {action_id}"
                )));
            }
        }
    }

    fn enter_plug(&mut self, name: &str) {
        match name {
            // Surround plugs are inert when `set surround` is off
            // (#351), like the typed ys/cs/ds/S/gs* gestures.
            "YSurround" | "VSurround" | "DSurround" | "CSurround" if !self.options.surround => {}
            "YSurround" => {
                let count = self.count.take();
                self.pending_surround = Some(SurroundPending::Motion { count });
            }
            "VSurround" => {
                if matches!(
                    self.mode,
                    crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock
                ) {
                    self.pending_surround = Some(SurroundPending::VisualChar);
                } else {
                    self.effects
                        .push(VimEffect::Message("VSurround requires Visual mode".into()));
                }
            }
            "DSurround" => {
                self.pending_surround = Some(SurroundPending::DeleteChar);
            }
            "CSurround" => {
                self.pending_surround = Some(SurroundPending::ChangeOld);
            }
            // Easymotion entry points (#460): resolve through the
            // existing pending-sneak / pending-find machinery.
            // Completion labels every match instead of landing
            // first-match when labels are active (`set easymotion`
            // or the API overlay, #473); otherwise first-match
            // landing, like sneak. Unlike the surround plugs
            // resolution itself is not gated on `set easymotion`:
            // mapping a `<Plug>` is itself the opt-in. A pending
            // surround operator keeps its pending state instead.
            "(easymotion-s)" => {
                if self.pending_operator_surround_active() {
                    self.effects.push(VimEffect::Message(
                        "Unsupported <Plug> mapping: <Plug>(easymotion-s) during surround".into(),
                    ));
                } else {
                    let op = self.pending_operator.take();
                    let motion_count = self.count.take();
                    self.pending_sneak = Some(PendingSneak {
                        backward: false,
                        buf: String::new(),
                        op,
                        motion_count,
                        easymotion: true,
                    });
                }
            }
            "(easymotion-f)" => {
                if self.pending_operator_surround_active() {
                    self.effects.push(VimEffect::Message(
                        "Unsupported <Plug> mapping: <Plug>(easymotion-f) during surround".into(),
                    ));
                } else {
                    let op = self.pending_operator.take();
                    let motion_count = self.count.take();
                    self.pending_find = Some(PendingFind {
                        kind: FindOf::ToNext,
                        op,
                        motion_count,
                        easymotion: true,
                    });
                }
            }
            other if other.starts_with("(easymotion-") => {
                self.effects.push(VimEffect::Message(format!(
                    "Unsupported <Plug> mapping: <Plug>{other} (easymotion label jumps are not available yet; use <Plug>(easymotion-s) or f instead)"
                )));
            }
            other => {
                self.effects.push(VimEffect::Message(format!(
                    "Unknown <Plug> mapping: <Plug>{other}"
                )));
            }
        }
    }

    /// The motion character an arrow/Home/End key stands for
    /// outside Insert/Replace (`<Home>` is `0`, `<End>` is `$`).
    /// Non-arrow keys pass through unchanged.
    fn arrow_motion_char(key: Key) -> Key {
        match key {
            Key::Left => Key::Char('h'),
            Key::Right => Key::Char('l'),
            Key::Up => Key::Char('k'),
            Key::Down => Key::Char('j'),
            Key::Home => Key::Char('0'),
            Key::End => Key::Char('$'),
            other => other,
        }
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
        if self.pending_ctrl_w {
            self.pending_ctrl_w = false;
            self.handle_ctrl_w(key);
            return;
        }
        if self.pending_z {
            // `z{char}`: `zt`/`zz`/`zb` scroll the viewport (#528);
            // the fold commands (`zc`/`zo`/`za`/`zC`/`zO`/`zA`/`zx`/
            // `zX`/`zm`/`zr`/`zM`/`zR`/`zv`, #741) emit
            // [`VimEffect::Fold`] at the cursor line: the action is
            // applied to the fold snapshot immediately and reported to
            // the shell — previously they were consumed no-ops. Anything
            // else is consumed silently.
            self.pending_z = false;
            if let Key::Char(c) = key {
                if matches!(c, 't' | 'z' | 'b') {
                    self.do_z_scroll(c);
                } else if let Some(action) = fold_action(c) {
                    self.do_z_fold(action);
                }
            }
            return;
        }
        if self.pending_zz {
            // `ZZ` write-if-modified + quit (like `:x`), `ZQ` quit
            // discarding changes (like `:q!`) (#624). Anything else
            // cancels the prefix silently (Vim beeps).
            self.pending_zz = false;
            self.count = None;
            match key {
                Key::Char('Z') => self.effects.push(VimEffect::WriteQuit {
                    only_if_modified: true,
                    force: false,
                    // `ZZ` writes the current file (issue #684).
                    path: self.filename.clone(),
                    range: None,
                }),
                Key::Char('Q') => self.effects.push(VimEffect::Quit),
                _ => {}
            }
            return;
        }
        if self.pending_gs {
            self.pending_gs = false;
            self.handle_gs_alias(key);
            return;
        }
        // Doubled commentary: `gcc` (the second c completes it).
        if self.pending_plugin_op.is_some()
            && self.mode == crate::Mode::Normal
            && self.pending_operator.is_none()
            && self.pending_find.is_none()
            && self.pending_textobj.is_none()
            && !self.pending_g
            && key == Key::Char('c')
        {
            let Some(PluginOp::Comment { op_count }) = self.pending_plugin_op.take() else {
                unreachable!()
            };
            let total = multiply_counts(op_count, self.count.take()).unwrap_or(1);
            let range = linewise_range(&self.text, self.cursor, total);
            self.execute_commentary(range, "gcc".into(), Some(total));
            return;
        }
        if self.pending_surround.is_some() {
            // Motion sub-states delegate to the find/text-object/g
            // machinery, whose completion routes back here.
            let delegate = matches!(self.pending_surround, Some(SurroundPending::Motion { .. }))
                && (self.pending_find.is_some()
                    || self.pending_textobj.is_some()
                    || self.pending_g);
            if !delegate {
                self.dispatch_surround(key);
                return;
            }
        }
        if self.pending_sneak.is_some() {
            self.dispatch_sneak_input(key);
            return;
        }
        // Easymotion label choice (#473): label characters are data,
        // like find/sneak target chars — mappings must not see them.
        if self.pending_easymotion.is_some() {
            self.dispatch_easymotion_input(key);
            return;
        }
        // Arrow/Home/End keys are motions outside Insert: in Normal
        // and Visual they dispatch exactly like h/j/k/l/0/$, so
        // counts and pending operators apply (`3<Down>`, `d<Right>`).
        // The conversion is skipped while a data-entry pending
        // (find char, text object, replace char, register/macro
        // name, `g` prefix) is expecting a literal character — those
        // pendings are handled inside the mode dispatchers and see
        // the raw key (which cancels them). Select mode handles
        // arrows itself (selection extension, not typing).
        let key = match (self.mode, key) {
            (
                crate::Mode::Normal,
                Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End,
            ) if self.pending_find.is_none()
                && self.pending_textobj.is_none()
                && !self.pending_replace
                && self.pending_macro.is_none()
                && !self.pending_register_name
                && !self.pending_g
                && !self.pending_gs_surround =>
            {
                Self::arrow_motion_char(key)
            }
            (
                crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock,
                Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End,
            ) if self.pending_find.is_none()
                && self.pending_textobj.is_none()
                && !self.pending_register_name
                && !self.pending_g
                && !self.pending_visual_surround
                && !self.pending_replace
                && !self.pending_gs_visual =>
            {
                Self::arrow_motion_char(key)
            }
            _ => key,
        };
        match self.mode {
            crate::Mode::Insert | crate::Mode::Replace => self.dispatch_insert(key),
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock => {
                self.dispatch_visual(key)
            }
            crate::Mode::Select | crate::Mode::SelectLine | crate::Mode::SelectBlock => {
                self.dispatch_select(key)
            }
            crate::Mode::Normal => self.dispatch_normal(key),
        }
    }

    // -- search / ex cmdline inputs ------------------------------------

    /// Recomputes the incsearch preview after the search prompt
    /// text changed (#623): the match for the current text, the
    /// origin when there is none (or the text is empty).
    fn refresh_search_preview(&mut self, input: &SearchInput) {
        if input.buf.is_empty() || !self.search.options().incsearch {
            self.cursor = input.origin;
        } else if let Some((start, _)) =
            self.search
                .incsearch_match(&self.text, input.origin, &input.buf, input.dir)
        {
            // Incsearch preview never opens folds (§4.3); a hidden
            // preview target snaps to its fold header.
            self.cursor = self.snap_hidden_cursor_pos(start);
        } else {
            self.cursor = input.origin;
        }
        self.sync_goal();
    }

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
                        self.record_jump(input.origin);
                        self.set_context_mark_at(input.origin);
                        self.cursor = m.0;
                        // Class B search landing: reveal the match line.
                        self.reveal_cursor_if_hidden();
                        self.adjust_viewport_for_cursor();
                    }
                } else {
                    match self.search.set_pattern(&pat, dir) {
                        Ok(()) => {
                            self.registers.set_search_text(pat.clone());
                            // Accept lands exactly like a plain
                            // search (#732): the strict step from the
                            // origin, excluding a match starting at
                            // the origin. Preferring the inclusive
                            // incsearch preview here shifted every
                            // search by one match whenever the cursor
                            // started on a match (the shipped config
                            // enables incsearch). The preview still
                            // shows at-or-after while typing; with
                            // wrapscan the only-match-at-origin case
                            // still lands on it via the wrap.
                            let found = self.search.next_dir(&self.text, input.origin, dir, count);
                            match found {
                                Some((start, _)) => {
                                    self.record_jump(input.origin);
                                    self.set_context_mark_at(input.origin);
                                    self.cursor = start;
                                    // Class B search landing: reveal the match line.
                                    self.reveal_cursor_if_hidden();
                                    self.sync_goal();
                                    self.adjust_viewport_for_cursor();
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
            Key::Backspace | Key::Ctrl('h') => {
                input.buf.pop();
                self.refresh_search_preview(&input);
                self.pending_search = Some(input);
            }
            Key::Char(c) => {
                input.buf.push(c);
                self.refresh_search_preview(&input);
                self.pending_search = Some(input);
            }
            // Cmdline editing keys (#623): `<C-U>` clears the line,
            // `<C-W>` deletes the word before the cursor.
            Key::Ctrl('u') => {
                input.buf.clear();
                self.refresh_search_preview(&input);
                self.pending_search = Some(input);
            }
            Key::Ctrl('w') => {
                delete_word_before_cursor(&mut input.buf);
                self.refresh_search_preview(&input);
                self.pending_search = Some(input);
            }
            // `<Up>`/`<Down>` walk the search history (#623); past
            // the newest entry restores the in-progress line.
            Key::Up | Key::Down => {
                let hist: Vec<String> = self.search.history().to_vec();
                if key == Key::Up {
                    match input.hist_pos {
                        None => {
                            if let Some(last) = hist.last() {
                                input.hist_saved = std::mem::take(&mut input.buf);
                                input.buf = last.clone();
                                input.hist_pos = Some(hist.len() - 1);
                            }
                        }
                        Some(0) => {}
                        Some(p) => {
                            input.hist_pos = Some(p - 1);
                            input.buf = hist[p - 1].clone();
                        }
                    }
                } else {
                    match input.hist_pos {
                        None => {}
                        Some(p) if p + 1 < hist.len() => {
                            input.hist_pos = Some(p + 1);
                            input.buf = hist[p + 1].clone();
                        }
                        Some(_) => {
                            input.hist_pos = None;
                            input.buf = std::mem::take(&mut input.hist_saved);
                        }
                    }
                }
                self.refresh_search_preview(&input);
                self.pending_search = Some(input);
            }
            Key::Tab => {
                // No cmdline completion in the core; ignore.
                self.pending_search = Some(input);
            }
            Key::Ctrl(_) | Key::Alt(_) => {
                self.pending_search = Some(input);
            }
            // No cmdline cursor in the core (the prompt model is
            // append-at-end); the shell rewrites the buffer itself
            // when it handles these.
            Key::Left | Key::Right | Key::Home | Key::End => {
                self.pending_search = Some(input);
            }
        }
    }

    fn dispatch_ex_input(&mut self, key: Key) {
        let mut buf = self.pending_ex.take().unwrap();
        // `<C-V>` quoting: insert the next key literally (control
        // keys become their control characters, which the
        // `:normal` key parser maps back to the named keys).
        if self.pending_ex_quote {
            self.pending_ex_quote = false;
            match key {
                Key::Esc => buf.push('\u{1b}'),
                Key::Enter => buf.push('\r'),
                Key::Char(c) => buf.push(c),
                Key::Ctrl(c) => {
                    let code = (c as u32).saturating_sub('a' as u32 - 1);
                    if let Some(ch) = char::from_u32(code) {
                        buf.push(ch);
                    }
                }
                Key::Tab => buf.push('\t'),
                _ => {}
            }
            self.pending_ex = Some(buf);
            return;
        }
        match key {
            Key::Ctrl('v') => {
                self.pending_ex_quote = true;
                self.pending_ex = Some(buf);
            }
            Key::Esc | Key::Ctrl('c') => {
                // Cancelling from a visual-opened prompt returns to
                // the selection, as in Vim.
                self.pending_ex_from_visual = false;
                self.ex_hist_pos = None;
                self.ex_hist_saved.clear();
            }
            Key::Enter => {
                // Record the command for `<Up>`/`<Down>` recall
                // (#623), consecutive duplicates collapsed like the
                // search history.
                if !buf.is_empty()
                    && self.ex_history.last().map(|s| s.as_str()) != Some(buf.as_str())
                {
                    self.ex_history.push(buf.clone());
                    if self.ex_history.len() > 100 {
                        self.ex_history.remove(0);
                    }
                }
                self.ex_hist_pos = None;
                self.ex_hist_saved.clear();
                if self.pending_ex_from_visual {
                    self.pending_ex_from_visual = false;
                    self.exit_visual();
                }
                self.run_ex(&buf);
            }
            Key::Backspace | Key::Ctrl('h') => {
                buf.pop();
                self.pending_ex = Some(buf);
            }
            Key::Char(c) => {
                buf.push(c);
                self.pending_ex = Some(buf);
            }
            // Cmdline editing keys (#623).
            Key::Ctrl('u') => {
                buf.clear();
                self.pending_ex = Some(buf);
            }
            Key::Ctrl('w') => {
                delete_word_before_cursor(&mut buf);
                self.pending_ex = Some(buf);
            }
            Key::Up | Key::Down => {
                if key == Key::Up {
                    match self.ex_hist_pos {
                        None => {
                            if let Some(last) = self.ex_history.last().cloned() {
                                self.ex_hist_saved = std::mem::take(&mut buf);
                                buf = last;
                                self.ex_hist_pos = Some(self.ex_history.len() - 1);
                            }
                        }
                        Some(0) => {}
                        Some(p) => {
                            self.ex_hist_pos = Some(p - 1);
                            buf = self.ex_history[p - 1].clone();
                        }
                    }
                } else {
                    match self.ex_hist_pos {
                        None => {}
                        Some(p) if p + 1 < self.ex_history.len() => {
                            self.ex_hist_pos = Some(p + 1);
                            buf = self.ex_history[p + 1].clone();
                        }
                        Some(_) => {
                            self.ex_hist_pos = None;
                            buf = std::mem::take(&mut self.ex_hist_saved);
                        }
                    }
                }
                self.pending_ex = Some(buf);
            }
            Key::Tab | Key::Ctrl(_) | Key::Alt(_) => {
                self.pending_ex = Some(buf);
            }
            // No cmdline cursor in the core (the prompt model is
            // append-at-end); the shell rewrites the buffer itself
            // when it handles these.
            Key::Left | Key::Right | Key::Home | Key::End => {
                self.pending_ex = Some(buf);
            }
        }
    }

    /// Range/count-prefixed `:undo`/`:redo`/`:echo` (issue #737,
    /// Vim-probed): a bare number before `undo` is its `{N}`
    /// change argument (`2undo` ≡ `undo 2`), and an explicit
    /// trailing number wins over the prefix (`2undo 3` ≡
    /// `undo 3`); any other range before `undo` is ignored (one
    /// step back, `%undo` ≡ `undo`); any range or count before
    /// `redo`/`echo` is E481. Returns false for everything else
    /// so the `ex.rs` layer keeps owning ranges.
    fn run_ex_prefixed_undo_redo_echo(&mut self, trimmed: &str) -> bool {
        let Some(name_start) = trimmed.find(|c: char| c.is_alphabetic()) else {
            return false;
        };
        let prefix = &trimmed[..name_start];
        if prefix.is_empty()
            || !prefix
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '%' | '$' | '.' | ',' | '+' | '-'))
        {
            return false;
        }
        let rest = &trimmed[name_start..];
        let (name_part, after) = match rest.find(char::is_whitespace) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest.trim_end(), ""),
        };
        let name = name_part.strip_suffix('!').unwrap_or(name_part);
        let args = after.trim();
        match name {
            "u" | "un" | "und" | "undo" => {
                let jump = if ex_all_digits(prefix) {
                    Some(ex_parse_clamped(prefix))
                } else {
                    None
                };
                self.exec_ex_undo(args, jump);
                true
            }
            "redo" | "red" | "echo" | "ech" => {
                self.effects.push(VimEffect::Message(format!(
                    "E481: No range allowed: {trimmed}"
                )));
                true
            }
            _ => false,
        }
    }

    /// Shared `:undo` execution (issue #737): a numeric argument
    /// jumps to that change number (either direction, E830 when
    /// unknown), else `jump` from a numeric prefix applies, else
    /// one step back. Non-numeric trailing text is E488.
    fn exec_ex_undo(&mut self, args: &str, jump: Option<i64>) {
        if !args.is_empty() && !ex_all_digits(args) {
            self.effects.push(VimEffect::Message(format!(
                "E488: Trailing characters: {args}"
            )));
        } else if ex_all_digits(args) || jump.is_some() {
            let target = if ex_all_digits(args) {
                ex_parse_clamped(args)
            } else {
                jump.unwrap_or_default()
            };
            if !self.undo_to_seq(target) {
                self.effects.push(VimEffect::Message(format!(
                    "E830: Undo number {target} not found"
                )));
            }
        } else if self.undo_stack.is_empty() {
            self.effects
                .push(VimEffect::Message("Already at oldest change".into()));
        } else {
            self.do_undo();
        }
    }

    /// Config-layer ex commands handled here (`:set`,
    /// `:history`, `:registers`, `:jumps`, `:marks`, `:nmap`,
    /// `:undo`/`:redo`/`:echo`).
    /// `:bd[elete]` is *not* handled here since #532: it parses in
    /// `ex.rs` (leading buffer-number address + optional name/`!`)
    /// and surfaces as [`VimEffect::BufferDelete`].
    /// Returns true when the command was fully handled.
    fn run_ex_config_command(&mut self, input: &str) -> bool {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return false;
        }
        // A leading range/count before `:undo`/`:redo`/`:echo`
        // never reaches the match below (the digit bail), so it
        // is resolved first — still only in this layer, so
        // `ex.rs` ranges (`:2s…`, #811 buffer commands) are
        // untouched and no command has two arms.
        if self.run_ex_prefixed_undo_redo_echo(trimmed) {
            return true;
        }
        if trimmed.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '%' | '$' | '.')) {
            return false;
        }
        let first_ws = input.find(char::is_whitespace);
        let (name_part, after) = match first_ws {
            Some(i) => (&input[..i], &input[i..]),
            None => (input.trim_end(), ""),
        };
        let (name, force) = match name_part.strip_suffix('!') {
            Some(n) => (n, true),
            None => (name_part, false),
        };
        let args = after.trim();
        match name {
            "set" | "setlocal" | "setglobal" => {
                if args.is_empty() {
                    // Bare `:set` lists the current option values
                    // (#353) instead of falling through to E492.
                    self.effects
                        .push(VimEffect::Message(self.options.describe_all()));
                    return true;
                }
                let mut foldlevel_assigned = false;
                for token in args.split_whitespace() {
                    if token.ends_with('?') {
                        // `:set opt?` query (#353): report the value,
                        // change nothing.
                        match self.options.query_token(token) {
                            Ok(line) => self.effects.push(VimEffect::Message(line)),
                            Err(e) => {
                                self.effects.push(VimEffect::Message(e));
                                return true;
                            }
                        }
                        continue;
                    }
                    let toggling = token.ends_with('!');
                    if let Err(e) = self.options.apply_token(token) {
                        // Tokens before the failing one already changed the
                        // option record; sync the derived state and fold
                        // mirrors before returning so they never drift.
                        self.effects.push(VimEffect::Message(e));
                        self.sync_options();
                        if foldlevel_assigned {
                            self.sync_fold_option_mirrors(true);
                        }
                        return true;
                    }
                    if ["+=", "-=", "="].iter().any(|op| {
                        token.split_once(op).is_some_and(|(name, _)| {
                            crate::options::canonical(name.trim()) == "foldlevel"
                        })
                    }) {
                        foldlevel_assigned = true;
                    }
                    if toggling {
                        let base = token.strip_suffix('!').unwrap_or(token);
                        let canon = crate::options::canonical(base);
                        let id = match canon {
                            "number" => Some("editor.toggleLineNumbers"),
                            "relativenumber" => Some("editor.toggleRelativeLineNumbers"),
                            "wrap" => Some("editor.toggleWrap"),
                            _ => None,
                        };
                        if let Some(id) = id {
                            self.effects.push(VimEffect::Command(id.to_string()));
                        }
                    }
                }
                self.sync_options();
                if foldlevel_assigned {
                    self.sync_fold_option_mirrors(true);
                }
                true
            }
            "history" => {
                let id = if args.starts_with('/') {
                    "vim.searchHistory"
                } else {
                    "vim.commandHistory"
                };
                self.effects.push(VimEffect::Command(id.to_string()));
                true
            }
            "registers" => {
                self.effects
                    .push(VimEffect::Command("vim.showRegisters".into()));
                true
            }
            "jumps" => {
                self.effects
                    .push(VimEffect::Command("vim.showJumps".into()));
                true
            }
            "marks" => {
                self.effects
                    .push(VimEffect::Command("vim.showMarks".into()));
                true
            }
            "nmap" => {
                // `:nmap <Space><CR>` arrives as "nmap " (a trailing
                // space): that lists leader mappings.
                let id = if !after.is_empty() {
                    "vim.listLeaderMappings"
                } else {
                    "vim.listMappings"
                };
                self.effects.push(VimEffect::Command(id.to_string()));
                true
            }
            // `:u[ndo]`/`:red[o]` run the snapshot stacks
            // directly (issue #737); Vim reports the
            // oldest/newest-change message instead of silently
            // doing nothing when there is nothing to undo/redo.
            // `:undo {N}` jumps to change `N` (see `undo_to_seq`);
            // `:undo!`'s forget-history form is out of scope and
            // behaves as a plain undo here.
            "u" | "un" | "und" | "undo" => {
                self.exec_ex_undo(args, None);
                true
            }
            "redo" | "red" => {
                if force {
                    self.effects.push(VimEffect::Message(format!(
                        "E477: No ! allowed: {name_part}"
                    )));
                } else if !args.is_empty() {
                    self.effects.push(VimEffect::Message(format!(
                        "E488: Trailing characters: {args}"
                    )));
                } else if self.redo_stack.is_empty() {
                    self.effects
                        .push(VimEffect::Message("Already at newest change".into()));
                } else {
                    self.do_redo();
                }
                true
            }
            // `:echo`/`:ech`: evaluate the expression subset
            // (literals, `g:`/bare variables, `&options`,
            // arithmetic, `.` concatenation) and show the result;
            // bare `:echo` shows an empty line, as in Vim.
            "echo" | "ech" => {
                if force {
                    self.effects.push(VimEffect::Message(format!(
                        "E477: No ! allowed: {name_part}"
                    )));
                } else if args.is_empty() {
                    self.effects.push(VimEffect::Message(String::new()));
                } else {
                    match self.eval_echo(args) {
                        Ok(text) => self.effects.push(VimEffect::Message(text)),
                        Err(e) => self.effects.push(VimEffect::Message(e)),
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Evaluates a `:echo` argument string: one or more
    /// space-separated expressions joined with single spaces
    /// (Vim-probed). Errors come back as Vim-style messages.
    fn eval_echo(&self, args: &str) -> Result<String, String> {
        let mut parser = EchoParser::new(args, self);
        let mut parts = Vec::new();
        while !parser.at_end() {
            parts.push(parser.parse_expr()?.display());
        }
        Ok(parts.join(" "))
    }

    /// `&name` in a `:echo` expression: booleans as 1/0, numeric
    /// options as numbers, other options as their `:set` value
    /// text; unknown options report E113, as in Vim.
    fn option_echo(&self, name: &str) -> Result<EchoValue, String> {
        if let Some(b) = self.options.bool_value(name) {
            return Ok(EchoValue::Number(i64::from(b)));
        }
        match self.options.query_token(name) {
            Ok(line) => {
                let value = line.split('=').nth(1).unwrap_or("").trim();
                match value.parse::<i64>() {
                    Ok(n) => Ok(EchoValue::Number(n)),
                    Err(_) => Ok(EchoValue::Text(value.to_string())),
                }
            }
            Err(_) => Err(format!("E113: Unknown option: {name}")),
        }
    }

    /// A variable name in a `:echo` expression: `v:true` /
    /// `v:false`, otherwise a config `let` global (`g:name` and
    /// bare `name` resolve against the same map, which keys
    /// `g:` names stripped). Missing names report E121.
    fn variable_echo(&self, name: &str) -> Result<EchoValue, String> {
        match name {
            "v:true" => return Ok(EchoValue::Bool(true)),
            "v:false" => return Ok(EchoValue::Bool(false)),
            _ => {}
        }
        let key = name.strip_prefix("g:").unwrap_or(name);
        let value = self
            .applied_config
            .as_ref()
            .and_then(|config| config.globals.get(key));
        match value {
            Some(crate::config::VimValue::Str(s)) => Ok(EchoValue::Text(s.clone())),
            Some(crate::config::VimValue::Int(n)) => Ok(EchoValue::Number(*n)),
            Some(crate::config::VimValue::Bool(b)) => Ok(EchoValue::Bool(*b)),
            None => Err(format!("E121: Undefined variable: {name}")),
        }
    }

    fn run_ex(&mut self, input: &str) {
        // `@:` repeats the last executed ex command (issue #628);
        // recorded even on parse failure, as in Vim's history.
        // The `:g` loop below saves/restores this around its inner
        // commands so `@:` repeats the whole `:g…`, not the inner.
        let trimmed = input.trim();
        if !trimmed.is_empty() {
            self.last_ex_command = Some(trimmed.to_string());
        }
        if self.run_ex_config_command(input) {
            return;
        }
        let cmd = match parse_ex(input) {
            Ok(c) => c,
            Err(e) => {
                self.effects.push(VimEffect::Message(e));
                return;
            }
        };
        // `:normal` (and `:g`/`:v` whose inner command is `:normal`
        // or another `:g`/`:v`) needs the key replay engine; those
        // run in the line loop below. Pure inner ex commands go
        // through `execute_ex`'s `:g` recursion.
        let needs_state = match &cmd {
            ExCommand::Normal { .. } => true,
            ExCommand::Global { cmd: inner, .. } => matches!(
                parse_ex(inner),
                Ok(ExCommand::Normal { .. } | ExCommand::Global { .. })
            ),
            _ => false,
        };
        if needs_state {
            self.run_ex_global_normal(&cmd);
            return;
        }
        let pre_text = self.text.clone();
        let pre_cursor = self.cursor;
        let mark_lines = self.mark_lines_vec();
        let ctx = ExContext {
            filename: self.filename.as_deref(),
            modified: self.modified,
            last_substitute: self.last_substitute.as_deref(),
            marks: &mark_lines,
            shiftwidth: self.shiftwidth,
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
            self.assign_text(out.text);
            self.bump_text_version();
            self.modified = true;
        }
        self.cursor = out.cursor;
        // Ex goto (`:{line}`, bare address/pattern): class C landing —
        // a hidden target rests on its enclosing closed fold's header
        // (first non-blank, like `G`/`gg`), without opening the fold.
        {
            let line = line_of_char(&self.text, self.cursor);
            if let Some(header) = hidden_header_line(self.fold_state.hidden_lines(), line) {
                let range = line_range_by_index_char(&self.text, header);
                self.cursor = first_nonblank_char(&self.text, range);
            }
        }
        self.sync_goal();
        if let Some((reg, deleted_text)) = &out.deleted {
            self.store_deleted_lines(*reg, deleted_text);
        }
        if let Some((reg, yanked_text)) = &out.yanked {
            self.store_yanked_lines(*reg, yanked_text);
        }
        if let Some(body) = &out.last_substitute {
            self.last_substitute = Some(body.clone());
        }
        for fx in &out.effects {
            match fx {
                ExEffect::ClearHighlight => {
                    self.effects
                        .push(VimEffect::Command("vim.clearSearchHighlight".into()));
                }
                other => self.effects.push(VimEffect::from(other)),
            }
        }
        // A write clears `modified` only when it covered the whole
        // buffer (issue #645): a ranged `:1,2w` leaves the rest
        // unwritten, so the buffer is still modified. The last line
        // index is the text's '\n' count (line_ranges semantics).
        let whole_buffer_write = match out.effects.first() {
            Some(ExEffect::Write { range, .. } | ExEffect::WriteQuit { range, .. }) => {
                match range {
                    None => true,
                    Some((first, last)) => *first == 0 && *last == self.text.matches('\n').count(),
                }
            }
            _ => false,
        };
        if whole_buffer_write {
            self.modified = false;
        }
        if let Some(msg) = out.message {
            self.effects.push(VimEffect::Message(msg));
        }
    }

    /// Marks as `(name, 0-based line)` pairs for ex resolution.
    fn mark_lines_vec(&self) -> Vec<(char, usize)> {
        self.motion_ctx
            .marks
            .iter()
            .map(|(name, (line, _))| (*name, *line))
            .collect()
    }

    /// Stores `:d`-deleted lines with large-delete routing
    /// (probed: `:d a` fills both `a` and the numbered `1`;
    /// black hole discards everything).
    fn store_deleted_lines(&mut self, reg: RegisterName, text: &str) {
        let content = RegisterContent::linewise(text.to_string());
        match reg {
            RegisterName::BlackHole => {}
            RegisterName::Unnamed => {
                self.registers.store(reg, content, Action::Delete, true);
            }
            other => {
                self.registers
                    .store(other, content.clone(), Action::Delete, true);
                self.registers
                    .store(RegisterName::Unnamed, content, Action::Delete, true);
            }
        }
    }

    /// Stores `:y`-yanked lines with yank routing (the `0`
    /// register fills; the numbered delete shift does not run).
    fn store_yanked_lines(&mut self, reg: RegisterName, text: &str) {
        let content = RegisterContent::linewise(text.to_string());
        match reg {
            RegisterName::BlackHole => {}
            RegisterName::Unnamed => {
                self.registers.store(reg, content, Action::Yank, false);
            }
            other => {
                self.registers
                    .store(other, content.clone(), Action::Yank, true);
                self.registers
                    .store(RegisterName::Unnamed, content, Action::Yank, true);
            }
        }
    }

    fn resolve_ex_range(&mut self, range: Option<AddressRange>) -> Result<(usize, usize), String> {
        match range {
            Some(r) => {
                let marks = self.mark_lines_vec();
                crate::ex::resolve_range_lines(
                    &r,
                    &self.text,
                    self.cursor,
                    &marks,
                    &mut self.search,
                )
            }
            None => {
                let li = line_of_char(&self.text, self.cursor);
                Ok((li, li))
            }
        }
    }

    fn line_count_now(&self) -> usize {
        self.text.bytes().filter(|&b| b == b'\n').count() + 1
    }

    fn goto_line_start(&mut self, li: usize) {
        let (ls, _) = line_range_by_index_char(&self.text, li);
        self.cursor = ls;
        self.sync_goal();
    }

    /// Executes a `:normal` key string through the replay engine,
    /// sharing the outer feed's key budget (like macro playback).
    /// Insert/Replace left open by the keys is ended, and a Visual
    /// selection left open is dropped — Vim ends both at the end
    /// of each `:normal` line (probed).
    fn feed_normal_keys_str(&mut self, keys: &str) {
        for key in parse_normal_keys(keys) {
            if self.key_budget == 0 {
                break;
            }
            self.feed_key_inner(key);
        }
        if matches!(self.mode, crate::Mode::Insert | crate::Mode::Replace) {
            self.leave_insert();
        } else if matches!(
            self.mode,
            crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock
        ) {
            self.exit_visual();
        }
        self.clamp_cursor();
    }

    /// VimState-layer `:normal` / `:g` / `:v` execution (see
    /// `run_ex`): per-line cursor placement at column 0, inner
    /// commands through `run_ex` or the key replay, one undo
    /// snapshot for the whole range.
    fn run_ex_global_normal(&mut self, cmd: &ExCommand) {
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        self.undo_suppress += 1;
        match cmd {
            ExCommand::Normal { range, keys } => {
                let keys = keys.clone();
                match self.resolve_ex_range(range.clone()) {
                    Ok((first, last)) => {
                        let mut delta: i64 = 0;
                        for li in first..=last {
                            let total = self.line_count_now();
                            let target = (li as i64 + delta).clamp(0, total as i64 - 1) as usize;
                            self.goto_line_start(target);
                            let before = total as i64;
                            self.feed_normal_keys_str(&keys);
                            delta += self.line_count_now() as i64 - before;
                        }
                    }
                    Err(e) => self.effects.push(VimEffect::Message(e)),
                }
            }
            ExCommand::Global {
                range,
                pattern,
                invert,
                cmd: inner,
            } => {
                let inner = inner.clone();
                let pattern = pattern.clone();
                let invert = *invert;
                let range = range.clone();
                self.run_global_lines(range, &pattern, invert, &inner);
            }
            _ => {}
        }
        self.undo_suppress = self.undo_suppress.saturating_sub(1);
        if self.text != pre.0 {
            self.push_undo_snapshot_taken(pre);
            self.modified = true;
        }
        self.clamp_cursor();
        self.sync_goal();
    }

    fn run_global_lines(
        &mut self,
        range: Option<AddressRange>,
        pattern: &str,
        invert: bool,
        inner: &str,
    ) {
        // Vim resolves the range BEFORE the :g pattern replaces
        // @/ (issue #599; twin of `execute_global` in ex.rs).
        // No range on `:g`/`:v` means the whole buffer (unlike
        // `:normal`, whose default is the cursor line).
        let (first, last) = match range {
            Some(_) => match self.resolve_ex_range(range) {
                Ok(pair) => pair,
                Err(e) => {
                    self.effects.push(VimEffect::Message(e));
                    return;
                }
            },
            None => (0, self.line_count_now() - 1),
        };
        let pat = if pattern.is_empty() {
            self.search.pattern().to_string()
        } else {
            pattern.to_string()
        };
        if pat.is_empty() {
            self.effects.push(VimEffect::Message(
                "E35: No previous regular expression".into(),
            ));
            return;
        }
        let case = crate::search::case_sensitivity(&pat, &self.search.options());
        let re = match crate::search::compile_with_case(&pat, case) {
            Ok(re) => re,
            Err(e) => {
                self.effects.push(VimEffect::Message(e));
                return;
            }
        };
        // Vim: `:g` sets the search pattern (probed via getreg('/')),
        // after the range has resolved (issue #599).
        let _ = self.search.set_pattern(&pat, SearchDirection::Forward);
        self.registers.set_search_text(pat.clone());
        let mut matched: Vec<usize> = Vec::new();
        for li in first..=last {
            let (ls, le) = line_range_by_index_char(&self.text, li);
            let line = slice_char_range(&self.text, ls..le);
            if re.is_match(&line) != invert {
                matched.push(li);
            }
        }
        if inner.trim().is_empty() {
            // Bare `:g/pat/` prints the selected lines (probed).
            if let Some(&last_m) = matched.last() {
                self.goto_line_start(last_m);
            }
            if !matched.is_empty() {
                let lines: Vec<String> = matched
                    .iter()
                    .map(|&li| {
                        let (ls, le) = line_range_by_index_char(&self.text, li);
                        slice_char_range(&self.text, ls..le)
                    })
                    .collect();
                self.effects.push(VimEffect::Message(lines.join("\n")));
            }
            return;
        }
        // Inner commands must not overwrite the recorded `@:`
        // target (issue #628): it stays the whole `:g…` command.
        let saved_ex_command = self.last_ex_command.clone();
        let mut delta: i64 = 0;
        for &li in &matched {
            let total = self.line_count_now();
            let target = (li as i64 + delta).clamp(0, total as i64 - 1) as usize;
            self.goto_line_start(target);
            let before = total as i64;
            let fx_before = self.effects.len();
            match parse_ex(inner) {
                Ok(ExCommand::Normal { keys, .. }) => {
                    let keys = keys.clone();
                    self.feed_normal_keys_str(&keys);
                }
                _ => self.run_ex(inner),
            }
            // Inner `E###` errors inside `:g` are suppressed and
            // processing continues (probed against Vim 9.1).
            let tail: Vec<VimEffect> = self
                .effects
                .drain(fx_before..)
                .filter(|e| !is_error_message(e))
                .collect();
            self.effects.extend(tail);
            delta += self.line_count_now() as i64 - before;
        }
        self.last_ex_command = saved_ex_command;
    }

    // -- config-layer commands (window keys, gs aliases) -----------------

    fn handle_ctrl_w(&mut self, key: Key) {
        // `<C-w><C-h>` and friends are the same subcommands as
        // `<C-w>h` in Vim.
        let c = match key {
            Key::Char(c) | Key::Ctrl(c) => c,
            _ => return,
        };
        let id = match c {
            'h' => Some("window.focusLeft"),
            'j' => Some("window.focusDown"),
            'k' => Some("window.focusUp"),
            'l' => Some("window.focusRight"),
            'c' => Some("window.close"),
            's' => Some("window.splitBelow"),
            'v' => Some("window.splitRight"),
            'w' => Some("window.cycleFocus"),
            'p' => Some("window.focusPrevious"),
            'o' => Some("window.closeOthers"),
            '=' => Some("window.equalizeSizes"),
            _ => None,
        };
        self.cancel_pending();
        if let Some(id) = id {
            self.effects.push(VimEffect::Command(id.to_string()));
            return;
        }
        // Move/rotate/swap/resize subcommands have no iPad meaning
        // yet (issue #521): say so instead of silently swallowing
        // the key. Unrecognized chars (count digits etc.) stay
        // silent, as before.
        let stub = match c {
            'H' | 'J' | 'K' | 'L' => Some("Move Split"),
            'r' => Some("Rotate Splits"),
            'x' => Some("Exchange Splits"),
            't' => Some("Open Tab"),
            'T' => Some("Move Split to New Tab"),
            '+' | '-' | '<' | '>' | '_' | '|' => Some("Resize Split"),
            _ => None,
        };
        if let Some(title) = stub {
            self.effects
                .push(VimEffect::Message(format!("Not available yet: {title}")));
        }
    }

    fn handle_gs_alias(&mut self, key: Key) {
        let Key::Char(c) = key else { return };
        match c {
            'a' => {
                if matches!(
                    self.mode,
                    crate::Mode::Visual | crate::Mode::VisualLine | crate::Mode::VisualBlock
                ) {
                    self.enter_plug("VSurround");
                } else {
                    self.enter_plug("YSurround");
                }
            }
            'd' => self.enter_plug("DSurround"),
            'r' => self.enter_plug("CSurround"),
            _ => {}
        }
    }

    fn execute_commentary(&mut self, range: OpRange, dot_body: String, dot_count: Option<usize>) {
        let chars = to_chars(&self.text);
        let (first, last) = range.lines(&chars);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        let cs = CommentString::parse(&self.commentstring);
        let out = toggle_comment(&self.text, self.cursor, first, last, &cs);
        if out.changed {
            self.assign_text(out.text);
            self.bump_text_version();
            self.cursor = out.cursor;
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
            self.last_change = Some(DotChange {
                prefix: String::new(),
                count: dot_count,
                body: dot_body,
                insert: String::new(),
                enter_insert: false,
            });
        }
        self.count = None;
        self.clamp_cursor();
        self.sync_goal();
    }

    fn do_visual_commentary(&mut self) {
        let Some(v) = self.visual else { return };
        self.count = None;
        let sel = v.selection(&self.text, self.cursor);
        let chars = to_chars(&self.text);
        let first_line = line_of(&chars, sel.ranges[0].start);
        let last_seg_end = sel.ranges[sel.ranges.len() - 1].end;
        let last_line = line_of(&chars, last_seg_end.saturating_sub(1).min(chars.len()));
        self.note_last_visual(&v);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        let cs = CommentString::parse(&self.commentstring);
        let out = toggle_comment(&self.text, self.cursor, first_line, last_line, &cs);
        self.visual = None;
        self.mode = crate::Mode::Normal;
        if out.changed {
            self.assign_text(out.text);
            self.bump_text_version();
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        // Visual operators park the cursor at the start of the selection.
        let new_chars = to_chars(&self.text);
        let ranges = line_ranges(&new_chars);
        let li = first_line.min(ranges.len() - 1);
        self.cursor = ranges[li].0;
        self.sync_goal();
        self.clamp_cursor();
    }

    // -- surround ---------------------------------------------------------

    fn dispatch_surround(&mut self, key: Key) {
        let pending = self.pending_surround.clone().unwrap();
        match pending {
            SurroundPending::Motion { count } => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('s')
                    if self.pending_find.is_none()
                        && self.pending_textobj.is_none()
                        && !self.pending_g =>
                {
                    // `yss`: wrap whole line(s).
                    let total = multiply_counts(count, self.count.take()).unwrap_or(1);
                    let range = linewise_range(&self.text, self.cursor, total);
                    let dot = "yss".to_string();
                    self.pending_surround = Some(SurroundPending::Char(SurroundJob::WrapRange {
                        start: range.start,
                        end: range.end,
                        dot: Some(dot),
                    }));
                }
                Key::Char(c @ ('i' | 'a')) => {
                    self.pending_textobj = Some((c == 'a', None, self.count.take()));
                }
                Key::Char('g') if !self.pending_g => {
                    self.pending_g = true;
                }
                Key::Char(c @ ('f' | 'F' | 't' | 'T')) => {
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
                        easymotion: false,
                    });
                }
                Key::Char(c) if c.is_ascii_digit() && (self.count.is_some() || c != '0') => {
                    self.push_count_digit(c);
                }
                Key::Char(c) => {
                    // Only the post-entry count goes into the
                    // parsed spec; `complete_motion` multiplies it
                    // by the recovered pre-entry `count` itself
                    // (folding both here double-counted: `2gsaw`
                    // wrapped four words).
                    let _ = count;
                    let digits = self.count.take().map(|n| n.to_string()).unwrap_or_default();
                    match parse_motion(&format!("{digits}{c}")) {
                        Some(parsed) => {
                            // Keep `pending_surround` set: the
                            // surround branch in `complete_motion`
                            // recovers its count from it (#211).
                            // Clearing it here made `gsa{motion}`
                            // a silent no-op.
                            self.complete_motion(parsed);
                        }
                        None => {
                            self.pending_surround = None;
                            self.cancel_pending_counts();
                        }
                    }
                }
                _ => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
            },
            SurroundPending::Char(job) => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('t') => {
                    self.pending_surround = Some(SurroundPending::Tag {
                        job,
                        buf: String::new(),
                    });
                }
                Key::Char(c) => self.finish_surround_char(job, c),
                _ => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
            },
            SurroundPending::Tag { job, mut buf } => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('>') | Key::Enter => {
                    self.pending_surround = None;
                    self.finish_surround_tag(job, &buf);
                }
                Key::Backspace => {
                    buf.pop();
                    self.pending_surround = Some(SurroundPending::Tag { job, buf });
                }
                Key::Char(c) => {
                    buf.push(c);
                    self.pending_surround = Some(SurroundPending::Tag { job, buf });
                }
                _ => {}
            },
            SurroundPending::VisualChar => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('t') => {
                    self.pending_surround = Some(SurroundPending::VisualTag { buf: String::new() });
                }
                Key::Char(c) => {
                    self.pending_surround = None;
                    self.wrap_visual_selection(&SurroundTarget::Single(c));
                }
                _ => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
            },
            SurroundPending::VisualTag { mut buf } => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('>') | Key::Enter => {
                    self.pending_surround = None;
                    if plugins::valid_tag_input(&buf) {
                        self.wrap_visual_selection(&SurroundTarget::Tag(buf));
                    } else {
                        self.effects
                            .push(VimEffect::Message(format!("Invalid tag name: {buf}")));
                    }
                }
                Key::Backspace => {
                    buf.pop();
                    self.pending_surround = Some(SurroundPending::VisualTag { buf });
                }
                Key::Char(c) => {
                    buf.push(c);
                    self.pending_surround = Some(SurroundPending::VisualTag { buf });
                }
                _ => {}
            },
            SurroundPending::DeleteChar => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char(c) => {
                    self.pending_surround = None;
                    self.execute_surround_delete(c);
                }
                _ => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
            },
            SurroundPending::ChangeOld => match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
                Key::Char('t') => {
                    // Old target is a tag (`cstspan>`): collect its
                    // name, then `finish_surround_tag` re-enters the
                    // change path with the new target.
                    self.pending_surround = Some(SurroundPending::Tag {
                        job: SurroundJob::ChangeNew { old: 't' },
                        buf: String::new(),
                    });
                }
                Key::Char(c) => {
                    self.pending_surround =
                        Some(SurroundPending::Char(SurroundJob::ChangeNew { old: c }));
                }
                _ => {
                    self.pending_surround = None;
                    self.cancel_pending_counts();
                }
            },
        }
    }

    fn surround_target_for_char(c: char) -> SurroundTarget {
        if c == 't' {
            SurroundTarget::Tag(String::new())
        } else {
            SurroundTarget::Single(c)
        }
    }

    fn finish_surround_char(&mut self, job: SurroundJob, c: char) {
        self.pending_surround = None;
        match job {
            SurroundJob::WrapRange { start, end, dot } => {
                let dot_body = dot.map(|base| format!("{base}{c}"));
                match plugins::wrap_range(&self.text, start, end, &SurroundTarget::Single(c)) {
                    Some(new_text) => {
                        self.apply_surround_text(new_text, dot_body);
                        // Park on the first surrounded character,
                        // like the typed `ys` operator path
                        // (`surround::add_surround`).
                        let open_len = plugins::target_delimiters(&SurroundTarget::Single(c))
                            .map(|(open, _, pad)| {
                                open.chars().count() + usize::from(pad && end > start)
                            })
                            .unwrap_or(0);
                        self.cursor = start + open_len;
                        self.clamp_cursor();
                        self.sync_goal();
                    }
                    None => {
                        self.effects
                            .push(VimEffect::Message(format!("Invalid surround target: {c}")));
                    }
                }
            }
            SurroundJob::ChangeNew { old } => {
                let dot_body = format!("cs{old}{c}");
                self.execute_surround_change(old, &SurroundTarget::Single(c), Some(dot_body));
            }
        }
    }

    fn finish_surround_tag(&mut self, job: SurroundJob, name: &str) {
        // The collected input may carry attributes (`span
        // class="x"`, #630); only its first word is the tag name.
        let Some((_, full)) = plugins::tag_input_parts(name) else {
            self.effects
                .push(VimEffect::Message(format!("Invalid tag name: {name}")));
            return;
        };
        let target = SurroundTarget::Tag(full.to_string());
        match job {
            SurroundJob::WrapRange { start, end, dot } => {
                let dot_body = dot.map(|base| format!("{base}t{full}>"));
                match plugins::wrap_range(&self.text, start, end, &target) {
                    Some(new_text) => {
                        self.apply_surround_text(new_text, dot_body);
                        self.cursor = start;
                        self.clamp_cursor();
                        self.sync_goal();
                    }
                    None => {
                        self.effects.push(VimEffect::Message("Invalid tag".into()));
                    }
                }
            }
            SurroundJob::ChangeNew { old } => {
                let dot_body = format!("cs{old}t{full}>");
                self.execute_surround_change(old, &target, Some(dot_body));
            }
        }
    }

    /// Cursor mapping for the `<Plug>` surround path
    /// (`plugins::delete_surrounding`/`change_surrounding`): the
    /// cursor tracks its character into the new text (through the
    /// stripped padding and replaced delimiters), mirroring
    /// `surround::delete_surround`/`change_surround` on the typed
    /// operator path — one cursor convention for `ds`/`gsd` alike.
    /// Must be called before the new text is applied.
    fn plug_surround_cursor(
        &self,
        pair: &plugins::Surrounding,
        new_open_len: usize,
        new_close_len: usize,
        new_pad: bool,
    ) -> usize {
        let chars = to_chars(&self.text);
        let cursor = self.cursor;
        if cursor <= pair.open_start {
            return cursor;
        }
        let inner = &chars[pair.inner_start..pair.inner_end];
        let lead = usize::from(pair.pad && inner.first() == Some(&' '));
        let trail = usize::from(pair.pad && inner.len() > lead && inner.last() == Some(&' '));
        let stripped_len = inner.len() - lead - trail;
        let pad_space = usize::from(new_pad && stripped_len > 0);
        let new_inner_start = pair.open_start + new_open_len + pad_space;
        let new_inner_end = new_inner_start + stripped_len;
        let new_close_end = new_inner_end + new_close_len + pad_space;
        if cursor < pair.inner_start {
            new_inner_start
        } else if cursor < pair.inner_end {
            new_inner_start + (cursor - pair.inner_start).saturating_sub(lead)
        } else if cursor < pair.close_end {
            new_inner_end
        } else {
            new_close_end + (cursor - pair.close_end)
        }
    }

    fn execute_surround_delete(&mut self, c: char) {
        let target = Self::surround_target_for_char(c);
        let Some(pair) = plugins::find_surrounding(&self.text, self.cursor, &target) else {
            self.effects
                .push(VimEffect::Message(format!("No surrounding {c}")));
            return;
        };
        let dot_body = format!("ds{c}");
        match plugins::delete_surrounding(&self.text, self.cursor, &target) {
            Some(new_text) => {
                let new_cursor = self.plug_surround_cursor(&pair, 0, 0, false);
                self.apply_surround_text(new_text, Some(dot_body));
                self.cursor = new_cursor;
                self.clamp_cursor();
                self.sync_goal();
            }
            None => {
                self.effects
                    .push(VimEffect::Message(format!("No surrounding {c}")));
            }
        }
    }

    fn execute_surround_change(
        &mut self,
        old: char,
        new_target: &SurroundTarget,
        dot_body: Option<String>,
    ) {
        let old_target = Self::surround_target_for_char(old);
        let Some(pair) = plugins::find_surrounding(&self.text, self.cursor, &old_target) else {
            self.effects
                .push(VimEffect::Message(format!("No surrounding {old}")));
            return;
        };
        match plugins::change_surrounding(&self.text, self.cursor, &old_target, new_target) {
            Some(new_text) => {
                let (open_len, close_len, pad) = plugins::target_delimiters(new_target)
                    .map_or((0, 0, false), |(o, c, p)| {
                        (o.chars().count(), c.chars().count(), p)
                    });
                let new_cursor = self.plug_surround_cursor(&pair, open_len, close_len, pad);
                self.apply_surround_text(new_text, dot_body);
                self.cursor = new_cursor;
                self.clamp_cursor();
                self.sync_goal();
            }
            None => {
                self.effects
                    .push(VimEffect::Message(format!("No surrounding {old}")));
            }
        }
    }

    fn wrap_visual_selection(&mut self, target: &SurroundTarget) {
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        self.note_last_visual(&v);
        let start = sel.ranges[0].start;
        let mut new_text = self.text.clone();
        let mut ok = true;
        if sel.is_block() {
            for seg in sel.ranges.iter().rev() {
                match plugins::wrap_range(&new_text, seg.start, seg.end, target) {
                    Some(t) => new_text = t,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        } else {
            match plugins::wrap_range(&new_text, sel.ranges[0].start, sel.ranges[0].end, target) {
                Some(t) => new_text = t,
                None => ok = false,
            }
        }
        if !ok {
            self.effects
                .push(VimEffect::Message("Invalid surround target".into()));
            return;
        }
        self.apply_surround_text(new_text, None);
        self.cursor = start;
        self.visual = None;
        self.mode = crate::Mode::Normal;
        self.clamp_cursor();
        self.sync_goal();
    }

    fn apply_surround_text(&mut self, new_text: String, dot_body: Option<String>) {
        if new_text != self.text {
            self.push_undo();
            self.assign_text(new_text);
            self.bump_text_version();
            self.modified = true;
            if let Some(body) = dot_body {
                self.last_change = Some(DotChange {
                    prefix: String::new(),
                    count: None,
                    body,
                    insert: String::new(),
                    enter_insert: false,
                });
            }
        }
        self.count = None;
    }

    // -- display-line motions (gj/gk) -------------------------------------

    fn do_display_motion(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        if !self.options.wrap || self.wrap_width == 0 {
            let spec = MotionSpec {
                motion: if down { Motion::Down } else { Motion::Up },
                count: NonZeroUsize::new(count),
            };
            self.complete_motion(spec);
            return;
        }
        let target = self.display_motion_offset(down, count);
        if let Some(PluginOp::Comment { op_count }) = self.pending_plugin_op.take() {
            let range = self.range_between_display(target);
            let body = format!("gc{}", if down { "gj" } else { "gk" });
            self.execute_commentary(range, body, op_count);
            return;
        }
        if matches!(self.pending_surround, Some(SurroundPending::Motion { .. })) {
            // Recover the count typed before the Plug entry for
            // the dot body (#211): replays as `gsa{total}gj{target}`
            // (the `gsa` prefix re-enters this same Plug path).
            let pre_count = match self.pending_surround.take() {
                Some(SurroundPending::Motion { count }) => count,
                _ => None,
            };
            let total = multiply_counts(pre_count, Some(count)).unwrap_or(1);
            let digits = if total > 1 {
                total.to_string()
            } else {
                String::new()
            };
            let range = self.range_between_display(target);
            self.pending_surround = Some(SurroundPending::Char(SurroundJob::WrapRange {
                start: range.start,
                end: range.end,
                dot: Some(format!("gsa{}{}", digits, if down { "gj" } else { "gk" })),
            }));
            return;
        }
        if let Some(op_ctx) = self.pending_operator.take() {
            let range = self.range_between_display(target);
            let body = format!("{}{}", op_ctx.op.keys(), if down { "gj" } else { "gk" });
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
        self.cursor = target;
        // Blockwise `$` (#626): `gj`/`gk` move straight up/down, so
        // the `$`-to-end-of-line stretch survives them (Vim keeps it
        // until a motion that does not move straight up or down).
        // The shipped ideavimrc maps visual `j`/`k` to `gj`/`gk`, so
        // clearing `to_eol` here collapsed `$` blocks to a rectangle.
        self.clamp_cursor();
        self.sync_goal();
    }

    fn display_segments(&self, chars: &[char]) -> Vec<(usize, usize)> {
        let width = self.wrap_width.max(1);
        let mut segs = Vec::new();
        for &(ls, le) in &line_ranges(chars) {
            if le - ls <= width {
                segs.push((ls, le));
            } else {
                let mut s = ls;
                while s < le {
                    let e = (s + width).min(le);
                    segs.push((s, e));
                    s = e;
                }
            }
        }
        if segs.is_empty() {
            segs.push((0, 0));
        }
        segs
    }

    fn display_motion_offset(&self, down: bool, count: usize) -> usize {
        let chars = to_chars(&self.text);
        let cursor = self.cursor.min(chars.len());
        let segs = self.display_segments(&chars);
        let idx = segs
            .iter()
            .position(|&(s, e)| cursor >= s && cursor < e)
            .or_else(|| segs.iter().rposition(|&(s, e)| cursor >= s && cursor <= e))
            .unwrap_or(segs.len() - 1);
        let (seg_start, _) = segs[idx];
        let col = cursor - seg_start;
        let target_idx = if down {
            idx.saturating_add(count).min(segs.len() - 1)
        } else {
            idx.saturating_sub(count)
        };
        let (ts, te) = segs[target_idx];
        if te > ts {
            (ts + col).min(te - 1)
        } else {
            ts
        }
    }

    fn range_between_display(&self, target: usize) -> OpRange {
        let cursor = clamp_normal_cursor_str(&self.text, self.cursor);
        let target = clamp_normal_cursor_str(&self.text, target);
        let (cursor_line, target_line) = (
            line_of_char(&self.text, cursor),
            line_of_char(&self.text, target),
        );
        if cursor_line == target_line {
            let (lo, hi) = (cursor.min(target), cursor.max(target));
            OpRange {
                start: lo,
                end: hi + 1,
                kind: RangeKind::Charwise,
            }
        } else {
            let (first, last) = (cursor_line.min(target_line), cursor_line.max(target_line));
            OpRange {
                start: line_range_by_index_char(&self.text, first).0,
                end: line_range_by_index_char(&self.text, last).1,
                kind: RangeKind::Linewise,
            }
        }
    }

    // -- insert / replace ------------------------------------------------

    fn dispatch_insert(&mut self, key: Key) {
        // `<C-r>{reg}` (#518): the key after `<C-r>` names the register
        // literally (mappings bypassed, see `mapping_bypass`).
        if self.pending_insert_register {
            self.pending_insert_register = false;
            match key {
                Key::Char(c) => {
                    self.insert_register_text(c);
                    return;
                }
                Key::Esc | Key::Ctrl('c') => {
                    self.leave_insert();
                    return;
                }
                _ => return,
            }
        }
        match key {
            Key::Esc | Key::Ctrl('c') => self.leave_insert(),
            Key::Enter => {
                self.insert_newline(key);
            }
            Key::Backspace => self.insert_backspace(key),
            Key::Char(c) => self.insert_char(c, key),
            Key::Tab => self.insert_char('\t', key),
            Key::Alt(c) => self.do_move_line_key(c),
            // Vanilla Insert Ctrl kills (#352), recorded for
            // dot-repeat like Backspace. `<C-h>` is `<BS>` in every
            // terminal naming; the mapping layer still runs first,
            // so a mapped `<C-h>`/`<C-w>`/`<C-u>` never reaches here.
            Key::Ctrl('h') => self.insert_backspace(key),
            Key::Ctrl('w') => self.insert_delete_word_before(key),
            Key::Ctrl('u') => self.insert_delete_to_line_start(key),
            // `<C-t>`/`<C-d>` (#696): shift the current line's indent
            // by `shiftwidth`, like `>>`/`<<` on one line. Block
            // insert sessions keep the unconsumed fallthrough.
            Key::Ctrl('t')
                if !self
                    .insert_session
                    .as_ref()
                    .is_some_and(|s| s.block.is_some()) =>
            {
                self.insert_shift_line(true, key);
            }
            Key::Ctrl('d')
                if !self
                    .insert_session
                    .as_ref()
                    .is_some_and(|s| s.block.is_some()) =>
            {
                self.insert_shift_line(false, key);
            }
            // `<C-r>{reg}` (#518): insert a register's contents.
            Key::Ctrl('r') => {
                self.pending_insert_register = true;
            }
            // `<C-o>` (#518): run one Normal command, then resume
            // Insert (see `maybe_resume_insert_after_ctrl_o`). Block
            // insert sessions keep the #352 unconsumed behaviour.
            Key::Ctrl('o')
                if self.mode == crate::Mode::Insert
                    && !self
                        .insert_session
                        .as_ref()
                        .is_some_and(|s| s.block.is_some()) =>
            {
                self.insert_normal_once = true;
                self.ctrl_o_fresh = true;
                self.mode = crate::Mode::Normal;
            }
            Key::Ctrl(c) => {
                // Not core-inserted (completion keys the shell owns,
                // `<C-^>`, …): surface the key instead of silently
                // swallowing it (#352), so the shell can fall back.
                self.last_unconsumed_key = Some(key);
                self.effects.push(VimEffect::UnconsumedKey(Key::Ctrl(c)));
            }
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End => {
                self.insert_arrow_key(key);
            }
        }
    }

    /// `<BS>`/`<C-H>` in Insert/Replace: delete the char before the
    /// cursor (joining lines at column 0, like Vim). Inside a
    /// block-insert session it pops the last typed char instead of
    /// editing (the block text is applied on `<Esc>`); the dot
    /// record pops in step so a replay types the final text.
    fn insert_backspace(&mut self, key: Key) {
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
            // Delete the char before the cursor in place
            // (#326): byte span via the prev char boundary,
            // no whole-document Vec<char> rebuild.
            let end = byte_of_char(&self.text, self.cursor);
            let (prev_start, prev_len) = self.text[..end]
                .char_indices()
                .next_back()
                .map_or((0, 0), |(byte, ch)| (byte, ch.len_utf8()));
            // At the start of a line after a CRLF break the pair
            // deletes as one (#639, from #766) — deleting only '\n'
            // would strand the '\r' mid-line.
            let (start, delete_chars) = if prev_len == 1
                && self.text.as_bytes().get(prev_start) == Some(&b'\n')
                && prev_start >= 1
                && self.text.as_bytes().get(prev_start - 1) == Some(&b'\r')
            {
                (prev_start - 1, 2)
            } else {
                (prev_start, 1)
            };
            let mapped = self.mapped_marks_for_edit(self.cursor - delete_chars, delete_chars, 0);
            let old_newlines = newline_count_in(&self.text, start..end);
            self.text.drain(start..end);
            self.remap_fold_edit(start..end, 0, old_newlines);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            self.cursor -= delete_chars;
        }
        self.note_insert_key(key);
    }

    /// `<C-W>` in Insert/Replace (#352): delete the word before the
    /// cursor on the current line (never across the line start).
    /// Recorded for dot-repeat like Backspace, so replaying the
    /// change re-executes the word kill at the new cursor.
    /// Insert `<C-t>`/`<C-d>` (#696): shift the current line right
    /// (`>>` rules: `shiftwidth` spaces at line start, empty lines
    /// stay empty) or left (drop up to `shiftwidth` columns of
    /// leading blanks, a tab counting as a full step — mirroring
    /// `shift_lines_str`). The cursor rides with its character when
    /// it sits at or after the first non-blank; inside the indent
    /// it keeps its column clamped to the remaining indent.
    /// Recorded for dot-repeat like other insert edits; joining the
    /// insert session's undo snapshot needs no extra bookkeeping.
    fn insert_shift_line(&mut self, right: bool, key: Key) {
        let li = line_of_char(&self.text, self.cursor);
        let (ls, le) = line_range_by_index_char(&self.text, li);
        let sw = self.shiftwidth.max(1);
        let first_nb = first_nonblank_char(&self.text, (ls, le));
        if right {
            if ls == le {
                return;
            }
            let indent = " ".repeat(sw);
            let at = byte_of_char(&self.text, ls);
            let mapped = self.mapped_marks_for_edit(ls, 0, sw);
            self.text.insert_str(at, &indent);
            self.remap_fold_edit(at..at, indent.len(), 0);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            if self.cursor >= first_nb {
                self.cursor += sw;
            }
            self.note_insert_key(key);
        } else {
            let mut cols = 0usize;
            let mut remove_end = ls;
            while remove_end < le && cols < sw {
                match char_at(&self.text, remove_end) {
                    Some(' ') => {
                        cols += 1;
                        remove_end += 1;
                    }
                    Some('\t') => {
                        cols += sw;
                        remove_end += 1;
                    }
                    _ => break,
                }
            }
            if remove_end == ls {
                return;
            }
            let removed = remove_end - ls;
            let mapped = self.mapped_marks_for_edit(ls, removed, 0);
            let bs = byte_of_char(&self.text, ls);
            let be = byte_of_char(&self.text, remove_end);
            let old_newlines = newline_count_in(&self.text, bs..be);
            self.text.drain(bs..be);
            self.remap_fold_edit(bs..be, 0, old_newlines);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            if self.cursor >= first_nb {
                self.cursor -= removed;
            } else {
                let remaining = (first_nb - ls).saturating_sub(removed);
                self.cursor = ls + (self.cursor - ls).min(remaining);
            }
            self.note_insert_key(key);
        }
    }

    fn insert_delete_word_before(&mut self, key: Key) {
        if self
            .insert_session
            .as_ref()
            .is_some_and(|s| s.block.is_some())
        {
            if let Some(session) = &mut self.insert_session {
                if let Some(b) = &mut session.block {
                    let start = word_before_start(&b.typed, b.typed.chars().count());
                    let byte = byte_of_char(&b.typed, start);
                    b.typed.truncate(byte);
                }
            }
            self.note_insert_key(key);
            return;
        }
        let start = word_before_start(&self.text, self.cursor);
        if start < self.cursor {
            let end = byte_of_char(&self.text, self.cursor);
            let begin = byte_of_char(&self.text, start);
            let mapped = self.mapped_marks_for_edit(start, self.cursor - start, 0);
            let old_newlines = newline_count_in(&self.text, begin..end);
            self.text.drain(begin..end);
            self.remap_fold_edit(begin..end, 0, old_newlines);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            self.cursor = start;
        }
        self.note_insert_key(key);
    }

    /// `<C-U>` in Insert/Replace (#352): delete from the line start
    /// to the cursor. Recorded for dot-repeat like Backspace.
    fn insert_delete_to_line_start(&mut self, key: Key) {
        if self
            .insert_session
            .as_ref()
            .is_some_and(|s| s.block.is_some())
        {
            if let Some(session) = &mut self.insert_session {
                if let Some(b) = &mut session.block {
                    // Drop the current typed line (after the last
                    // newline the block session accumulated).
                    let keep = b.typed.rfind('\n').map_or(0, |i| i + 1);
                    b.typed.truncate(keep);
                }
            }
            self.note_insert_key(key);
            return;
        }
        let start = line_start_char(&self.text, self.cursor);
        if start < self.cursor {
            let end = byte_of_char(&self.text, self.cursor);
            let begin = byte_of_char(&self.text, start);
            let mapped = self.mapped_marks_for_edit(start, self.cursor - start, 0);
            let old_newlines = newline_count_in(&self.text, begin..end);
            self.text.drain(begin..end);
            self.remap_fold_edit(begin..end, 0, old_newlines);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            self.cursor = start;
        }
        self.note_insert_key(key);
    }

    /// `<C-r>{reg}` in Insert (#518): insert the named register's
    /// contents at the cursor. Linewise contents gain their trailing
    /// newline (Vim inserts the stored lines verbatim); blockwise
    /// rows insert verbatim separated by newlines. Unknown register
    /// names and empty registers insert nothing. The inserted text
    /// flows through `insert_char`, so block-insert sessions collect
    /// it and dot-repeat replays the inserted text.
    fn insert_register_text(&mut self, name: char) {
        let Some(reg) = RegisterName::from_char(name) else {
            return;
        };
        let Some(content) = self.registers.get(reg) else {
            return;
        };
        let mut text = content.text.clone();
        if content.kind == crate::register::RegisterKind::Linewise
            && !text.is_empty()
            && !text.ends_with('\n')
        {
            text.push('\n');
        }
        for ch in text.chars() {
            self.insert_char(ch, Key::Char(ch));
        }
    }

    /// Arrow/Home/End cursor movement in Insert/Replace: moves the
    /// cursor without leaving the mode or touching the text.
    /// Left/Right cross line boundaries (through the newline char);
    /// Up/Down keep the cursor column, like the Normal motions.
    /// Ignored inside a block-insert session, whose typed text is
    /// still being collected.
    fn insert_arrow_key(&mut self, key: Key) {
        if self
            .insert_session
            .as_ref()
            .is_some_and(|s| s.block.is_some())
        {
            return;
        }
        self.cursor = match key {
            // Arrow keys step over a CRLF pair as one break (#639,
            // from #766): there is no insert position between '\r'
            // and '\n' to land on (landing there splits the pair
            // when typing).
            Key::Left => {
                if self.cursor >= 2
                    && char_at(&self.text, self.cursor - 1) == Some('\n')
                    && char_at(&self.text, self.cursor - 2) == Some('\r')
                {
                    self.cursor - 2
                } else {
                    self.cursor.saturating_sub(1)
                }
            }
            Key::Right => {
                if char_at(&self.text, self.cursor) == Some('\r')
                    && char_at(&self.text, self.cursor + 1) == Some('\n')
                {
                    (self.cursor + 2).min(char_len(&self.text))
                } else {
                    (self.cursor + 1).min(char_len(&self.text))
                }
            }
            Key::Home => line_start_char(&self.text, self.cursor),
            Key::End => line_end_char_content(&self.text, self.cursor),
            Key::Up | Key::Down => {
                let line = line_of_char(&self.text, self.cursor);
                let col = col_of_char(&self.text, self.cursor);
                let target = if key == Key::Up {
                    line.saturating_sub(1)
                } else {
                    line + 1
                };
                // Clamped to the last line by the helper, as the old
                // `(line + 1).min(ranges.len() - 1)` clamp did.
                let (ls, le) = line_range_by_index_char(&self.text, target);
                ls + col.min(le - ls)
            }
            _ => self.cursor,
        };
        self.sync_goal();
        self.note_insert_key(key);
    }

    /// Insert-mode `<CR>` (issue #595): split the line at the
    /// cursor and indent the new line like the editor's Enter —
    /// `suggest_indent` at the cursor (an opener before the cursor
    /// gains a level, a closer-first remainder dedents, otherwise
    /// the line's indent is copied). Block-insert sessions,
    /// Replace mode, and buffers with no detected language keep
    /// the legacy plain `'\n'` insert exactly (Replace overwrites
    /// the char at the cursor with the break, block sessions
    /// accumulate the typed text). The break takes the current
    /// line's terminator style on the smart path (CRLF lines open
    /// a CRLF line, as `o`/`O` do, #639); the legacy path inserts
    /// a bare `'\n'` on LF lines and a `"\r\n"` pair on CRLF lines
    /// (#639, from #766), never a lone `'\n'` into a CRLF file.
    fn insert_newline(&mut self, key: Key) {
        let is_block = self
            .insert_session
            .as_ref()
            .map(|s| s.block.is_some())
            .unwrap_or(false);
        if is_block || self.mode != crate::Mode::Insert {
            self.insert_char('\n', key);
            return;
        }
        let byte = byte_of_char(&self.text, self.cursor);
        let Some(indent) = self.suggested_newline_indent(byte) else {
            // No detected language: plain break with no indent, but
            // a CRLF line still opens a CRLF line (#639, from #766)
            // — the key is noted once, so dot-repeat re-derives the
            // terminator at the new cursor.
            let le = line_end_char(&self.text, self.cursor);
            if line_end_char_content(&self.text, self.cursor) < le {
                let at = byte_of_char(&self.text, self.cursor);
                let mapped = self.mapped_marks_for_edit(self.cursor, 0, 2);
                self.text.insert_str(at, "\r\n");
                self.remap_fold_edit(at..at, 2, 0);
                self.bump_text_version();
                self.install_marks_for_edit(mapped);
                self.cursor += 2;
                self.note_insert_key(key);
            } else {
                self.insert_char('\n', key);
            }
            return;
        };
        let le = line_end_char(&self.text, self.cursor);
        let term: &str = if line_end_char_content(&self.text, self.cursor) < le {
            "\r\n"
        } else {
            "\n"
        };
        let new_len = term.chars().count() + indent.chars().count();
        let at = byte_of_char(&self.text, self.cursor);
        let mapped = self.mapped_marks_for_edit(self.cursor, 0, new_len);
        self.text.insert_str(at, term);
        self.text.insert_str(at + term.len(), &indent);
        self.remap_fold_edit(at..at, term.len() + indent.len(), 0);
        self.bump_text_version();
        self.install_marks_for_edit(mapped);
        self.cursor += new_len;
        self.note_insert_key(key);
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
            // Overwrite the char at the cursor in place (#326).
            let byte = byte_of_char(&self.text, self.cursor);
            let mapped =
                self.mapped_marks_for_edit(self.cursor, usize::from(byte < self.text.len()), 1);
            if byte < self.text.len() {
                let old_len = self.text[byte..]
                    .chars()
                    .next()
                    .map_or(0, |old| old.len_utf8());
                let old_newlines = newline_count_in(&self.text, byte..byte + old_len);
                self.text.drain(byte..byte + old_len);
                self.text.insert(byte, c);
                self.remap_fold_edit(byte..byte + old_len, c.len_utf8(), old_newlines);
            } else {
                self.text.push(c);
                self.remap_fold_edit(byte..byte, c.len_utf8(), 0);
            }
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            self.cursor += 1;
            self.note_insert_key(key);
            return;
        }
        // Insert in place (#326): byte offset of the char cursor,
        // String::insert memmoves the tail — no Vec<char> rebuild.
        let at = byte_of_char(&self.text, self.cursor);
        let mapped = self.mapped_marks_for_edit(self.cursor, 0, 1);
        self.text.insert(at, c);
        self.remap_fold_edit(at..at, c.len_utf8(), 0);
        self.bump_text_version();
        self.install_marks_for_edit(mapped);
        self.cursor += 1;
        self.note_insert_key(key);
    }

    fn note_insert_key(&mut self, key: Key) {
        if let Some(session) = &mut self.insert_session {
            if let Some(d) = &mut session.dot {
                // Escape a literal `<`: dot-repeat reparses the
                // recorded notation, where a bare `<` would start
                // an angle-bracket key name (`<Esc>`, `<CR>`, …)
                // instead of the typed character.
                let notation = key.notation();
                if notation == "<" {
                    d.insert.push_str("<lt>");
                } else {
                    d.insert.push_str(&notation);
                }
            }
        }
    }

    fn leave_insert(&mut self) {
        // `gi` returns here (issue #627): remember where typing
        // ended, before the normal-mode cursor clamp below.
        self.last_insert_pos = Some(self.cursor);
        let Some(mut session) = self.insert_session.take() else {
            self.mode = crate::Mode::Normal;
            return;
        };
        let was_replace = self.mode == crate::Mode::Replace;
        if let Some(block) = &session.block {
            // The `.` register holds what was typed (probed in Vim:
            // a block insert of `xx` leaves `xx` in `".`).
            let typed = block.typed.clone();
            self.registers.set_insert_text(typed);
            self.apply_block_insert(block);
            // Length differs ⇒ changed without a full compare; the
            // snapshot moves into the undo stack instead of cloning
            // the whole text a second time (#375).
            let changed = self.text.len() != session.undo_snapshot.0.len()
                || self.text != session.undo_snapshot.0;
            if changed {
                self.record_change(session.undo_snapshot.1);
                self.push_undo_snapshot_taken(session.undo_snapshot);
                self.modified = true;
            }
            self.mode = crate::Mode::Normal;
            self.cursor = clamp_normal_cursor_str(&self.text, self.cursor);
            self.sync_goal();
            return;
        }
        // The `.` register holds the typed segment once, captured
        // before count-repetition expansion below (probed in Vim:
        // `2ihello<Esc>` leaves `hello` in `".`, and an empty insert
        // clears it). Replace mode stores the overwriting text the
        // same way.
        {
            let seg_start = session.insert_start.min(self.cursor);
            let segment = if self.cursor > seg_start {
                slice_char_range(&self.text, seg_start..self.cursor)
            } else {
                String::new()
            };
            self.registers.set_insert_text(segment);
        }
        // Count repetition (`3i...<Esc>`): repeat the typed segment.
        if session.repeat > 1 && !was_replace {
            let start = session.insert_start.min(self.cursor);
            if self.cursor > start {
                let segment = slice_char_range(&self.text, start..self.cursor);
                // Cap the repeated copies by total bytes: the count
                // saturates at parse time, so an absurd count must
                // not become an absurd (panicking) allocation.
                const MAX_REPEAT_BYTES: usize = 4 * 1024 * 1024;
                let copies = (session.repeat - 1).min(MAX_REPEAT_BYTES / segment.len().max(1));
                let extra = segment.repeat(copies);
                let extra_len = char_len(&extra);
                let at = byte_of_char(&self.text, self.cursor);
                let mapped = self.mapped_marks_for_edit(self.cursor, 0, extra_len);
                self.text.insert_str(at, &extra);
                self.install_marks_for_edit(mapped);
                if !extra.is_empty() {
                    self.remap_fold_edit(at..at, extra.len(), 0);
                    self.bump_text_version();
                }
                self.cursor += extra_len;
            }
        }
        // Length differs ⇒ changed without a full compare (#375);
        // equal-length edits (Replace overwrites) still compare.
        let changed = self.text.len() != session.undo_snapshot.0.len()
            || self.text != session.undo_snapshot.0;
        if changed {
            self.record_change(session.undo_snapshot.1);
            // Move (not clone) the session snapshot into the undo
            // stack: it is the only copy the level needs (#375).
            self.push_undo_snapshot_taken(session.undo_snapshot);
            self.modified = true;
        }
        if let Some(mut dot) = session.dot.take() {
            dot.enter_insert = true;
            self.last_change = Some(dot);
        }
        self.mode = crate::Mode::Normal;
        // Vim steps the cursor back one char on leaving Insert.
        let ls = line_start_char(&self.text, self.cursor);
        if self.cursor > ls {
            self.cursor -= 1;
        }
        self.cursor = clamp_normal_cursor_str(&self.text, self.cursor);
        self.sync_goal();
    }

    fn apply_block_insert(&mut self, block: &BlockInsert) {
        // Byte-spliced (#375): one `insert_str` per affected line
        // (plus one padding insert for short lines) instead of a
        // whole-document `Vec<char>` rebuilt with a `Vec::insert`
        // memmove per typed char.
        for &li in block.lines.iter().rev() {
            if li > line_of_char(&self.text, char_len(&self.text)) {
                continue;
            }
            let (ls, le_raw) = line_range_by_index_char(&self.text, li);
            // Content end: block inserts pad/insert before a CRLF
            // `'\r'`, never after it (issue #639).
            let le = line_end_char_content(&self.text, ls).min(le_raw);
            let mut at = (ls + block.column).min(le);
            if block.column > le - ls {
                // Pad short lines with spaces up to the block column.
                let pad = " ".repeat(block.column - (le - ls));
                let mapped = self.mapped_marks_for_edit(le, 0, char_len(&pad));
                let at_byte = byte_of_char(&self.text, le);
                self.text.insert_str(at_byte, &pad);
                self.remap_fold_edit(at_byte..at_byte, pad.len(), 0);
                self.bump_text_version();
                self.install_marks_for_edit(mapped);
                at = ls + block.column;
            }
            let mapped = self.mapped_marks_for_edit(at, 0, char_len(&block.typed));
            let at_byte = byte_of_char(&self.text, at);
            self.text.insert_str(at_byte, &block.typed);
            self.remap_fold_edit(at_byte..at_byte, block.typed.len(), 0);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
        }
    }

    fn start_insert_session(&mut self, dot: Option<DotChange>, insert_start: usize, repeat: usize) {
        let snapshot = (self.text.clone(), self.cursor, self.undo_seq);
        self.start_insert_session_with(dot, insert_start, repeat, snapshot);
    }

    /// Like [`Self::start_insert_session`] but with a caller-supplied
    /// pre-edit snapshot, so `c`-operator entry does not clone the
    /// (post-delete) text only to overwrite it with the pre-change
    /// snapshot it already holds (#375).
    fn start_insert_session_with(
        &mut self,
        dot: Option<DotChange>,
        insert_start: usize,
        repeat: usize,
        undo_snapshot: UndoSnapshot,
    ) {
        self.insert_session = Some(InsertSession {
            dot,
            undo_snapshot,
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
        // Pending `m` mark-set name.
        if self.pending_set_mark {
            self.pending_set_mark = false;
            if let Key::Char(c) = key {
                if c.is_ascii_alphanumeric() {
                    let pos = self.cursor_mark_pos();
                    self.motion_ctx.marks.insert(c, pos);
                }
            }
            self.count = None;
            return;
        }
        // Pending mark jump name (`'a` / `` `a ``).
        if let Some(pm) = self.pending_mark.take() {
            match key {
                Key::Char(c) if crate::ex::is_mark_name(c) => {
                    let motion = if pm.exact {
                        Motion::MarkToExact(c)
                    } else {
                        Motion::MarkToLine(c)
                    };
                    let spec = MotionSpec {
                        motion,
                        count: pm.motion_count.and_then(NonZeroUsize::new),
                    };
                    self.pending_operator = pm.op;
                    self.complete_motion(spec);
                }
                _ => self.cancel_pending(),
            }
            return;
        }
        // Pending bracket motion second character (`[[` etc., #523).
        if let Some(open) = self.pending_bracket.take() {
            self.complete_bracket_motion(open, key);
            return;
        }
        // Pending find target char.
        if let Some(find) = self.pending_find.take() {
            match key {
                Key::Char(c) => {
                    // Easymotion-f plug jump (#473): offer labels
                    // instead of landing on the first match when
                    // labels are active.
                    if find.easymotion
                        && matches!(find.kind, FindOf::ToNext)
                        && self.easymotion_labels_active(true)
                    {
                        let target = c.to_string();
                        self.begin_easymotion_inner(
                            EasymotionKind::OneChar,
                            &target,
                            find.op,
                            format!("f{target}"),
                        );
                    } else {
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
                        self.pending_operator = find.op;
                        self.complete_motion(spec);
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
            }
            .filter(|_| self.options.surround);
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
        // Pending replace char. This must stay ahead of the
        // operator-pending dispatch and the plain `<CR>` motion
        // arm below (#724/#785): while awaiting the replacement
        // char, `<CR>` is data (`r<CR>`), not a motion.
        if self.pending_replace {
            self.pending_replace = false;
            match key {
                Key::Char(c) => self.do_replace_char(c),
                // `r<CR>` replaces with a newline (#726).
                Key::Enter => self.do_replace_enter(),
                _ => {}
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
            Key::Ctrl('w') => {
                self.pending_ctrl_w = true;
                return;
            }
            Key::Ctrl('^') => {
                self.effects
                    .push(VimEffect::Command("buffer.alternate".into()));
                return;
            }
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
            Key::Ctrl('a') => self.do_add_subtract(1),
            Key::Ctrl('x') => self.do_add_subtract(-1),
            Key::Ctrl('o') => self.do_jump_list(-1),
            Key::Ctrl('i') | Key::Tab => self.do_jump_list(1),
            Key::Ctrl('d') => self.do_page(true),
            Key::Ctrl('u') => self.do_page(false),
            Key::Ctrl('f') => self.do_page_full(true),
            Key::Ctrl('b') => self.do_page_full(false),
            Key::Ctrl('e') => self.do_scroll_viewport(true),
            Key::Ctrl('y') => self.do_scroll_viewport(false),
            Key::Enter => {
                // `<CR>` is `+` (Vim `motion.txt`): first non-blank
                // of the next line, linewise for operators (#724).
                let spec = MotionSpec {
                    motion: Motion::NextLineFirstNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            Key::Char(c) => self.dispatch_normal_char(c),
            Key::Alt(c) => self.do_move_line_key(c),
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
        if self.sneak_enabled && (c == 's' || c == 'S') {
            self.pending_sneak = Some(PendingSneak {
                backward: c == 'S',
                buf: String::new(),
                op: None,
                motion_count: self.count.take(),
                easymotion: false,
            });
            return;
        }
        // Repeat keys off `last_sneak` alone (#460): it is only set
        // by a completed sneak/easymotion jump (and cleared when
        // sneak is disabled or a find motion runs), so non-sneak
        // users see no change.
        if (c == ';' || c == ',') && self.last_sneak.is_some() {
            let motion_count = self.count.take();
            self.do_sneak_repeat(c == ',', None, motion_count);
            return;
        }
        match c {
            '"' => {
                self.pending_register_name = true;
            }
            'm' => {
                self.pending_set_mark = true;
            }
            '\'' | '`' => {
                self.pending_mark = Some(PendingMark {
                    exact: c == '`',
                    op: None,
                    motion_count: self.count.take(),
                });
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
                    easymotion: false,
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
            'i' if self.pending_plugin_op.is_some() => {
                // `gc{textobj}`: i/a start a text object, not Insert.
                self.pending_textobj = Some((false, None, self.count.take()));
            }
            'a' if self.pending_plugin_op.is_some() => {
                self.pending_textobj = Some((true, None, self.count.take()));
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
            'U' => {
                self.count = None;
                self.do_undo_line();
            }
            '.' => self.do_dot(),
            'r' => {
                self.pending_replace = true;
            }
            'J' => self.do_join(false),
            ':' => {
                // A typed count becomes the range `.,.+count-1`
                // (Vim probed: `2:s/...` rewrites the cursor line
                // and the next one, `2:<CR>` goes to the next line).
                // Taking the count also stops it leaking into
                // whatever key follows the ex command.
                self.register_prefix = None;
                let prefilled = match self.count.take() {
                    Some(n) if n > 1 => format!(".,.+{}", n - 1),
                    _ => String::new(),
                };
                self.pending_ex = Some(prefilled);
            }
            '/' => self.begin_search(SearchDirection::Forward),
            '?' => self.begin_search(SearchDirection::Backward),
            'n' => self.do_search_repeat(false),
            'N' => self.do_search_repeat(true),
            '*' => self.do_word_search(true, SearchDirection::Forward),
            '#' => self.do_word_search(true, SearchDirection::Backward),
            'z' => {
                self.pending_z = true;
            }
            'Z' => {
                self.pending_zz = true;
            }
            '[' | ']' => {
                self.pending_bracket = Some(c);
            }
            '\r' => {
                // Literal CR stands for `<CR>`/`+` (see dispatch_normal).
                let spec = MotionSpec {
                    motion: Motion::NextLineFirstNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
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
    /// `z…` fold commands (#741, slice 5): apply the action to the
    /// fold snapshot immediately (so later keys in the same feed see
    /// the change), mirror `foldlevel`/`foldenable` into the option
    /// record, and emit [`VimEffect::Fold`] at the cursor line carrying
    /// the consumed count. The engine changes no text, cursor or
    /// viewport.
    fn do_z_fold(&mut self, action: FoldAction) {
        let count = self.count.take().and_then(NonZeroUsize::new);
        let line = line_of_char(&self.text, self.cursor);
        self.fold_state.apply_action(action, line, count);
        self.options.foldlevel = self.fold_state.foldlevel();
        self.options.foldenable = self.fold_state.enabled();
        self.sync_motion_fold_view();
        // Cursor invariant (§3.4): closing a fold under the cursor snaps
        // it to the fold's header line start.
        let snapped = self.snap_hidden_cursor_pos(self.cursor);
        if snapped != self.cursor {
            self.cursor = snapped;
            self.sync_goal();
        }
        self.effects.push(VimEffect::Fold {
            action,
            line,
            count,
        });
    }

    /// `zt`/`zz`/`zb` (#528): put the cursor line at the top /
    /// middle / bottom of the viewport. A count offsets from the
    /// named edge (`2zt` puts the cursor second from the top).
    fn do_z_scroll(&mut self, c: char) {
        let count = self.count.take().unwrap_or(1);
        let cursor_line = line_of_char(&self.text, self.cursor);
        let height = self.page_lines.max(1);
        let hidden = self.fold_state.hidden_lines();
        let top = if hidden.is_empty() {
            match c {
                't' => cursor_line.saturating_sub(count - 1),
                'z' => cursor_line.saturating_sub(height / 2),
                _ => (cursor_line + count).saturating_sub(height),
            }
        } else {
            let total = self.line_count_now();
            let last_visible = total
                .saturating_sub(hidden_total_lines(hidden))
                .saturating_sub(1);
            let cursor_idx =
                visible_line_index(hidden, normalize_visible_line(hidden, cursor_line));
            let top_idx = match c {
                't' => cursor_idx.saturating_sub(count - 1),
                'z' => cursor_idx.saturating_sub(height / 2),
                _ => cursor_idx.saturating_add(count).saturating_sub(height),
            }
            .min(last_visible);
            visible_line_at_index(hidden, top_idx, total)
        };
        self.set_viewport_top(top);
    }

    /// Keeps the cursor `scrolloff` lines from the viewport edges
    /// (#632): after a cursor motion, scrolls just enough so the
    /// configured context (`options.scrolloff`, shipped 4) stays
    /// visible above and below the cursor, clamped to the last
    /// full page so end-of-buffer motions (`G`) land with the last
    /// page filling the window. The effective context is capped
    /// at half the page height, where both edges' demands would
    /// otherwise conflict. `page_lines` always carries a value in
    /// this engine (default 10; the shell syncs it per frame), and
    /// with `scrolloff=0` this still keeps the cursor visible.
    /// `sidescrolloff` has no horizontal counterpart: the engine
    /// has no column-scroll state, so it stays reported-only.
    /// Explicit scroll commands (`zt`/`zz`/`zb`, `<C-e>`/`<C-y>`)
    /// do not run this; the shell frame sync may still overwrite
    /// `viewport_top` afterwards (see [`Self::set_viewport_top`]).
    fn adjust_viewport_for_cursor(&mut self) {
        let page = self.page_lines.max(1);
        let eff = self.options.scrolloff.min(page.saturating_sub(1) / 2);
        let cursor_line = line_of_char(&self.text, self.cursor);
        let hidden = self.fold_state.hidden_lines();
        if hidden.is_empty() {
            let max_top = self.line_count_now().saturating_sub(page);
            let mut top = self.viewport_top;
            if cursor_line < top.saturating_add(eff) {
                top = cursor_line.saturating_sub(eff);
            } else if cursor_line > top.saturating_add(page - 1).saturating_sub(eff) {
                top = cursor_line.saturating_add(eff).saturating_sub(page - 1);
            }
            let top = top.min(max_top);
            if top != self.viewport_top {
                self.set_viewport_top(top);
            }
            return;
        }
        let total = self.line_count_now();
        let total_visible = total.saturating_sub(hidden_total_lines(hidden));
        let max_top = total_visible.saturating_sub(page);
        let cursor_idx = visible_line_index(hidden, normalize_visible_line(hidden, cursor_line));
        let top_line = normalize_visible_line(hidden, self.viewport_top);
        let old_top_idx = visible_line_index(hidden, top_line);
        let mut top_idx = old_top_idx;
        if cursor_idx < top_idx.saturating_add(eff) {
            top_idx = cursor_idx.saturating_sub(eff);
        } else if cursor_idx > top_idx.saturating_add(page - 1).saturating_sub(eff) {
            top_idx = cursor_idx.saturating_add(eff).saturating_sub(page - 1);
        }
        let top_idx = top_idx.min(max_top);
        if top_idx != old_top_idx {
            let top = visible_line_at_index(hidden, top_idx, total);
            self.set_viewport_top(top);
        }
    }

    /// `<C-e>`/`<C-y>` (#632): scroll the viewport by `count` lines
    /// (1 by default), dragging the cursor — same column, goal
    /// preserved — only when the scroll would push it out of the
    /// window. The top clamps to the buffer's last line (down) or
    /// 0 (up). Unlike cursor motions this does not re-impose
    /// `scrolloff`: it is an explicit user scroll, like `zt`.
    fn do_scroll_viewport(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        let page = self.page_lines.max(1);
        let hidden = self.fold_state.hidden_lines();
        if hidden.is_empty() {
            let last_line = self.line_count_now().saturating_sub(1);
            let new_top = if down {
                self.viewport_top.saturating_add(count).min(last_line)
            } else {
                self.viewport_top.saturating_sub(count)
            };
            let cursor_line = line_of_char(&self.text, self.cursor);
            let bottom = new_top.saturating_add(page - 1).min(last_line);
            if cursor_line < new_top || cursor_line > bottom {
                let target_line = if down { new_top } else { bottom };
                let (ls, _) = line_range_by_index_char(&self.text, target_line);
                let ce = line_end_char_content(&self.text, ls);
                let col = col_of_char(&self.text, self.cursor);
                let goal = self.motion_ctx.goal_column;
                self.cursor = if ce > ls {
                    ls + col.min(ce - ls - 1)
                } else {
                    ls
                };
                self.motion_ctx.goal_column = goal;
            }
            self.set_viewport_top(new_top);
            return;
        }
        let total = self.line_count_now();
        let last_visible = total
            .saturating_sub(hidden_total_lines(hidden))
            .saturating_sub(1);
        let top_idx = visible_line_index(hidden, normalize_visible_line(hidden, self.viewport_top));
        let new_top_idx = if down {
            top_idx.saturating_add(count).min(last_visible)
        } else {
            top_idx.saturating_sub(count)
        };
        let cursor_line = line_of_char(&self.text, self.cursor);
        let cursor_idx = visible_line_index(hidden, normalize_visible_line(hidden, cursor_line));
        let bottom_idx = new_top_idx.saturating_add(page - 1).min(last_visible);
        if cursor_idx < new_top_idx || cursor_idx > bottom_idx {
            let target_idx = if down { new_top_idx } else { bottom_idx };
            let target_line = visible_line_at_index(hidden, target_idx, total);
            let (ls, _) = line_range_by_index_char(&self.text, target_line);
            let ce = line_end_char_content(&self.text, ls);
            let col = col_of_char(&self.text, self.cursor);
            let goal = self.motion_ctx.goal_column;
            self.cursor = if ce > ls {
                ls + col.min(ce - ls - 1)
            } else {
                ls
            };
            self.motion_ctx.goal_column = goal;
        }
        let new_top = visible_line_at_index(hidden, new_top_idx, total);
        self.set_viewport_top(new_top);
    }

    /// Completes a two-character bracket motion (`[[`, `[]`,
    /// `[{`, `]]`, `][`, `]}`) from the pending `[`/`]` char and
    /// the arriving key (#523). Counts already typed ride along
    /// via `parse_motion`'s count prefix; a pending operator is
    /// still in place for `complete_motion` to consume.
    fn complete_bracket_motion(&mut self, open: char, key: Key) {
        let Key::Char(c2) = key else {
            self.cancel_pending();
            return;
        };
        match parse_motion(&format!("{}{}{}", self.count_prefix(), open, c2)) {
            Some(spec) => self.complete_motion(spec),
            None => self.cancel_pending(),
        }
    }

    /// `gf`/`gF` (#531): emit [`VimEffect::OpenFile`] for the file
    /// name under the cursor, resolved against the current file's
    /// directory (else the workspace root). With no file name
    /// under the cursor, emit Vim's `E447` message instead of the
    /// old silent no-op. The shell opens the path and reports
    /// open failures itself.
    fn do_gf(&mut self) {
        self.count = None;
        match filename_at_cursor(&self.text, self.cursor) {
            Some(raw) => {
                let path = resolve_open_file_path(
                    &raw,
                    self.filename.as_deref(),
                    self.workspace_root.as_deref(),
                );
                self.effects.push(VimEffect::OpenFile { path, raw });
            }
            None => self.effects.push(VimEffect::Message(
                "E447: Can't find file under cursor".into(),
            )),
        }
    }

    /// `gx` (#740): open the URL or file under the cursor, like
    /// Vim/netrw. A `scheme://…` span at the cursor emits
    /// [`VimEffect::OpenUrl`]; otherwise a file-like name (one
    /// containing `.` or `/`, as in `Day1.java` or `src/Day1.java`)
    /// reuses [`VimEffect::OpenFile`] exactly like `gf`, resolved
    /// the same way. Anything else (a plain word, punctuation, an
    /// empty buffer) is a no-op message, never a silent swallow and
    /// never a bogus open. The shell performs the actual open.
    fn do_gx(&mut self) {
        self.count = None;
        if let Some(url) = url_at_cursor(&self.text, self.cursor) {
            self.effects.push(VimEffect::OpenUrl { url });
            return;
        }
        match filename_at_cursor(&self.text, self.cursor) {
            Some(raw) if looks_like_file_for_gx(&raw) => {
                let path = resolve_open_file_path(
                    &raw,
                    self.filename.as_deref(),
                    self.workspace_root.as_deref(),
                );
                self.effects.push(VimEffect::OpenFile { path, raw });
            }
            _ => self
                .effects
                .push(VimEffect::Message("No URL or file under cursor".into())),
        }
    }

    fn dispatch_g_normal(&mut self, key: Key) {
        self.pending_g = false;
        let Key::Char(c) = key else {
            self.cancel_pending();
            return;
        };
        // Operator `g~`/`gu`/`gU`/`gq`/`gw` when no operator is pending
        // (`gq`/`gw` format via `lsp.format`, #529/#621).
        if self.pending_operator.is_none() && matches!(c, '~' | 'u' | 'U' | 'q' | 'w') {
            let op = match c {
                '~' => Operator::ToggleCase,
                'u' => Operator::Lowercase,
                'q' | 'w' => Operator::Format,
                _ => Operator::Uppercase,
            };
            self.begin_operator(op);
            return;
        }
        // `gn`/`gN`: select the next/previous search match (#620).
        if matches!(c, 'n' | 'N') {
            self.do_gn(c == 'N');
            return;
        }
        match c {
            't' => {
                self.pending_operator = None;
                self.count = None;
                self.effects
                    .push(VimEffect::Command("buffer.nextTab".into()));
                return;
            }
            'T' => {
                self.pending_operator = None;
                self.count = None;
                self.effects
                    .push(VimEffect::Command("buffer.previousTab".into()));
                return;
            }
            'f' | 'F' if self.pending_operator.is_none() => {
                // `gf`/`gF`: open the file named under the cursor
                // (#531). Not an operator motion — with an operator
                // pending (`dgf`) this arm is skipped and the
                // fallthrough below cancels, as before.
                self.do_gf();
                return;
            }
            'x' if self.pending_operator.is_none() => {
                // `gx`: open the URL or file under the cursor
                // (#740). Not an operator motion — with an operator
                // pending (`dgx`) this arm is skipped and the
                // fallthrough below cancels, like `dgf`.
                self.do_gx();
                return;
            }
            'j' => {
                self.do_display_motion(true);
                return;
            }
            'k' => {
                self.do_display_motion(false);
                return;
            }
            'c' if self.options.commentary
                && self.pending_surround.is_none()
                && self.pending_operator.is_none() =>
            {
                self.pending_plugin_op = Some(PluginOp::Comment {
                    op_count: self.count.take(),
                });
                return;
            }
            's' if self.options.surround
                && self.pending_surround.is_none()
                && self.pending_operator.is_none() =>
            {
                self.pending_gs = true;
                return;
            }
            _ => {}
        }
        match c {
            'g' => {
                let spec = MotionSpec {
                    motion: Motion::FirstLine,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            '_' => {
                // `g_` (#755): last non-blank of the line, inclusive
                // for operators; a count moves count-1 lines down.
                let spec = MotionSpec {
                    motion: Motion::LastNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            ';' => {
                self.do_change_list(true);
            }
            ',' => {
                self.do_change_list(false);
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
            'h' => {
                // `gh`: charwise Select mode (no operator form).
                if self.pending_operator.is_none() {
                    self.enter_select(VisualKind::Char);
                } else {
                    self.cancel_pending();
                }
            }
            'H' => {
                // `gH`: linewise Select mode.
                if self.pending_operator.is_none() {
                    self.enter_select(VisualKind::Line);
                } else {
                    self.cancel_pending();
                }
            }
            'v' => {
                self.count = None;
                self.do_gv();
            }
            'i' => {
                // `gi`: Insert at the last insert position (#627).
                self.do_gi();
            }
            '*' => self.do_word_search(false, SearchDirection::Forward),
            '#' => self.do_word_search(false, SearchDirection::Backward),
            's' => {
                // Surround aliases `gsa`/`gsd`/`gsr` (#98), only
                // with no operator already pending; gated on the
                // `surround` option like every other surround entry
                // point (#351).
                if self.pending_operator.is_none() && self.options.surround {
                    self.pending_gs_surround = true;
                } else {
                    self.cancel_pending();
                }
            }
            'p' | 'P' => {
                // `gp`/`gP`: put like `p`/`P` but leave the cursor
                // after the pasted text (#695). No operator form.
                if self.pending_operator.is_none() {
                    self.do_put_inner(c == 'p', true, if c == 'p' { "gp" } else { "gP" });
                } else {
                    self.cancel_pending();
                }
            }
            'J' => self.do_join(true),
            'U' | 'u' | '~' | 'q' => {
                // Reached only with an operator pending (handled
                // above otherwise): `dgu`-style is not a Vim form;
                // cancel.
                self.cancel_pending();
            }
            _ => self.cancel_pending(),
        }
    }

    fn dispatch_operator_pending(&mut self, key: Key) {
        // Typed-path tag collection (`ys…t{tag}>`, `cs…t{tag}>`,
        // #630): every character (spaces and quotes included) is tag
        // input until `>`/`Enter` finishes it. This must run before
        // the digit/motion handling below, which would otherwise
        // read tag characters as counts or motions.
        if matches!(
            self.pending_operator
                .as_ref()
                .and_then(|o| o.surround.as_ref()),
            Some(SurroundState::AddAwaitTag { .. } | SurroundState::ChangeAwaitNewTag { .. })
        ) {
            self.dispatch_surround_tag_input(key);
            return;
        }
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
        // Pending bracket motion second character (`d[[` etc., #523).
        if let Some(open) = self.pending_bracket.take() {
            self.complete_bracket_motion(open, key);
            return;
        }
        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.cancel_pending();
            }
            Key::Enter | Key::Char('\r') => {
                // `<CR>`/`+` with an operator pending: linewise
                // first-nonblank of the next line (#724).
                let spec = MotionSpec {
                    motion: Motion::NextLineFirstNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            Key::Char(c) if c.is_ascii_digit() && (self.count.is_some() || c != '0') => {
                self.push_count_digit(c);
            }
            Key::Char('g') => {
                self.pending_g = true;
            }
            Key::Char(c @ ('[' | ']')) => {
                self.pending_bracket = Some(c);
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
                    easymotion: false,
                });
            }
            Key::Char('i') | Key::Char('a') => {
                let op = self.pending_operator.take();
                self.pending_textobj = Some((key == Key::Char('a'), op, self.count.take()));
            }
            Key::Char(c @ ('\'' | '`')) => {
                let op = self.pending_operator.take();
                self.pending_mark = Some(PendingMark {
                    exact: c == '`',
                    op,
                    motion_count: self.count.take(),
                });
            }
            // vim-surround entry points: `ys` (add), `ds` (delete),
            // `cs` (change) ride on the pending operator. With a
            // surround already in flight (`yss`, `ysS`) the guard
            // falls through to the motion arm's linewise handling.
            Key::Char('s')
                if self.options.surround
                    && self.pending_operator.as_ref().is_some_and(|o| {
                        o.surround.is_none() && (o.op == Operator::Yank || !self.sneak_enabled)
                    }) =>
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
            // Operator + search repeat (dn/dN, the onoremap
            // LazyVim form): operate to the next match.
            Key::Char(c @ ('n' | 'N')) if !self.search.pattern().is_empty() => {
                let reverse = c == 'N';
                self.do_operator_search(reverse);
            }
            Key::Char(c) if self.sneak_enabled && (c == 's' || c == 'S') => {
                let op = self.pending_operator.take();
                self.pending_sneak = Some(PendingSneak {
                    backward: c == 'S',
                    buf: String::new(),
                    op,
                    motion_count: self.count.take(),
                    easymotion: false,
                });
            }
            Key::Char(c) if (c == ';' || c == ',') && self.last_sneak.is_some() => {
                let op = self.pending_operator.take();
                let motion_count = self.count.take();
                self.do_sneak_repeat(c == ',', op, motion_count);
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
                if c == 't' {
                    // Typed-path Visual `S{t}`: collect the tag input
                    // (`span`, `span class="x"`) up to `>` (#630),
                    // through the same reader the `<Plug>` path uses.
                    self.pending_surround = Some(SurroundPending::VisualTag { buf: String::new() });
                } else {
                    self.do_visual_surround(c);
                }
            }
            return;
        }
        // Pending visual replace char (`r{char}` in Visual, #725):
        // any character key is the replacement; `<CR>` is data
        // (`r<CR>`), not the `<CR>` motion below — this check must
        // stay ahead of that arm, mirroring the Normal-mode
        // pending-replace dispatch order documented at #726/#797.
        // Other keys just clear the pending state, staying in
        // visual (mirrors the surround pending above).
        if self.pending_replace {
            self.pending_replace = false;
            match key {
                Key::Char(c) => self.do_visual_replace(c),
                Key::Enter => self.do_visual_replace_enter(),
                _ => {}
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
                    // Easymotion-f plug jump (#473): offer labels
                    // instead of landing on the first match when
                    // labels are active.
                    if find.easymotion
                        && matches!(find.kind, FindOf::ToNext)
                        && self.easymotion_labels_active(true)
                    {
                        let target = c.to_string();
                        self.begin_easymotion_inner(
                            EasymotionKind::OneChar,
                            &target,
                            find.op,
                            format!("f{target}"),
                        );
                    } else {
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
                }
                _ => self.cancel_visual_pending(),
            }
            return;
        }
        // Pending mark jump name (`'a` / `` `a `` in Visual).
        if let Some(pm) = self.pending_mark.take() {
            match key {
                Key::Char(c) if crate::ex::is_mark_name(c) => {
                    let motion = if pm.exact {
                        Motion::MarkToExact(c)
                    } else {
                        Motion::MarkToLine(c)
                    };
                    let spec = MotionSpec {
                        motion,
                        count: pm.motion_count.and_then(NonZeroUsize::new),
                    };
                    self.complete_motion(spec);
                }
                _ => self.cancel_visual_pending(),
            }
            return;
        }
        // Pending `m` mark-set name (Visual keeps the selection).
        if self.pending_set_mark {
            self.pending_set_mark = false;
            if let Key::Char(c) = key {
                if c.is_ascii_alphanumeric() {
                    let pos = self.cursor_mark_pos();
                    self.motion_ctx.marks.insert(c, pos);
                }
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
        // Pending bracket motion second character (`v[[` etc., #523).
        if let Some(open) = self.pending_bracket.take() {
            self.complete_bracket_motion(open, key);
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
                    '_' => {
                        // Visual `g_` (#755): extend the head to the
                        // last non-blank character of the line.
                        let spec = MotionSpec {
                            motion: Motion::LastNonBlank,
                            count: self.count.take().and_then(NonZeroUsize::new),
                        };
                        self.complete_motion(spec);
                    }
                    'v' => {
                        self.count = None;
                        self.do_gv();
                    }
                    't' => {
                        self.count = None;
                        self.effects
                            .push(VimEffect::Command("buffer.nextTab".into()));
                    }
                    'T' => {
                        self.count = None;
                        self.effects
                            .push(VimEffect::Command("buffer.previousTab".into()));
                    }
                    'j' => self.do_display_motion(true),
                    'k' => self.do_display_motion(false),
                    'q' | 'w' => {
                        // Visual `gq`/`gw`: format the selection (#529, #621).
                        self.exit_visual();
                        self.count = None;
                        self.effects.push(VimEffect::Command("lsp.format".into()));
                    }
                    'n' => self.do_gn(false),
                    'N' => self.do_gn(true),
                    // Visual `gJ` joins without inserted spaces (#625).
                    'J' => self.do_visual_join(true),
                    'u' => self.do_visual_operator(Operator::Lowercase),
                    'U' => self.do_visual_operator(Operator::Uppercase),
                    '~' => self.do_visual_operator(Operator::ToggleCase),
                    'f' | 'F' => {
                        // Visual `gf`: leave Visual and open the
                        // file under the cursor (#531, like `gq`).
                        self.exit_visual();
                        self.do_gf();
                    }
                    'x' => {
                        // Visual `gx`: leave Visual and open the
                        // URL or file under the cursor (#740, like
                        // `gf`).
                        self.exit_visual();
                        self.do_gx();
                    }
                    'c' if self.options.commentary => {
                        self.do_visual_commentary();
                    }
                    's' if self.options.surround => {
                        // Visual surround alias `gsa` (#98): await `a`.
                        self.pending_gs_visual = true;
                    }
                    'h' | 'H' => {
                        // `gh`/`gH` in Visual: restart as Select anchored
                        // at the head (issue #208).
                        let kind = if c == 'h' {
                            VisualKind::Char
                        } else {
                            VisualKind::Line
                        };
                        self.enter_select(kind);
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
            Key::Ctrl('w') => {
                self.pending_ctrl_w = true;
            }
            Key::Ctrl('^') => {
                self.effects
                    .push(VimEffect::Command("buffer.alternate".into()));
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
            Key::Ctrl('g') => {
                // `<C-G>`: Visual -> Select, selection preserved (#208).
                if let Some(v) = &self.visual {
                    self.mode = select_mode_of(v.kind);
                }
            }
            Key::Ctrl('a') => self.do_add_subtract(1),
            Key::Ctrl('x') => self.do_add_subtract(-1),
            Key::Ctrl('o') => self.do_jump_list(-1),
            Key::Ctrl('i') | Key::Tab => self.do_jump_list(1),
            Key::Ctrl('e') => self.do_scroll_viewport(true),
            Key::Ctrl('y') => self.do_scroll_viewport(false),
            Key::Enter => {
                // `<CR>`/`+`: extend the selection to the first
                // non-blank of the next line (#724).
                let spec = MotionSpec {
                    motion: Motion::NextLineFirstNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
            }
            Key::Alt(c) => self.do_move_line_key(c),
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
            'S' if self.options.surround => {
                // Visual surround (`S{char}`, #98): await the target.
                self.count = None;
                self.pending_visual_surround = true;
            }
            's' if self.sneak_enabled => {
                self.pending_sneak = Some(PendingSneak {
                    backward: c == 'S',
                    buf: String::new(),
                    op: None,
                    motion_count: self.count.take(),
                    easymotion: false,
                });
            }
            ';' | ',' if self.last_sneak.is_some() => {
                let motion_count = self.count.take();
                self.do_sneak_repeat(c == ',', None, motion_count);
            }
            '>' => self.do_visual_operator(Operator::IndentRight),
            '<' => self.do_visual_operator(Operator::IndentLeft),
            '=' => {
                // Visual `=`: format the selection like visual
                // `gq` (#529, #631); the engine changes nothing.
                self.exit_visual();
                self.count = None;
                self.effects.push(VimEffect::Command("lsp.format".into()));
            }
            'u' => self.do_visual_operator(Operator::Lowercase),
            'U' => self.do_visual_operator(Operator::Uppercase),
            '~' => self.do_visual_operator(Operator::ToggleCase),
            // Visual `J` joins the selected lines (#625).
            'J' => self.do_visual_join(false),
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
                    easymotion: false,
                });
            }
            'i' | 'a' => {
                self.pending_textobj = Some((c == 'a', None, self.count.take()));
            }
            'm' => {
                self.pending_set_mark = true;
            }
            '\'' | '`' => {
                self.pending_mark = Some(PendingMark {
                    exact: c == '`',
                    op: None,
                    motion_count: self.count.take(),
                });
            }
            'z' => {
                self.pending_z = true;
            }
            'Z' => {
                self.pending_zz = true;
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
            'r' => {
                // Visual `r{char}` (#725): replace every selected
                // character with the awaited char. A count or
                // register prefix has no meaning here; drop both so
                // they cannot leak into the next command.
                self.count = None;
                let _ = self.take_register();
                self.pending_replace = true;
            }
            ':' => {
                // Vim prefills the visual range and records the
                // `'<`/`'>` marks now; the selection itself stays
                // alive until the command runs (Esc from the
                // cmdline returns to it, Enter ends it first).
                if let Some(v) = self.visual {
                    self.note_last_visual(&v);
                }
                self.count = None;
                self.pending_ex = Some("'<,'>".to_string());
                self.pending_ex_from_visual = true;
            }
            '/' => self.begin_search(SearchDirection::Forward),
            '?' => self.begin_search(SearchDirection::Backward),
            'n' | 'N' => {
                // In visual, Vim's n keeps the selection extending to
                // the next match. Approximate: move head to next match.
                self.do_search_repeat(c == 'N');
            }
            '[' | ']' => {
                self.pending_bracket = Some(c);
            }
            '\r' => {
                // Literal CR stands for `<CR>`/`+` (see dispatch_visual).
                let spec = MotionSpec {
                    motion: Motion::NextLineFirstNonBlank,
                    count: self.count.take().and_then(NonZeroUsize::new),
                };
                self.complete_motion(spec);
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

    // -- select mode -----------------------------------------------------

    fn enter_select(&mut self, kind: VisualKind) {
        self.count = None;
        self.visual = Some(VisualState::new(kind, self.cursor));
        self.mode = select_mode_of(kind);
    }

    fn dispatch_select(&mut self, key: Key) {
        match key {
            Key::Esc | Key::Ctrl('c') => {
                self.exit_visual();
                self.cancel_pending_counts();
            }
            Key::Ctrl('g') => {
                // `<C-G>`: Select -> Visual, selection preserved (#208).
                if let Some(v) = &self.visual {
                    self.mode = visual_mode_of(v.kind);
                }
            }
            Key::Ctrl('v') => {
                if let Some(v) = &mut self.visual {
                    v.kind = match v.kind {
                        VisualKind::Block => VisualKind::Char,
                        _ => VisualKind::Block,
                    };
                    v.to_eol = false;
                    self.mode = select_mode_of(v.kind);
                }
            }
            // Vim-probed (#208): every printable key — motion letters
            // and digits included — replaces the selection; there are
            // no select-mode letter motions.
            Key::Char(c) => self.select_type(Some(c), key),
            Key::Enter => self.select_type(Some('\n'), key),
            Key::Tab => self.select_type(Some('\t'), key),
            Key::Backspace => self.select_type(None, key),
            Key::Alt(c) => self.do_move_line_key(c),
            Key::Ctrl(_) => {}
            // Arrows/Home/End move the selection head (the Visual
            // motion path) instead of typing over the selection.
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End => {
                let motion = Self::arrow_motion_char(key);
                self.dispatch_visual(motion);
            }
        }
    }

    /// Select-mode typing: delete the selection and enter Insert,
    /// inserting `typed` when given (`<BS>` passes `None`). Blockwise
    /// selections type at the block column on every segment line,
    /// mirroring block insert. The delete and the typing are one
    /// undo unit (the insert session snapshot is the pre-delete text).
    fn select_type(&mut self, typed: Option<char>, key: Key) {
        self.open_block_visual_folds();
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        let sel =
            expand_visual_selection_over_folds(&self.text, &sel, self.fold_state.hidden_lines());
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        if sel.ranges.iter().all(|r| r.is_empty()) && typed.is_none() {
            // Nothing selected to delete and nothing typed (empty
            // block segments + <BS>): still enter Insert, as Vim does.
            self.note_last_visual(&v);
            self.last_change = None;
            self.visual = None;
            self.start_insert_session(None, self.cursor, 1);
            return;
        }
        self.note_last_visual(&v);
        let block_ctx = if sel.kind == VisualKind::Block {
            let chars = to_chars(&pre.0);
            let lines: Vec<usize> = sel
                .ranges
                .iter()
                .map(|r| line_of(&chars, r.start))
                .collect();
            Some(BlockInsert {
                column: sel.block_left,
                lines,
                typed: typed
                    .filter(|c| *c != '\n')
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
            })
        } else {
            None
        };
        let dot_body = match sel.kind {
            VisualKind::Char => Some("gh"),
            VisualKind::Line => Some("gH"),
            VisualKind::Block => None,
        };
        let (_, register) = self.take_register();
        let out = apply_visual_operator(&self.text, &sel, Operator::Delete, self.shiftwidth);
        self.assign_text(out.text);
        self.bump_text_version();
        self.cursor = out.cursor;
        if out.changed {
            self.modified = true;
        }
        if let Some(content) = out.content.clone() {
            let action = if matches!(sel.kind, VisualKind::Line) {
                Action::Delete
            } else {
                Action::Change
            };
            let large = matches!(sel.kind, VisualKind::Line) || content.is_large();
            self.registers.store(register, content, action, large);
        }
        self.visual = None;
        if let Some(block) = block_ctx {
            let chars = to_chars(&self.text);
            let ranges = line_ranges(&chars);
            if let Some(&first) = block.lines.first() {
                if first < ranges.len() {
                    let (ls, le) = ranges[first];
                    self.cursor = (ls + block.column).min(le);
                }
            }
            self.insert_session = Some(InsertSession {
                dot: None,
                undo_snapshot: pre,
                insert_start: self.cursor,
                repeat: 1,
                block: Some(block),
            });
            self.mode = crate::Mode::Insert;
            self.sync_goal();
            return;
        }
        let dot = dot_body.map(|body| DotChange {
            prefix: String::new(),
            count: None,
            body: body.to_string(),
            insert: String::new(),
            enter_insert: true,
        });
        self.start_insert_session(dot, self.cursor, 1);
        if let Some(session) = &mut self.insert_session {
            session.undo_snapshot = pre;
        }
        if let Some(c) = typed {
            self.insert_char(c, key);
        }
        self.sync_goal();
    }

    // -- completion helpers ------------------------------------------------

    /// Collects the two sneak target characters (`s`/`S` + 2 keys).
    fn dispatch_sneak_input(&mut self, key: Key) {
        let mut pending = self.pending_sneak.take().unwrap();
        match key {
            Key::Char(c) => {
                pending.buf.push(c);
                if pending.buf.chars().count() < 2 {
                    self.pending_sneak = Some(pending);
                    return;
                }
                let target = std::mem::take(&mut pending.buf);
                self.complete_sneak(
                    target,
                    pending.backward,
                    pending.op,
                    pending.motion_count,
                    true,
                    pending.easymotion,
                );
            }
            Key::Backspace => {
                // Correct the target being typed; with an empty buf
                // there is nothing to pop and we keep waiting.
                pending.buf.pop();
                self.pending_sneak = Some(pending);
            }
            _ => self.cancel_pending(),
        }
    }

    /// `;` (same direction) / `,` (reverse) sneak repeat (#209).
    /// Repeats never overwrite the remembered jump, exactly like
    /// `f`-repeat keeps `last_find` (#22).
    fn do_sneak_repeat(&mut self, reverse: bool, op: Option<OpCtx>, motion_count: Option<usize>) {
        let Some(last) = self.last_sneak.clone() else {
            self.cancel_pending_counts();
            return;
        };
        let backward = last.backward ^ reverse;
        self.complete_sneak(last.target, backward, op, motion_count, false, false);
    }

    /// Lands (or operates to) the sneak target. Forward jumps are
    /// inclusive for operators (both target chars), backward jumps
    /// exclusive of the cursor char (#209 docs).
    fn complete_sneak(
        &mut self,
        target: String,
        backward: bool,
        op: Option<OpCtx>,
        motion_count: Option<usize>,
        record: bool,
        easymotion_origin: bool,
    ) {
        let op_count = op.as_ref().and_then(|o| o.op_count);
        let total = multiply_counts(op_count, motion_count).unwrap_or(1);
        // Easymotion label overlay (#473): a forward sneak gesture
        // (typed with the API overlay opted in, or a
        // `<Plug>(easymotion-s)` jump with `set easymotion` / the
        // API overlay active) labels every match and waits for a
        // label keypress. Repeats (`record` false), backward jumps
        // and surround operators keep first-match landing; counts
        // are superseded by the labels.
        if record
            && !backward
            && self.easymotion_labels_active(easymotion_origin)
            && op.as_ref().is_none_or(|o| o.surround.is_none())
        {
            self.begin_easymotion_inner(EasymotionKind::TwoChar, &target, op, format!("s{target}"));
            return;
        }
        let Some(start) = sneak_target(&self.text, self.cursor, &target, backward, total) else {
            self.cancel_pending_counts();
            return;
        };
        if record {
            self.last_sneak = Some(LastSneak {
                backward,
                target: target.clone(),
            });
        }
        if let Some(op_ctx) = op {
            let chars_len = self.text.chars().count();
            let range = if backward {
                OpRange {
                    start,
                    end: self.cursor,
                    kind: RangeKind::Charwise,
                }
            } else {
                OpRange {
                    start: self.cursor,
                    end: (start + target.chars().count()).min(chars_len),
                    kind: RangeKind::Charwise,
                }
            };
            let motion_digits = motion_count.map(|n| n.to_string()).unwrap_or_default();
            let body_after = format!(
                "{}{}{}{}",
                op_ctx.op.keys(),
                motion_digits,
                if backward { "S" } else { "s" },
                target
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
        self.cursor = start;
        self.sync_goal();
    }

    fn complete_motion(&mut self, raw_spec: MotionSpec) {
        self.sync_motion_fold_view();
        // Commentary `gc{motion}`.
        if let Some(PluginOp::Comment { op_count }) = self.pending_plugin_op.take() {
            let motion_count_digits = raw_spec
                .count
                .map(|n| n.get().to_string())
                .unwrap_or_default();
            let body = format!(
                "gc{}{}",
                motion_count_digits,
                motion_body_keys(raw_spec.motion)
            );
            let spec = effective_spec(raw_spec, op_count);
            match range_for_motion(&self.text, self.cursor, spec, &mut self.motion_ctx) {
                Some(range) => self.execute_commentary(range, body, op_count),
                None => self.cancel_pending_counts(),
            }
            return;
        }
        // Surround `ys{motion}`: range known, delimiter still to come.
        if matches!(self.pending_surround, Some(SurroundPending::Motion { .. })) {
            // Recover the count typed before `ys`.
            let count = match self.pending_surround.take() {
                Some(SurroundPending::Motion { count }) => count,
                _ => None,
            };
            let spec = effective_spec(raw_spec, count);
            match range_for_motion(&self.text, self.cursor, spec, &mut self.motion_ctx) {
                Some(mut range) => {
                    // Mirror the operator path: motion ranges drop
                    // trailing blanks (`ys2w` wraps "hello there").
                    if range.kind == RangeKind::Charwise {
                        let chars = to_chars(&self.text);
                        while range.end > range.start
                            && matches!(chars.get(range.end - 1), Some(' ' | '\t'))
                        {
                            range.end -= 1;
                        }
                    }
                    // Dot-repeat for motion-surround (#211): the
                    // operator path records `ys{motion}{target}`;
                    // the Plug/`gsa` delegation path used to drop
                    // it (`dot: None`). The `gsa` prefix replays
                    // through this same Plug path.
                    let total =
                        multiply_counts(count, raw_spec.count.map(NonZeroUsize::get)).unwrap_or(1);
                    let digits = if total > 1 {
                        total.to_string()
                    } else {
                        String::new()
                    };
                    let dot = format!("gsa{}{}", digits, motion_body_keys(raw_spec.motion));
                    self.pending_surround = Some(SurroundPending::Char(SurroundJob::WrapRange {
                        start: range.start,
                        end: range.end,
                        dot: Some(dot),
                    }));
                }
                None => self.cancel_pending_counts(),
            }
            return;
        }
        // A find motion supersedes sneak repeat for `;`/`,` (#209):
        // after `f{char}`, `;` repeats the find again.
        if matches!(
            raw_spec.motion,
            Motion::FindChar(_)
                | Motion::FindCharBackward(_)
                | Motion::TillChar(_)
                | Motion::TillCharBackward(_)
                | Motion::RepeatFind
                | Motion::RepeatFindReverse
        ) {
            self.last_sneak = None;
        }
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
        let goal_before = self.motion_ctx.goal_column;
        let target = apply_motion(&self.text, self.cursor, raw_spec, &mut self.motion_ctx);
        let moved = target.is_some();
        if let Some(mut target) = target {
            // Blockwise vertical line jumps (`gg`/`G`/`H`/`M`/`L`,
            // #626): in Vim these keep the block column (and a `$`
            // stretch) instead of landing on the target line's first
            // non-blank, which would drag the block's left edge to
            // column 0 and turn `<C-V>$G` into whole-line selections.
            // Keep the target line, restore the pre-motion goal.
            if self.visual.map(|v| v.kind) == Some(VisualKind::Block)
                && matches!(
                    raw_spec.motion,
                    Motion::FirstLine
                        | Motion::LastLine
                        | Motion::ScreenTop
                        | Motion::ScreenMiddle
                        | Motion::ScreenBottom
                )
            {
                let ls = line_start_char(&self.text, target);
                let ce = line_end_char_content(&self.text, target);
                target = match goal_before {
                    GoalColumn::EndOfLine => {
                        if ce > ls {
                            ce - 1
                        } else {
                            ls
                        }
                    }
                    GoalColumn::Column(c) => {
                        if ce > ls {
                            (ls + c).min(ce - 1)
                        } else {
                            ls
                        }
                    }
                };
                self.motion_ctx.goal_column = goal_before;
            }
            // Jump motions record their origin as the context mark
            // (`''`/`` `` ``), as Vim's jump list does: `gg`, `G`,
            // counted `%`, and mark jumps (which toggle `''`).
            if matches!(
                raw_spec.motion,
                Motion::FirstLine
                    | Motion::LastLine
                    | Motion::ScreenTop
                    | Motion::ScreenMiddle
                    | Motion::ScreenBottom
                    | Motion::Percent
                    | Motion::SentenceForward
                    | Motion::SentenceBackward
                    | Motion::SectionOpenBackward
                    | Motion::SectionOpenForward
                    | Motion::SectionCloseForward
                    | Motion::SectionCloseBackward
                    | Motion::UnmatchedBraceBackward
                    | Motion::UnmatchedBraceForward
                    | Motion::MarkToLine(_)
                    | Motion::MarkToExact(_)
            ) {
                self.record_jump(self.cursor);
                self.set_context_mark();
            }
            self.cursor = target;
            // Class B motion landing hook: motions marked
            // `opens_folds_on_land` (marks, `%`) reveal the target line
            // before the final clamp; class A/C land visible already.
            if opens_folds_on_land(raw_spec.motion) {
                self.reveal_cursor_if_hidden();
            }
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
                        | Motion::LastNonBlank
                        | Motion::FirstNonBlank => v.to_eol = false,
                        _ => {}
                    }
                }
            }
            // Block visual over a fold: open covering folds as the block
            // span materializes (`foldopen=block`, §4.5).
            if self.visual.map(|v| v.kind) == Some(VisualKind::Block) {
                self.open_block_visual_folds();
            }
        }
        self.clamp_cursor();
        if moved {
            self.adjust_viewport_for_cursor();
        }
    }

    /// Resolves a text object under the `mini-ai`/`argtextobj`
    /// options (#351, #462): with `mini-ai` off, `iq`/`aq` do not
    /// exist and `ib`/`ab` fall back to the classic paren-only
    /// objects; with `argtextobj` off, `ia`/`aa` do not exist.
    /// Dot-repeat bodies keep the as-typed spec, so replay
    /// re-applies the gate under whatever the options then are.
    fn text_object_range(&self, spec: TextObjectSpec, count: usize) -> Option<OpRange> {
        let spec = match spec.kind {
            TextObjectKind::AnyQuote if !self.options.mini_ai => return None,
            TextObjectKind::Argument if !self.options.argtextobj => return None,
            TextObjectKind::AnyBracket if !self.options.mini_ai => TextObjectSpec {
                kind: TextObjectKind::Bracket('('),
                outer: spec.outer,
            },
            _ => spec,
        };
        range_for_text_object(&self.text, self.cursor, spec, count)
    }

    fn complete_text_object(&mut self, spec: TextObjectSpec) {
        // Commentary `gc{textobj}`.
        if let Some(PluginOp::Comment { op_count }) = self.pending_plugin_op.take() {
            let count = multiply_counts(op_count, self.take_op_motion_count).unwrap_or(1);
            let body = format!("gc{}", text_object_keys(spec));
            match self.text_object_range(spec, count) {
                Some(range) => self.execute_commentary(range, body, op_count),
                None => self.cancel_pending_counts(),
            }
            return;
        }
        // Surround `ys{textobj}`.
        if matches!(self.pending_surround, Some(SurroundPending::Motion { .. })) {
            let count = match self.pending_surround.take() {
                Some(SurroundPending::Motion { count }) => count,
                _ => None,
            };
            let total = multiply_counts(count, self.take_op_motion_count).unwrap_or(1);
            match self.text_object_range(spec, total) {
                Some(range) => {
                    // Dot-repeat for text-object surround (#211),
                    // mirroring the motion site above. No trailing
                    // blank trim: `ysaw` keeps its blank (corpus).
                    let digits = if total > 1 {
                        total.to_string()
                    } else {
                        String::new()
                    };
                    let dot = format!("gsa{}{}", digits, text_object_keys(spec));
                    self.pending_surround = Some(SurroundPending::Char(SurroundJob::WrapRange {
                        start: range.start,
                        end: range.end,
                        dot: Some(dot),
                    }));
                }
                None => self.cancel_pending_counts(),
            }
            return;
        }
        if let Some(op_ctx) = self.pending_operator.take() {
            // vim-surround add (`ys{text-object}`): capture the range
            // and await the target delimiter, as for motions.
            if matches!(op_ctx.surround, Some(SurroundState::Add)) {
                let count =
                    multiply_counts(op_ctx.op_count, self.take_op_motion_count).unwrap_or(1);
                let Some(range) = self.text_object_range(spec, count) else {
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
            let Some(range) = self.text_object_range(spec, count) else {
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

    fn complete_surround_char(&mut self, c: char) {
        let Some(op_ctx) = self.pending_operator.take() else {
            return;
        };
        match op_ctx.surround {
            Some(SurroundState::ChangeAwaitOld) => {
                let mut op_ctx = op_ctx;
                // `cst{tag}>`: the old target is a tag pair and the
                // collected input names the new tag (#630), matching
                // the `<Plug>` path's `ChangeOld` handling.
                op_ctx.surround = Some(if c == 't' {
                    SurroundState::ChangeAwaitNewTag {
                        old: 't',
                        buf: String::new(),
                    }
                } else {
                    SurroundState::ChangeAwaitNew { old: c }
                });
                self.pending_operator = Some(op_ctx);
            }
            Some(SurroundState::DeleteAwaitChar) => {
                if c == 't' {
                    // `dst`: delete the surrounding tag pair (#630).
                    let target = SurroundTarget::Tag(String::new());
                    let Some(pair) = plugins::find_surrounding(&self.text, self.cursor, &target)
                    else {
                        self.cancel_pending_counts();
                        return;
                    };
                    let Some(text) = plugins::delete_surrounding(&self.text, self.cursor, &target)
                    else {
                        self.cancel_pending_counts();
                        return;
                    };
                    let cursor = self.plug_surround_cursor(&pair, 0, 0, false);
                    self.finish_surround(
                        text,
                        cursor,
                        op_ctx.prefix_keys.clone(),
                        op_ctx.op_count,
                        format!("ds{c}"),
                    );
                    return;
                }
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
                if c == 't' {
                    // `cs{old}t{tag}>`: collect the new tag input
                    // instead of changing to a literal `t` pair.
                    let mut op_ctx = op_ctx;
                    op_ctx.surround = Some(SurroundState::ChangeAwaitNewTag {
                        old,
                        buf: String::new(),
                    });
                    self.pending_operator = Some(op_ctx);
                    return;
                }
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
            Some(SurroundState::AddAwaitChar {
                ref range,
                ref body_after,
            }) => {
                if c == 't' {
                    // `ys…t{tag}>`: collect the tag input instead of
                    // wrapping with a literal `t` pair (#630).
                    let tag_state = SurroundState::AddAwaitTag {
                        range: *range,
                        body_after: body_after.clone(),
                        buf: String::new(),
                    };
                    let mut op_ctx = op_ctx;
                    op_ctx.surround = Some(tag_state);
                    self.pending_operator = Some(op_ctx);
                    return;
                }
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

    /// Collects a typed-path tag input (`AddAwaitTag` /
    /// `ChangeAwaitNewTag`, #630): characters accumulate until
    /// `>`/`Enter` finishes the gesture. Mirrors the `<Plug>` path's
    /// `SurroundPending::Tag` arm.
    fn dispatch_surround_tag_input(&mut self, key: Key) {
        let Some(mut op_ctx) = self.pending_operator.take() else {
            return;
        };
        let buf = match &mut op_ctx.surround {
            Some(SurroundState::AddAwaitTag { buf, .. })
            | Some(SurroundState::ChangeAwaitNewTag { buf, .. }) => buf,
            _ => {
                self.pending_operator = Some(op_ctx);
                return;
            }
        };
        enum TagKey {
            Cancel,
            Finish(String),
            Keep,
        }
        let action = match key {
            Key::Esc | Key::Ctrl('c') => TagKey::Cancel,
            Key::Char('>') | Key::Enter => TagKey::Finish(std::mem::take(buf)),
            Key::Backspace => {
                buf.pop();
                TagKey::Keep
            }
            Key::Char(c) => {
                buf.push(c);
                TagKey::Keep
            }
            _ => TagKey::Keep,
        };
        match action {
            TagKey::Cancel => self.cancel_pending(),
            TagKey::Finish(input) => self.finish_surround_tag_typed(op_ctx, &input),
            TagKey::Keep => self.pending_operator = Some(op_ctx),
        }
    }

    /// Finishes a typed-path tag gesture once its input is complete
    /// (`>`/`Enter` typed, #630). Tag delimiters and pair location
    /// come from [`crate::plugins`], the `<Plug>` path's machinery
    /// (multi-char delimiters cannot ride `surround`'s single-char
    /// pair edits); cursor mapping follows the typed path's
    /// first-content-char convention for adds and the shared
    /// [`Self::plug_surround_cursor`] tracking for changes.
    fn finish_surround_tag_typed(&mut self, op_ctx: OpCtx, input: &str) {
        let OpCtx {
            op_count,
            prefix_keys,
            surround,
            ..
        } = op_ctx;
        let Some((_, full)) = plugins::tag_input_parts(input) else {
            self.effects
                .push(VimEffect::Message(format!("Invalid tag name: {input}")));
            self.cancel_pending();
            return;
        };
        let full = full.to_string();
        let target = SurroundTarget::Tag(full.clone());
        match surround {
            Some(SurroundState::AddAwaitTag {
                range, body_after, ..
            }) => {
                let Some(new_text) =
                    plugins::wrap_range(&self.text, range.start, range.end, &target)
                else {
                    self.cancel_pending();
                    return;
                };
                let open_len = plugins::target_delimiters(&target)
                    .map_or(0, |(open, _, _)| open.chars().count());
                let body = format!("{body_after}t{full}>");
                self.finish_surround(
                    new_text,
                    range.start + open_len,
                    prefix_keys,
                    op_count,
                    body,
                );
            }
            Some(SurroundState::ChangeAwaitNewTag { old, .. }) => {
                let old_target = Self::surround_target_for_char(old);
                let Some(pair) = plugins::find_surrounding(&self.text, self.cursor, &old_target)
                else {
                    self.cancel_pending();
                    return;
                };
                let Some(new_text) =
                    plugins::change_surrounding(&self.text, self.cursor, &old_target, &target)
                else {
                    self.cancel_pending();
                    return;
                };
                let (open_len, close_len, pad) = plugins::target_delimiters(&target)
                    .map_or((0, 0, false), |(o, c, p)| {
                        (o.chars().count(), c.chars().count(), p)
                    });
                let cursor = self.plug_surround_cursor(&pair, open_len, close_len, pad);
                let body = format!("cs{old}t{full}>");
                self.finish_surround(new_text, cursor, prefix_keys, op_count, body);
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
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        self.assign_text(new_text);
        self.bump_text_version();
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

    fn do_visual_surround(&mut self, target: char) {
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        self.note_last_visual(&v);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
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
            self.assign_text(new_text);
            self.bump_text_version();
            self.cursor = new_cursor;
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    fn select_text_object(&mut self, spec: TextObjectSpec) {
        let count = self.take_op_motion_count.unwrap_or(1);
        let Some(range) = self.text_object_range(spec, count) else {
            return;
        };
        if range.kind == RangeKind::Linewise {
            let first_line = line_of_char(&self.text, range.start);
            let cursor_line = line_of_char(&self.text, self.cursor);
            if let Some(v) = &mut self.visual {
                v.kind = VisualKind::Line;
                // Visual text objects keep the starting cursor as the
                // anchor when it is on the object's first line; from a
                // later line Vim anchors at the object's first line
                // start (nvim-probed: `vip` from the middle/last line
                // still selects from the paragraph's first line).
                if cursor_line != first_line {
                    v.anchor = range.start;
                }
                v.to_eol = false;
            }
            self.mode = crate::Mode::VisualLine;
            // Head on column 0 of the object's last line (Vim-probed:
            // `vip` on a two-line paragraph puts the linewise head on
            // the first char of the second line, preserving the anchor
            // column from the starting cursor).
            let last = clamp_normal_cursor_str(&self.text, range.end.saturating_sub(1));
            self.cursor = clamp_normal_cursor_str(&self.text, line_start_char(&self.text, last));
        } else {
            if let Some(v) = &mut self.visual {
                v.kind = VisualKind::Char;
                v.anchor = range.start;
                v.to_eol = false;
            }
            self.mode = crate::Mode::Visual;
            self.cursor = clamp_normal_cursor_str(&self.text, range.end.saturating_sub(1));
        }
        self.sync_goal();
    }

    /// Emits the yank-highlight effect when `set highlightedyank`
    /// is on (#459); empty ranges are dropped.
    fn emit_yank_highlight(&mut self, ranges: Vec<(usize, usize)>) {
        if self.options.highlightedyank && ranges.iter().any(|(s, e)| e > s) {
            self.effects.push(VimEffect::YankHighlight { ranges });
        }
    }

    fn execute_operator(
        &mut self,
        op: Operator,
        range: OpRange,
        register: RegisterName,
        dot: DotParts,
    ) {
        // Every operator range touching a closed fold expands to the
        // fold's whole logical line span and becomes linewise (§4.5).
        let range = expand_range_over_folds(&self.text, range, self.fold_state.hidden_lines());
        let large = range.is_large_str(&self.text);
        // The undo snapshot is only needed for text-modifying
        // operators that actually change something (a yank clones
        // nothing); the borrow of the snapshot ends before the
        // in-place apply below.
        let pre = op
            .modifies_text()
            .then(|| (self.text.clone(), self.cursor, self.undo_seq));
        let out = apply_operator_in_place(&mut self.text, self.cursor, op, range, self.shiftwidth);
        // `out.changed` already covers "text differs": every branch
        // that alters the text sets it, and the delete/change branch
        // sets it unconditionally (empty ranges included), exactly
        // like the old `out.changed || out.text != self.text` test.
        let changed = out.changed;
        if changed {
            self.bump_text_version();
            // Folds and marks track the text through the in-place edit
            // (#575): diff the pre-edit snapshot against the mutated
            // text and map both accordingly.
            if let Some((pre_text, _, _)) = &pre {
                Self::remap_fold_change(&mut self.fold_state, pre_text, &self.text);
                Self::adjust_marks_between(&mut self.motion_ctx.marks, pre_text, &self.text);
            }
        }
        self.cursor = out.cursor;
        if matches!(op, Operator::Format | Operator::Equal) {
            // `gq`/`=`: IDEA reformats the operated range (#529,
            // #631); the engine's text is untouched, the shell
            // formats.
            self.effects.push(VimEffect::Command("lsp.format".into()));
        }
        if op.modifies_text() && changed {
            self.modified = true;
        }
        match op {
            Operator::Delete | Operator::Change | Operator::Yank => {
                if let Some(content) = out.content {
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
        if op == Operator::Yank {
            self.emit_yank_highlight(vec![(range.start, range.end)]);
        }
        if op.modifies_text() && changed {
            if let Some(pre) = pre {
                if op.enters_insert() {
                    let dot_change = DotChange {
                        prefix: dot.prefix.clone(),
                        count: dot.count,
                        body: dot.body_after.clone(),
                        insert: String::new(),
                        enter_insert: true,
                    };
                    // Single undo unit back to the pre-change text:
                    // hand the session the pre-change snapshot
                    // directly instead of cloning the post-delete
                    // text just to overwrite it (#375).
                    self.start_insert_session_with(Some(dot_change), self.cursor, 1, pre);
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
        }
        self.sync_goal();
        self.clamp_cursor();
    }

    // -- small commands -----------------------------------------------------

    fn do_x(&mut self, backward: bool) {
        let count = self.count.take().unwrap_or(1);
        let (prefix, register) = self.take_register();
        let range = if backward {
            let ls = line_start_char(&self.text, self.cursor);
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
            let le = line_end_char_content(&self.text, self.cursor);
            let end = self.cursor.saturating_add(count).min(le);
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
        let le = line_end_char_content(&self.text, self.cursor);
        if self.cursor >= le && !self.text.is_empty() {
            return;
        }
        let end = self.cursor.saturating_add(count).min(le);
        let (prefix, register) = self.take_register();
        let range = OpRange {
            start: self.cursor,
            end: end.max(self.cursor + 1).min(char_len(&self.text)),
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
        self.sync_motion_fold_view();
        let (prefix, register) = self.take_register();
        let op = if change {
            Operator::Change
        } else {
            Operator::Delete
        };
        let mut ctx = self.motion_ctx.clone();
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
        let le = line_end_char_content(&self.text, self.cursor);
        let end = self
            .cursor
            .saturating_add(count)
            .min(le)
            .max(self.cursor + 1)
            .min(char_len(&self.text));
        let bs = byte_of_char(&self.text, self.cursor);
        let be = byte_of_char(&self.text, end);
        let (mapped_text, changed) = {
            let src = &self.text[bs..be];
            let mut mapped_text = String::with_capacity(src.len());
            let mut changed = false;
            for c in src.chars() {
                let mapped = if c.is_lowercase() {
                    c.to_uppercase().next().unwrap_or(c)
                } else if c.is_uppercase() {
                    c.to_lowercase().next().unwrap_or(c)
                } else {
                    c
                };
                if mapped != c {
                    changed = true;
                }
                mapped_text.push(mapped);
            }
            (mapped_text, changed)
        };
        if changed {
            self.push_undo();
            let mapped = self.mapped_marks_for_edit(self.cursor, count, char_len(&mapped_text));
            let old_newlines = newline_count_in(&self.text, bs..be);
            self.text.replace_range(bs..be, &mapped_text);
            self.remap_fold_edit(bs..be, mapped_text.len(), old_newlines);
            self.bump_text_version();
            self.install_marks_for_edit(mapped);
            self.modified = true;
            self.cursor = self
                .cursor
                .saturating_add(count)
                .min(le.saturating_sub(1).max(self.cursor));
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
        let le = line_end_char_content(&self.text, self.cursor);
        if self.cursor >= le {
            return;
        }
        // Vim fails the whole `r` when the count runs past the end of
        // the line (no partial replace); probed against Vim 9.1.
        if self.cursor.saturating_add(count) > le {
            return;
        }
        let end = self.cursor.saturating_add(count);
        self.push_undo();
        let bs = byte_of_char(&self.text, self.cursor);
        let be = byte_of_char(&self.text, end);
        let replacement: String = std::iter::repeat_n(c, count).collect();
        let mapped = self.mapped_marks_for_edit(self.cursor, count, count);
        let old_newlines = newline_count_in(&self.text, bs..be);
        self.text.replace_range(bs..be, &replacement);
        self.remap_fold_edit(bs..be, replacement.len(), old_newlines);
        self.bump_text_version();
        self.install_marks_for_edit(mapped);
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

    /// `r<CR>` (#726, Vim 9.1 oracle): replace `count` characters
    /// (default 1) with a single newline, splitting the line; the
    /// whole replace fails when the count runs past end-of-line,
    /// mirroring `do_replace_char`. The cursor lands on the first
    /// character after the inserted newline. On a CRLF line the
    /// split uses that line's own `"\r\n"` terminator (#639, as
    /// `insert_newline`/`o` do) and the count is bounded by the
    /// content end, so it can never eat the `'\r'` half.
    fn do_replace_enter(&mut self) {
        let count = self.count.take().unwrap_or(1);
        let le = line_end_char_content(&self.text, self.cursor);
        if self.cursor >= le || self.cursor.saturating_add(count) > le {
            return;
        }
        let term: &str = if le < line_end_char(&self.text, self.cursor) {
            "\r\n"
        } else {
            "\n"
        };
        let term_len = term.chars().count();
        let end = self.cursor.saturating_add(count);
        self.push_undo();
        let bs = byte_of_char(&self.text, self.cursor);
        let be = byte_of_char(&self.text, end);
        let mapped = self.mapped_marks_for_edit(self.cursor, count, term_len);
        let old_newlines = newline_count_in(&self.text, bs..be);
        self.text.replace_range(bs..be, term);
        self.remap_fold_edit(bs..be, term.len(), old_newlines);
        self.bump_text_version();
        self.install_marks_for_edit(mapped);
        self.modified = true;
        self.cursor += term_len;
        self.last_change = Some(DotChange {
            prefix: String::new(),
            count: Some(count),
            body: "r<CR>".into(),
            insert: String::new(),
            enter_insert: false,
        });
        self.sync_goal();
        self.clamp_cursor();
    }

    /// `<A-j>`/`<A-k>` move-line (#210): Normal moves the current
    /// line, Visual/Select the selected lines, Insert the current
    /// line while staying in Insert. A count moves that many lines
    /// (clamped at the buffer edges, where the move is a no-op with
    /// no undo entry). Only the plain Normal form dot-repeats.
    fn do_move_line_key(&mut self, c: char) {
        let down = match c {
            'j' => true,
            'k' => false,
            _ => return,
        };
        let count = self.count.take().unwrap_or(1);
        let plain_normal = self.mode == crate::Mode::Normal && self.visual.is_none();
        let prefix = self.take_register_prefix();
        if self.move_lines(down, count) && plain_normal {
            self.last_change = Some(DotChange {
                prefix,
                count: Some(count),
                body: if down { "<A-j>".into() } else { "<A-k>".into() },
                insert: String::new(),
                enter_insert: false,
            });
        }
    }

    fn move_lines(&mut self, down: bool, count: usize) -> bool {
        let chars = to_chars(&self.text);
        let ranges = line_ranges(&chars);
        if ranges.len() <= 1 {
            return false;
        }
        let (first, last) = match (self.visual, self.mode) {
            (
                Some(v),
                crate::Mode::Visual
                | crate::Mode::VisualLine
                | crate::Mode::VisualBlock
                | crate::Mode::Select
                | crate::Mode::SelectLine
                | crate::Mode::SelectBlock,
            ) => {
                let sel = v.selection(&self.text, self.cursor);
                let first = sel
                    .ranges
                    .iter()
                    .map(|r| line_of(&chars, r.start))
                    .min()
                    .unwrap_or(0);
                let last = if v.kind == VisualKind::Line && !sel.ranges.is_empty() {
                    line_of(&chars, sel.ranges[0].end.saturating_sub(1))
                } else {
                    sel.ranges
                        .iter()
                        .map(|r| line_of(&chars, r.start))
                        .max()
                        .unwrap_or(first)
                };
                (first, last.max(first))
            }
            _ => {
                let li = line_of(&chars, self.cursor).min(ranges.len() - 1);
                (li, li)
            }
        };
        let shift = if down {
            count.min(ranges.len() - 1 - last)
        } else {
            count.min(first)
        };
        if shift == 0 {
            return false;
        }
        let anchor_lc = self
            .visual
            .as_ref()
            .map(|v| line_col_of(&self.text, v.anchor));
        // Insert cursors may sit one past the last char; keep that
        // column instead of normal-clamping it away.
        let cursor_lc = if matches!(self.mode, crate::Mode::Insert | crate::Mode::Replace) {
            (
                line_of(&chars, self.cursor),
                self.cursor - line_start(&chars, self.cursor),
            )
        } else {
            line_col_of(&self.text, self.cursor)
        };
        let in_block = |li: usize| (first..=last).contains(&li);
        let map_line = |li: usize| {
            if !in_block(li) {
                li
            } else if down {
                li + shift
            } else {
                li - shift
            }
        };
        // Line contents joined by '\n' on rebuild: reordering them
        // reproduces the buffer byte-for-byte (a trailing newline is
        // the final empty range, which joins back into place). The
        // terminator must not travel with a moved line.
        let mut lines: Vec<String> = ranges
            .iter()
            .map(|&(s, e)| chars[s..e].iter().collect())
            .collect();
        let block: Vec<String> = lines.drain(first..=last).collect();
        let insert_at = if down { first + shift } else { first - shift };
        for (i, line) in block.into_iter().enumerate() {
            lines.insert(insert_at + i, line);
        }
        self.push_undo();
        self.assign_text(lines.join("\n"));
        self.bump_text_version();
        let new_cursor_line = map_line(cursor_lc.0);
        if matches!(self.mode, crate::Mode::Insert | crate::Mode::Replace) {
            // Insert cursors may sit one past the last char.
            let new_chars = to_chars(&self.text);
            let new_ranges = line_ranges(&new_chars);
            if new_cursor_line < new_ranges.len() {
                let (ls, le) = new_ranges[new_cursor_line];
                self.cursor = (ls + cursor_lc.1).min(le);
            }
        } else {
            self.cursor = offset_of_line_col(&self.text, (new_cursor_line, cursor_lc.1));
        }
        if let (Some(v), Some((al, ac))) = (&mut self.visual, anchor_lc) {
            v.anchor = offset_of_line_col(&self.text, (map_line(al), ac));
        }
        self.modified = true;
        self.sync_goal();
        self.clamp_cursor();
        true
    }

    fn do_join(&mut self, no_space: bool) {
        let count = self.count.take().unwrap_or(2);
        let chars = to_chars(&self.text);
        let ranges = line_ranges(&chars);
        let first = line_of(&chars, self.cursor).min(ranges.len() - 1);
        let last = first
            .saturating_add(count.saturating_sub(1))
            .min(ranges.len() - 1);
        if last == first {
            return;
        }
        self.join_lines(first, last, no_space, count);
    }

    /// Join lines `first..=last`, parking the cursor at the last
    /// join point. Shared by Normal `J`/`gJ` and Visual `J`/`gJ`
    /// (issue #625).
    fn join_lines(&mut self, first: usize, last: usize, no_space: bool, count: usize) {
        let chars = to_chars(&self.text);
        let ranges = line_ranges(&chars);
        self.push_undo();
        let mut joined: Vec<char> = Vec::new();
        // Join-point cursor (relative to `joined`), updated at every
        // join so a counted join lands on the last one.
        let mut joined_cursor = 0usize;
        for (i, li) in (first..=last).enumerate() {
            let (ls, le) = ranges[li];
            // Join content ends exclude a CRLF CR (#639): the
            // joined line keeps only the final line's terminator, so
            // an interior CR would strand a lone CR mid-line.
            let seg = &chars[ls..content_end(&chars, le)];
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
                // `set ideajoin` (Will's config): IDEA's join lines
                // strips trailing blanks before joining instead of
                // keeping them the way Vim's J does (issue #527).
                if self.options.ideajoin {
                    while matches!(joined.last(), Some(c) if is_blank(*c)) {
                        joined.pop();
                    }
                }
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
        // Delete through the last joined line's content end so its
        // terminator (CRLF included) survives after the join (#639).
        let delete_end = content_end(&chars, ranges[last].1);
        let mut out: Vec<char> = chars[..start].to_vec();
        out.extend_from_slice(&joined);
        out.extend_from_slice(&chars[delete_end..]);
        self.assign_text(out.iter().collect());
        self.bump_text_version();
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

    /// Visual `J`/`gJ` (issue #625): join every line the selection
    /// spans and return to Normal at the (last) join point. A
    /// single-line selection is a no-op in Vim and stays Visual.
    fn do_visual_join(&mut self, no_space: bool) {
        let ranges_sel = self.visual_selections();
        let (Some(first_seg), Some(last_seg)) = (ranges_sel.first(), ranges_sel.last()) else {
            return;
        };
        let chars = to_chars(&self.text);
        let first = line_of(&chars, first_seg.start);
        let last_char = last_seg
            .end
            .saturating_sub(1)
            .max(first_seg.start)
            .min(chars.len().saturating_sub(1));
        let last = line_of(&chars, last_char);
        if last <= first {
            return;
        }
        let count = last - first + 1;
        self.exit_visual();
        self.join_lines(first, last, no_space, count);
    }

    /// `<C-a>`/`<C-x>` (issue #517): add/subtract `count` to the
    /// first number at or after the cursor on the cursor line (in
    /// Visual, the first number on each selected line). Numbers may
    /// be decimal, `0x` hex, or leading-`0` octal, optionally
    /// negative; the digit width (and hex case) is preserved. No
    /// number on the line: no-op, as Vim's beep leaves the text.
    fn do_add_subtract(&mut self, sign: i64) {
        let typed_count = self.count.take();
        let delta =
            i128::from(typed_count.unwrap_or(1).min(i32::MAX as usize) as i32) * i128::from(sign);
        let _ = self.take_register();
        let chars = to_chars(&self.text);
        let ranges = line_ranges(&chars);
        if ranges.is_empty() {
            return;
        }
        // (first_line, last_line, search_from for the first line)
        let (first_line, last_line, first_from) = if self.visual.is_some() {
            let sels = self.visual_selections();
            let start = sels.first().map_or(self.cursor, |r| r.start);
            let end = sels
                .last()
                .map_or(self.cursor + 1, |r| r.end.max(r.start + 1));
            (
                line_of(&chars, start).min(ranges.len() - 1),
                line_of(&chars, end.saturating_sub(1)).min(ranges.len() - 1),
                start,
            )
        } else {
            let li = line_of(&chars, self.cursor).min(ranges.len() - 1);
            (li, li, self.cursor)
        };
        // Collect edits on the original chars, then apply bottom-up.
        let mut edits: Vec<(usize, usize, Vec<char>, usize)> = Vec::new();
        for (off, &(ls, le)) in ranges[first_line..=last_line].iter().enumerate() {
            let from = if off == 0 { first_from.max(ls) } else { ls };
            if let Some(edit) = add_subtract_edit(&chars, ls, le, from, delta) {
                edits.push(edit);
            }
        }
        if edits.is_empty() {
            return;
        }
        let was_visual = self.visual;
        self.push_undo();
        let mut out = chars;
        let mut first_start = edits[0].3;
        for (bs, be, replacement, num_start) in edits.into_iter().rev() {
            let _: Vec<char> = out.splice(bs..be, replacement).collect();
            first_start = num_start;
        }
        self.assign_text(out.iter().collect());
        self.bump_text_version();
        self.modified = true;
        self.cursor = first_start;
        if let Some(v) = was_visual {
            self.note_last_visual(&v);
            self.exit_visual();
        }
        self.clamp_cursor();
        self.last_change = Some(DotChange {
            prefix: String::new(),
            count: typed_count,
            body: if sign > 0 {
                "<C-a>".into()
            } else {
                "<C-x>".into()
            },
            insert: String::new(),
            enter_insert: false,
        });
    }

    fn do_put(&mut self, after: bool) {
        self.do_put_inner(after, false, if after { "p" } else { "P" });
    }

    /// `p`/`P` (`cursor_after` false) and `gp`/`gP` (true, #695):
    /// the latter leave the cursor after the pasted text — for
    /// charwise content one past `apply_put`'s last-pasted-char
    /// landing spot, for linewise content at the start of the line
    /// following the inserted block (or of the last inserted line
    /// when the block lands at EOF), probed against Vim 9.1.
    /// Blockwise puts keep `apply_put`'s cursor.
    fn do_put_inner(&mut self, after: bool, cursor_after: bool, body: &str) {
        let count = self.count.take().unwrap_or(1);
        let (prefix, register) = self.take_register();
        let Some(content) = self.registers.get(register) else {
            return;
        };
        let cur_line = line_of_char(&self.text, self.cursor);
        let rows = content.rows().len().max(1);
        self.push_undo();
        let (text, put_cursor) = apply_put(&self.text, self.cursor, &content, after, count);
        let cursor = if !cursor_after {
            put_cursor
        } else {
            match content.kind {
                crate::register::RegisterKind::Charwise => put_cursor + 1,
                crate::register::RegisterKind::Linewise => {
                    let first = if after { cur_line + 1 } else { cur_line };
                    let after_line = first + rows * count;
                    let last_line = line_of_char(&text, char_len(&text));
                    let li = if after_line <= last_line {
                        after_line
                    } else {
                        (after_line - 1).min(last_line)
                    };
                    line_range_by_index_char(&text, li).0
                }
                crate::register::RegisterKind::Blockwise { .. } => put_cursor,
            }
        };
        self.assign_text(text);
        self.bump_text_version();
        self.cursor = cursor;
        self.modified = true;
        // `p`/`P`/`gp`/`gP` are dot-repeatable changes (Vim): replay
        // re-reads the named register at repeat time, and a count
        // before `.` replaces the original count (handled by
        // `do_dot`).
        self.last_change = Some(DotChange {
            prefix,
            count: Some(count),
            body: body.into(),
            insert: String::new(),
            enter_insert: false,
        });
        self.sync_goal();
        self.clamp_cursor();
    }

    fn do_visual_put(&mut self) {
        // Replace selection with register content.
        self.open_block_visual_folds();
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        // A visual selection touching a closed fold replaces the whole
        // fold linewise (§4.5), same as the visual operator path.
        let sel =
            expand_visual_selection_over_folds(&self.text, &sel, self.fold_state.hidden_lines());
        let (_, register) = self.take_register();
        let replaced = sel.content(&self.text);
        let action_large = matches!(sel.kind, VisualKind::Line) || replaced.is_large();
        self.push_undo();
        // Delete selection (char/line/block), then put at its start.
        let out = apply_visual_operator(&self.text, &sel, Operator::Delete, self.shiftwidth);
        self.assign_text(out.text);
        self.bump_text_version();
        self.cursor = out.cursor;
        if let Some(content) = self.registers.get(register) {
            use crate::register::RegisterKind;
            if self.text.is_empty() && content.kind == RegisterKind::Linewise {
                // The selection was the whole buffer: the linewise
                // content becomes the buffer verbatim, with no
                // trailing empty line (#694).
                let text = content.rows().join("\n");
                self.assign_text(text);
                self.bump_text_version();
                self.cursor = 0;
            } else if content.kind == RegisterKind::Charwise && matches!(sel.kind, VisualKind::Char)
            {
                // Replace in place at the selection start (#694):
                // the post-delete cursor may be clamped onto the
                // last remaining char, so splice at the selection
                // start recorded before the delete.
                let at = sel.ranges.first().map_or(self.cursor, |r| r.start);
                let (text, cursor) = apply_put(&self.text, at, &content, false, 1);
                self.assign_text(text);
                self.bump_text_version();
                self.cursor = cursor;
            } else {
                let (text, cursor) = apply_put(&self.text, self.cursor, &content, false, 1);
                self.assign_text(text);
                self.bump_text_version();
                self.cursor = cursor;
            }
        }
        self.registers
            .store(register, replaced, Action::Delete, action_large);
        self.modified = true;
        self.exit_visual();
        self.sync_goal();
        self.clamp_cursor();
    }

    /// Visual `r{char}` (#725, Vim 9.1 oracle): replace every
    /// selected character with `c` (newlines in the selection are
    /// skipped, never replaced), exit Visual, and park the cursor
    /// at the selection start. Unlike visual operators, `r` is
    /// dot-repeatable in Vim (`|visual-repeat|`: the same amount
    /// of text from the cursor), so normalize the selection shape
    /// into a replayable body from its start corner — the cursor
    /// lands there, and a later `.` replays that shape. Vim
    /// records the repeat even when nothing actually changed
    /// (replacing a char with itself, or an empty line), so the
    /// body is recorded unconditionally; a shape with no
    /// replayable body clears `last_change` rather than letting
    /// `.` repeat a stale earlier change.
    fn do_visual_replace(&mut self, c: char) {
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        self.note_last_visual(&v);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        let dot_body = visual_replace_dot_body(&sel, &notation_char(c), &self.text);
        let mut chars = to_chars(&self.text);
        let mut changed = false;
        for range in &sel.ranges {
            for i in range.start..range.end.min(chars.len()) {
                if chars[i] != '\n' && chars[i] != '\r' && chars[i] != c {
                    chars[i] = c;
                    changed = true;
                }
            }
        }
        self.visual = None;
        self.mode = crate::Mode::Normal;
        if changed {
            let new_text: String = chars.into_iter().collect();
            self.assign_text(new_text);
            self.bump_text_version();
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        self.last_change = dot_body.map(|body| DotChange {
            prefix: String::new(),
            count: None,
            body,
            insert: String::new(),
            enter_insert: false,
        });
        self.cursor = sel.ranges.first().map_or(0, |r| r.start);
        // Park the goal column at the selection start too, even
        // after a `$` motion set it to EndOfLine: Vim resets
        // `curswant` to the operator's start position, so a
        // following `j`/`k` (or the cursor a dot-repeat starts
        // from) stays in the parked column.
        self.clamp_cursor();
        self.motion_ctx.goal_column = GoalColumn::Column(col_of_char(&self.text, self.cursor));
    }

    /// Visual `r<CR>` (#725 with #726/#797): the unquoted `<CR>`
    /// key is not a literal replacement char the way `r<CR>` is
    /// data in Normal mode (where it splits once). Vim's
    /// `op_replace` treats an unquoted CR/NL in Visual block mode
    /// as a line split per row (the segment is deleted and the
    /// remainder of the line starts a new line), while in
    /// charwise/linewise mode each selected character becomes a
    /// literal `'\r'`. A quoted CR (`<C-V><CR>`, a literal
    /// `Char('\r')` key here) stays literal in every mode via
    /// [`Self::do_visual_replace`].
    fn do_visual_replace_enter(&mut self) {
        let Some(v) = self.visual else { return };
        if v.kind != VisualKind::Block {
            self.do_visual_replace('\r');
            return;
        }
        let sel = v.selection(&self.text, self.cursor);
        self.note_last_visual(&v);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        let dot_body = visual_replace_dot_body(&sel, "<CR>", &self.text);
        let chars = to_chars(&self.text);
        // Rebuild: for each non-empty block segment, keep the text
        // before it and its own line terminator as the inserted
        // break, then resume at the segment end (the remainder of
        // that line, terminator included, follows). Empty segments
        // (short lines) contribute nothing, as in Vim.
        let mut out: Vec<char> = Vec::with_capacity(chars.len());
        let mut pos = 0usize;
        let mut changed = false;
        for range in &sel.ranges {
            let s = range.start.min(chars.len());
            let e = range.end.min(chars.len()).max(s);
            if e <= s {
                continue;
            }
            out.extend_from_slice(&chars[pos..s]);
            let le = line_end(&chars, s);
            if le > 0 && le < chars.len() && chars[le - 1] == '\r' && chars[le] == '\n' {
                out.extend_from_slice(&['\r', '\n']);
            } else {
                out.push('\n');
            }
            pos = e;
            changed = true;
        }
        out.extend_from_slice(&chars[pos.min(chars.len())..]);
        self.visual = None;
        self.mode = crate::Mode::Normal;
        if changed {
            let new_text: String = out.into_iter().collect();
            self.assign_text(new_text);
            self.bump_text_version();
            self.modified = true;
            self.push_undo_snapshot_taken(pre);
        }
        self.last_change = dot_body.map(|body| DotChange {
            prefix: String::new(),
            count: None,
            body,
            insert: String::new(),
            enter_insert: false,
        });
        self.cursor = sel.ranges.first().map_or(0, |r| r.start);
        // Park the goal column at the selection start too, even
        // after a `$` motion set it to EndOfLine: Vim resets
        // `curswant` to the operator's start position, so a
        // following `j`/`k` (or the cursor a dot-repeat starts
        // from) stays in the parked column.
        self.clamp_cursor();
        self.motion_ctx.goal_column = GoalColumn::Column(col_of_char(&self.text, self.cursor));
    }

    fn do_undo(&mut self) {
        if let Some((text, cursor, seq)) = self.undo_stack.pop_back() {
            self.redo_stack
                .push_back((self.text.clone(), self.cursor, self.undo_seq));
            self.undo_seq = seq;
            self.assign_text(text);
            self.bump_text_version();
            self.cursor = cursor;
            // Class B undo cursor restore: reveal a fold hiding the
            // restored cursor line (§4.1/§4.2).
            self.reveal_cursor_if_hidden();
            self.modified = true;
            self.sync_goal();
            self.clamp_cursor();
        }
    }

    fn do_redo(&mut self) {
        if let Some((text, cursor, seq)) = self.redo_stack.pop_back() {
            self.undo_stack
                .push_back((self.text.clone(), self.cursor, self.undo_seq));
            self.undo_seq = seq;
            self.assign_text(text);
            self.bump_text_version();
            self.cursor = cursor;
            // Class B redo cursor restore: reveal a fold hiding the
            // restored cursor line.
            self.reveal_cursor_if_hidden();
            self.modified = true;
            self.sync_goal();
            self.clamp_cursor();
        }
    }

    /// `:undo {N}` (issue #737): jump to the state after change
    /// number `target`, either direction within the retained
    /// branch. Returns false (Vim's E830) when no retained state
    /// carries that number. Bounded by the stack sizes so a
    /// drifted sequence assignment can never spin.
    fn undo_to_seq(&mut self, target: i64) -> bool {
        if target == self.undo_seq {
            return true;
        }
        let budget = self.undo_stack.len() + self.redo_stack.len() + 1;
        if target < self.undo_seq {
            if !self.undo_stack.iter().any(|snap| snap.2 == target) {
                return false;
            }
            for _ in 0..budget {
                if self.undo_seq == target {
                    break;
                }
                self.do_undo();
            }
        } else {
            if !self.redo_stack.iter().any(|snap| snap.2 == target) {
                return false;
            }
            for _ in 0..budget {
                if self.undo_seq == target {
                    break;
                }
                self.do_redo();
            }
        }
        self.undo_seq == target
    }

    /// `U` (issue #742): undo all latest changes on one line — the
    /// line where the latest change was made, per Vim's undo.txt.
    ///
    /// Chosen approach for this engine's snapshot undo: walk the
    /// snapshot stack instead of tracking a line-entry text. The
    /// stack holds one pre-change snapshot per undo step, so the
    /// transitions between consecutive snapshots (and the current
    /// text) are exactly the undo steps. Starting from the newest
    /// text-changing transition, take its line as the target, then
    /// keep walking back while each earlier transition changed only
    /// that same line; stop at the first transition that changed
    /// another line, several lines, or the line count. The target
    /// line is restored from the snapshot before the first
    /// transition in that run, all other lines keep their current
    /// text, and the pre-`U` state is pushed as one snapshot so
    /// `u` undoes the `U` in one step and `<C-R>` redoes it. The
    /// cursor goes to the snapshot cursor of that earliest state
    /// (where the first change in the run was made).
    ///
    /// Consequences matching Vim: several edits on the line are
    /// reverted by a single `U` even after the cursor moved away
    /// and back (the target is the latest change's line, not the
    /// cursor's), and `U` is a no-op when there is no undo history,
    /// when the line is already at its pre-run text, or when the
    /// latest change touched more than one line or changed the
    /// line count (Vim: `U` only works when the line was not
    /// changed by a command that changes other lines too). A
    /// repeated `U` with no intervening change is likewise a
    /// no-op here (the line is already at its earliest text in
    /// the run); Vim instead toggles back to the pre-`U` line.
    fn do_undo_line(&mut self) {
        let stack_len = self.undo_stack.len();
        if stack_len == 0 {
            return;
        }
        // Target = the one line changed by the latest
        // text-changing transition. No such transition, or one
        // that changed several lines / the line count, makes `U`
        // a no-op (and leaves the redo stack untouched).
        let mut target = None;
        for i in (0..stack_len).rev() {
            let before = self.undo_stack[i].0.as_str();
            let after: &str = if i + 1 < stack_len {
                &self.undo_stack[i + 1].0
            } else {
                &self.text
            };
            if before == after {
                continue;
            }
            let Some(line) = Self::single_changed_line(before, after) else {
                return;
            };
            target = Some(line);
            break;
        }
        let Some(target) = target else {
            return;
        };
        // Walk back over the contiguous run of transitions that
        // changed only the target line (unchanged transitions are
        // skipped); `boundary` ends at the snapshot taken before
        // the first change in the run.
        let mut boundary = stack_len;
        for i in (0..stack_len).rev() {
            let before = self.undo_stack[i].0.as_str();
            let after: &str = if i + 1 < stack_len {
                &self.undo_stack[i + 1].0
            } else {
                &self.text
            };
            if before == after {
                continue;
            }
            if Self::single_changed_line(before, after) != Some(target) {
                break;
            }
            boundary = i;
        }
        if boundary == stack_len {
            return;
        }
        let Some(restored_line) = self.undo_stack[boundary]
            .0
            .split('\n')
            .nth(target)
            .map(str::to_owned)
        else {
            return;
        };
        let snap_cursor = self.undo_stack[boundary].1;
        if self.text.split('\n').nth(target) == Some(restored_line.as_str()) {
            return;
        }
        let new_text = {
            let mut lines: Vec<&str> = self.text.split('\n').collect();
            let Some(slot) = lines.get_mut(target) else {
                return;
            };
            *slot = &restored_line;
            lines.join("\n")
        };
        // One snapshot for the whole `U`, pushed before the
        // assignment exactly like every other edit: `u` afterwards
        // restores the pre-`U` text in a single step.
        self.push_undo();
        self.assign_text(new_text);
        self.bump_text_version();
        self.cursor = snap_cursor;
        self.reveal_cursor_if_hidden();
        self.modified = true;
        self.sync_goal();
        self.clamp_cursor();
    }

    /// The one line index on which `before` and `after` differ, or
    /// `None` when they differ on several lines, on no line, or in
    /// line count. No allocation: the snapshot stack can hold 1000
    /// full texts and `U` only ever scans them.
    fn single_changed_line(before: &str, after: &str) -> Option<usize> {
        let before_lines = before.split('\n');
        if before_lines.clone().count() != after.split('\n').count() {
            return None;
        }
        let mut found = None;
        for (idx, (b, a)) in before_lines.zip(after.split('\n')).enumerate() {
            if b != a {
                if found.is_some() {
                    return None;
                }
                found = Some(idx);
            }
        }
        found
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
        // Bound nesting, not just total keys (mirrors play_macro):
        // a replay whose keys dispatch `.` in Normal mode again —
        // e.g. a change recorded as `s` + typed `.` insert text,
        // replayed on an empty line where `s` no-ops and never
        // re-enters insert mode or overwrites last_change — would
        // otherwise recurse do_dot frames until the stack overflows
        // (an abort, not a catchable panic).
        if self.dot_depth > 50 {
            self.effects
                .push(VimEffect::Message("E223: recursive dot-repeat".into()));
            return;
        }
        if !self.take_expansion() {
            self.expansion_exhausted("E223: recursive dot-repeat");
            return;
        }
        self.dot_depth += 1;
        for key in parse_keys(&notation) {
            if self.key_budget == 0 {
                break;
            }
            self.feed_key_inner(key);
        }
        self.dot_depth = self.dot_depth.saturating_sub(1);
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
                self.record_jump(self.cursor);
                self.set_context_mark();
                self.cursor = start;
                // Class B search repeat landing: reveal the match line.
                self.reveal_cursor_if_hidden();
                // Re-highlight (n/N after :noh highlights again) while
                // keeping the last-search direction for the next n.
                if !pat.is_empty() {
                    let _ = self.search.set_pattern(&pat, last_dir);
                }
                self.sync_goal();
                self.adjust_viewport_for_cursor();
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

    /// `gn`/`gN` (#620): select the next/previous match of the last
    /// search pattern in Visual mode, or operate on it when an
    /// operator is pending (`dgn`, `cgn`). Counts multiply like
    /// other operator+motion pairs; in Visual mode a selection that
    /// is exactly a match steps to the following one, so repeated
    /// `gn` walks matches. A failed search cancels the pending
    /// operator/counts (Vim beeps).
    fn do_gn(&mut self, backward: bool) {
        let op_ctx = self.pending_operator.take();
        let count = multiply_counts(op_ctx.as_ref().and_then(|c| c.op_count), self.count.take())
            .unwrap_or(1);
        let Some(m) = self.gn_target(backward, count) else {
            self.cancel_pending_counts();
            let pat = self.search.pattern().to_string();
            if !pat.is_empty() {
                self.effects.push(VimEffect::Message(format!(
                    "E486: Pattern not found: {pat}"
                )));
            }
            return;
        };
        self.record_jump(self.cursor);
        self.set_context_mark();
        if let Some(op_ctx) = op_ctx {
            let range = OpRange {
                start: m.0,
                end: m.1.max(m.0),
                kind: RangeKind::Charwise,
            };
            let body = format!("{}g{}", op_ctx.op.keys(), if backward { 'N' } else { 'n' });
            self.execute_operator(
                op_ctx.op,
                range,
                op_ctx.register,
                DotParts {
                    prefix: op_ctx.prefix_keys,
                    // Record the multiplied count (#731, narrowed by
                    // Vim 9.1 oracle probe): `c2gn` steps two matches
                    // like `2cgn`, and `.` must repeat two steps for
                    // both forms — the operator-side count alone
                    // dropped the motion-side one.
                    count: if count > 1 {
                        Some(count)
                    } else {
                        op_ctx.op_count
                    },
                    body_after: body,
                },
            );
            return;
        }
        // In Visual mode gn/gN extends/moves the head while keeping
        // the existing anchor: Vim probes show repeated `gn` extends
        // from the first match's start through each following match
        // (anchor 6, head 19 after two `gn`), and `gN` moves the
        // head back to the previous match start without replacing
        // the anchor.
        let visual_char = self.mode == crate::Mode::Visual
            && self.visual.is_some_and(|v| v.kind == VisualKind::Char);
        if visual_char {
            if let Some(v) = &mut self.visual {
                v.kind = VisualKind::Char;
                v.to_eol = false;
            }
            self.mode = crate::Mode::Visual;
            let head = if backward {
                m.0
            } else {
                m.1.saturating_sub(1).max(m.0)
            };
            self.cursor = clamp_normal_cursor_str(&self.text, head);
        } else if backward {
            // Normal gN puts the head on the match start and the
            // anchor on its last char (Vim-probed orientation).
            let anchor = clamp_normal_cursor_str(&self.text, m.1.saturating_sub(1));
            self.visual = Some(VisualState::new(VisualKind::Char, anchor));
            self.mode = crate::Mode::Visual;
            self.cursor = clamp_normal_cursor_str(&self.text, m.0);
        } else {
            self.visual = Some(VisualState::new(VisualKind::Char, m.0));
            self.mode = crate::Mode::Visual;
            self.cursor = clamp_normal_cursor_str(&self.text, m.1.saturating_sub(1).max(m.0));
        }
        self.sync_goal();
    }

    /// The match `gn` (forward) / `gN` (backward) lands on after
    /// `count` steps from the current position/selection.
    fn gn_target(&self, backward: bool, count: usize) -> Option<(usize, usize)> {
        let pattern = self.search.pattern();
        if pattern.is_empty() {
            return None;
        }
        // A current charwise Visual selection that is exactly a
        // match steps strictly beyond it on repeat.
        let current_match = if self.mode == crate::Mode::Visual {
            let v = self.visual?;
            if v.kind == VisualKind::Char {
                let sel = v.selection(&self.text, self.cursor);
                if sel.ranges.len() == 1 {
                    let (s, e) = (sel.ranges[0].start, sel.ranges[0].end);
                    if self
                        .search
                        .incsearch_match(&self.text, s, pattern, SearchDirection::Forward)
                        == Some((s, e))
                    {
                        Some((s, e))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let visual_char = self.mode == crate::Mode::Visual
            && self.visual.is_some_and(|v| v.kind == VisualKind::Char);
        let mut result: Option<(usize, usize)> = None;
        for _ in 0..count.clamp(1, 100_000) {
            let m = if let Some(cur) = result {
                if backward {
                    self.search
                        .next_dir(&self.text, cur.0, SearchDirection::Backward, 1)
                } else {
                    self.search
                        .next_dir(&self.text, cur.0, SearchDirection::Forward, 1)
                }
            } else if visual_char && !backward {
                // Visual forward `gn` expands from the head: a match
                // the head sits inside (not at its last char) is the
                // target; once the head reaches a match's last char
                // (or is outside matches), step to the next match
                // starting after the head (Vim-probed).
                let inside = self
                    .search
                    .next_dir(&self.text, self.cursor, SearchDirection::Backward, 1)
                    .filter(|&(s, e)| s < self.cursor && e > self.cursor);
                match inside {
                    Some(m) if self.cursor + 1 < m.1 => Some(m),
                    _ => {
                        let at = self.search.incsearch_match(
                            &self.text,
                            self.cursor,
                            pattern,
                            SearchDirection::Forward,
                        );
                        match at {
                            Some(m) if m.0 == self.cursor && self.cursor + 1 < m.1 => Some(m),
                            _ => self.search.next_dir(
                                &self.text,
                                self.cursor,
                                SearchDirection::Forward,
                                1,
                            ),
                        }
                    }
                }
            } else if visual_char {
                // Visual backward `gN` moves the head to the start of
                // the last match strictly before the head (wrapping
                // per wrapscan); the anchor stays fixed.
                self.search
                    .next_dir(&self.text, self.cursor, SearchDirection::Backward, 1)
            } else if let Some(cur) = current_match {
                if backward {
                    self.search
                        .next_dir(&self.text, cur.0, SearchDirection::Backward, 1)
                } else {
                    self.search
                        .next_dir(&self.text, cur.0, SearchDirection::Forward, 1)
                }
            } else if backward {
                // Last match starting at or before the cursor (the
                // enclosing match when the cursor is inside one).
                self.search.incsearch_match(
                    &self.text,
                    self.cursor,
                    pattern,
                    SearchDirection::Backward,
                )
            } else {
                // The enclosing match when the cursor is inside one,
                // else the first match starting at or after it.
                match self
                    .search
                    .next_dir(&self.text, self.cursor, SearchDirection::Backward, 1)
                {
                    Some(prev) if prev.0 < self.cursor && prev.1 > self.cursor => Some(prev),
                    _ => self.search.incsearch_match(
                        &self.text,
                        self.cursor,
                        pattern,
                        SearchDirection::Forward,
                    ),
                }
            };
            result = m;
            if result.is_none() {
                break;
            }
        }
        result
    }

    fn do_operator_search(&mut self, reverse: bool) {
        let Some(op_ctx) = self.pending_operator.take() else {
            return;
        };
        let count = multiply_counts(op_ctx.op_count, self.count.take()).unwrap_or(1);
        let dir = if reverse {
            self.search.direction().opposite()
        } else {
            self.search.direction()
        };
        let Some((start, _)) = self.search.next_dir(&self.text, self.cursor, dir, count) else {
            self.cancel_pending_counts();
            self.effects.push(VimEffect::Message(format!(
                "E486: Pattern not found: {}",
                self.search.pattern()
            )));
            return;
        };
        // The search wraps (`wrapscan`), so the target can land on
        // either side of the cursor regardless of `dir`: a backward
        // search from the first match wraps to the last one past the
        // cursor (`?foo` then `dn` on corpus `search-dn-001`), and
        // symmetrically forward. Vim operates on the text between
        // the cursor and the target match, exclusive of the match —
        // probed against Vim 9.1 for both wrapped and unwrapped
        // `dn`/`dN` — so build the ordered range from the two
        // endpoints rather than assuming `dir` orders them (#229).
        if start == self.cursor {
            // The only match is the one under the cursor (the search
            // wrapped all the way around): Vim does nothing.
            self.cancel_pending_counts();
            return;
        }
        let range = OpRange {
            start: self.cursor.min(start),
            end: self.cursor.max(start),
            kind: RangeKind::Charwise,
        };
        let body = format!("{}{}", op_ctx.op.keys(), if reverse { "N" } else { "n" });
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
            self.record_jump(self.cursor);
            self.set_context_mark();
            self.cursor = start;
            // Class B search landing (`*`/`#`/`g*`/`g#`): reveal the match.
            self.reveal_cursor_if_hidden();
            self.sync_goal();
            self.adjust_viewport_for_cursor();
        }
    }

    fn do_page(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        let lines = (self.page_lines / 2).saturating_mul(count).max(1);
        self.page_motion(down, lines);
    }

    fn do_page_full(&mut self, down: bool) {
        let count = self.count.take().unwrap_or(1);
        let lines = self.page_lines.saturating_mul(count).max(1);
        self.page_motion(down, lines);
    }

    fn page_motion(&mut self, down: bool, lines: usize) {
        self.sync_motion_fold_view();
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

    /// `gi` (issue #627): re-enter Insert at the position where
    /// the last Insert/Replace session ended, clamped to that
    /// line's end so edits since then cannot strand the cursor.
    /// Unlike `i`, `gi` mints no dot change — `.` keeps repeating
    /// the last real change, as in Vim.
    fn do_gi(&mut self) {
        if self.pending_operator.is_some() {
            self.cancel_pending();
            return;
        }
        let Some(pos) = self.last_insert_pos else {
            return;
        };
        self.count = None;
        let chars = to_chars(&self.text);
        let pos = pos.min(chars.len());
        // Content end (#639): `gi` resumes before a CRLF '\r', never
        // splitting the pair when the resumed insert types.
        self.cursor = pos.min(line_end_content(
            &chars,
            pos.min(chars.len().saturating_sub(1)),
        ));
        let dot = None;
        self.start_insert_session(dot, self.cursor, 1);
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
        if reg == ':' {
            // `@:` repeats the last ex command (issue #628), a
            // counted prefix (`2@:`) repeats it that many times.
            // It does not clobber the `@@` target.
            let times = self.count.take().unwrap_or(1);
            if !self.take_expansion() {
                self.expansion_exhausted("E223: recursive macro");
                return;
            }
            if let Some(cmd) = self.last_ex_command.clone() {
                for _ in 0..times {
                    self.run_ex(&cmd);
                }
            }
            return;
        }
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
        // Bound nesting, not just total keys: a self-playing macro
        // (@a inside a) would otherwise nest tens of thousands of
        // play_macro frames inside the 100k key budget and overflow
        // the stack (an abort, not a catchable panic). Mirrors the
        // recursive-mapping depth cap in execute_mapping.
        if self.macro_depth > 50 {
            self.effects
                .push(VimEffect::Message("E223: recursive macro".into()));
            return;
        }
        if !self.take_expansion() {
            self.expansion_exhausted("E223: recursive macro");
            return;
        }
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

    /// Records `gv` state from a visual selection and mirrors its
    /// ends into the `'<`/`'>` marks (min/max of anchor/head), as
    /// Vim sets them whenever a visual selection is left.
    fn note_last_visual(&mut self, v: &VisualState) {
        let lv = capture_visual(v, self.cursor, &self.text);
        self.last_visual = Some(lv);
        let (lo, hi) = if lv.anchor <= lv.head {
            (lv.anchor, lv.head)
        } else {
            (lv.head, lv.anchor)
        };
        self.motion_ctx.marks.insert('<', lo);
        self.motion_ctx.marks.insert('>', hi);
    }

    /// The cursor as a mark position `(line, col)`, char-based.
    fn cursor_mark_pos(&self) -> (usize, usize) {
        (
            line_of_char(&self.text, self.cursor),
            col_of_char(&self.text, self.cursor),
        )
    }

    /// Records the current position as the context mark (`''` /
    /// `` `` ``), which a jump motion/search sets to its origin.
    fn set_context_mark(&mut self) {
        let at = self.cursor;
        self.set_context_mark_at(at);
    }

    /// Records the char offset `at` as the context mark.
    fn set_context_mark_at(&mut self, at: usize) {
        let pos = (line_of_char(&self.text, at), col_of_char(&self.text, at));
        self.motion_ctx.marks.insert('\'', pos);
        self.motion_ctx.marks.insert('`', pos);
    }

    /// Jump list entry for the shell's `:jumps` panel (char offsets,
    /// oldest first; issue #520).
    pub fn jump_positions(&self) -> &[usize] {
        &self.jump_list
    }

    /// Index of the current jump-list entry (the `:jumps` panel's
    /// `>` row), or `None` when at the present (past the newest
    /// entry). Additive status surface for the shell (kestrel #101).
    pub fn jump_index(&self) -> Option<usize> {
        self.jump_index
    }

    /// Named marks as `(name, line, col)` triples with 0-based char
    /// positions, sorted by name (the `BTreeMap` order), for the
    /// shell's `:marks` panel (kestrel #101). Includes the visual
    /// (`<`/`>`) and context (`'`/`` ` ``) marks when set.
    pub fn marks(&self) -> Vec<(char, usize, usize)> {
        self.motion_ctx
            .marks
            .iter()
            .map(|(name, (line, col))| (*name, *line, *col))
            .collect()
    }

    /// Change list positions (char offsets, oldest first).
    pub fn change_positions(&self) -> &[usize] {
        &self.change_list
    }

    /// Records `pos` on the jump list (the origin of a jump motion
    /// or search landing; issue #520). A new jump after navigating
    /// backwards truncates the forward entries, as in Vim.
    fn record_jump(&mut self, pos: usize) {
        record_position(&mut self.jump_list, &mut self.jump_index, pos);
    }

    /// Records `pos` on the change list (the starting cursor of a
    /// text-changing command; issue #520).
    fn record_change(&mut self, pos: usize) {
        record_position(&mut self.change_list, &mut self.change_index, pos);
    }

    /// `<C-o>` (backward) / `<C-i>`+Tab (forward) through the jump
    /// list. Like other jump motions, navigation sets the context
    /// mark to the origin first.
    fn do_jump_list(&mut self, step: i32) {
        let count = self.count.take().unwrap_or(1);
        for _ in 0..count {
            let before = self.cursor;
            if step_position(
                &mut self.jump_list,
                &mut self.jump_index,
                &mut self.cursor,
                step < 0,
                char_len(&self.text),
            ) {
                self.set_context_mark_at(before);
            }
        }
        self.clamp_cursor();
        self.sync_goal();
        self.adjust_viewport_for_cursor();
    }

    /// `g;` (backward) / `g,` (forward) through the change list.
    /// Normal-mode only (no operator form yet).
    fn do_change_list(&mut self, backward: bool) {
        if self.pending_operator.is_some() {
            self.cancel_pending();
            return;
        }
        let count = self.count.take().unwrap_or(1);
        for _ in 0..count {
            step_position(
                &mut self.change_list,
                &mut self.change_index,
                &mut self.cursor,
                backward,
                char_len(&self.text),
            );
        }
        self.clamp_cursor();
        self.sync_goal();
        self.adjust_viewport_for_cursor();
    }

    fn exit_visual(&mut self) {
        self.pending_visual_surround = false;
        self.pending_gs_visual = false;
        if let Some(v) = self.visual.take() {
            self.note_last_visual(&v);
        }
        if matches!(
            self.mode,
            crate::Mode::Visual
                | crate::Mode::VisualLine
                | crate::Mode::VisualBlock
                | crate::Mode::Select
                | crate::Mode::SelectLine
                | crate::Mode::SelectBlock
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
        self.open_block_visual_folds();
        let Some(v) = self.visual else { return };
        let sel = v.selection(&self.text, self.cursor);
        // All visual operator ranges touching a closed fold expand over
        // the whole fold to linewise (§4.5).
        let sel =
            expand_visual_selection_over_folds(&self.text, &sel, self.fold_state.hidden_lines());
        let (_, register) = self.take_register();
        self.note_last_visual(&v);
        let pre = (self.text.clone(), self.cursor, self.undo_seq);
        let out = apply_visual_operator(&self.text, &sel, op, self.shiftwidth);
        let changed = out.changed || out.text != self.text;
        self.assign_text(out.text);
        self.bump_text_version();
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
        if op == Operator::Yank {
            let ranges: Vec<(usize, usize)> = sel.ranges.iter().map(|r| (r.start, r.end)).collect();
            self.emit_yank_highlight(ranges);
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
            self.note_last_visual(&v);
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
                    // Content end: block-A inserts before a CRLF
                    // `'\r'`, not after it (issue #639).
                    content_end(&chars, le) - line_start(&chars, r.start)
                })
                .max()
                .unwrap_or(sel.block_left)
        } else {
            sel.block_left
        };
        // Park cursor at the insertion point (first line, column).
        let first_ls = line_start(&chars, sel.ranges[0].start);
        self.cursor = (first_ls + column).min(line_end_content(&chars, sel.ranges[0].start));
        self.visual = None;
        self.note_last_visual(&v);
        let mut session = InsertSession {
            dot: None,
            undo_snapshot: (self.text.clone(), self.cursor, self.undo_seq),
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
                let le = line_end_content(&chars, self.cursor);
                self.cursor = (self.cursor + 1).min(le);
                (self.cursor, ())
            }
            InsertEntry::FirstNonBlank => {
                let ranges = line_ranges(&chars);
                let li = line_of(&chars, self.cursor).min(ranges.len() - 1);
                let (ls, le) = ranges[li];
                self.cursor = first_nonblank(&chars, (ls, content_end(&chars, le)));
                (self.cursor, ())
            }
            InsertEntry::EndOfLine => {
                self.cursor = line_end_content(&chars, self.cursor);
                (self.cursor, ())
            }
            InsertEntry::NewLineBelow => {
                let le = line_end(&chars, self.cursor);
                // Issue #595: a detected language indents like the
                // editor's Enter at the end of this line (an
                // opener-ended line gains one shiftwidth, a plain
                // line copies its indent); otherwise the legacy
                // copy-indent in the `None` arm stands.
                let indent: Vec<char> = match self
                    .suggested_newline_indent(byte_of_char(&self.text, content_end(&chars, le)))
                {
                    Some(suggested) => suggested.chars().collect(),
                    None => chars[line_start(&chars, self.cursor)..le]
                        .iter()
                        .take_while(|&&c| is_blank(c))
                        .copied()
                        .collect(),
                };
                let mut out = chars.clone();
                // Insert the new break at the content end (#639):
                // the current line's own terminator (CRLF included)
                // moves down intact to terminate the new line, and
                // the cursor lands on the new line — before its
                // '\r' on CRLF lines — so typed text never splits a
                // pair or lands on the following line.
                let ce = content_end(&chars, le);
                let term: &[char] = if ce < le { &['\r', '\n'] } else { &['\n'] };
                for (i, ch) in term.iter().enumerate() {
                    out.insert(ce + i, *ch);
                }
                for (i, ch) in indent.iter().enumerate() {
                    out.insert(ce + term.len() + i, *ch);
                }
                self.assign_text(out.iter().collect());
                self.bump_text_version();
                self.cursor = ce + term.len() + indent.len();
                (self.cursor, ())
            }
            InsertEntry::NewLineAbove => {
                let ls = line_start(&chars, self.cursor);
                let le = line_end(&chars, self.cursor);
                let copied: Vec<char> = chars[ls..le]
                    .iter()
                    .take_while(|&&c| is_blank(c))
                    .copied()
                    .collect();
                // Issue #595: a detected language indents like the
                // editor's Enter on the line *above* the new line,
                // so ask `suggest_indent` at the `'\n'` ending that
                // previous line (char `ls - 1`): an opener there
                // gains one shiftwidth (the first body line after
                // `{` opens at body level), a plain line copies the
                // previous line's indent. Asking at the current
                // line's start instead would let a closer-first
                // current line (e.g. `}`) dedent the new line —
                // wrong here, because that closer stays on the
                // following line, not on the new one. On the first
                // line there is no line above, so the legacy
                // copy-indent stands.
                let indent: Vec<char> = if ls == 0 {
                    copied
                } else {
                    match self.suggested_newline_indent(byte_of_char(&self.text, ls - 1)) {
                        Some(suggested) => suggested.chars().collect(),
                        None => copied,
                    }
                };
                let mut out = chars.clone();
                for (i, ch) in indent.iter().enumerate() {
                    out.insert(ls + i, *ch);
                }
                // The new line takes the current line's terminator
                // style (CRLF lines open a CRLF line, issue #639).
                let term: &[char] = if content_end(&chars, le) < le {
                    &['\r', '\n']
                } else {
                    &['\n']
                };
                for (i, ch) in term.iter().enumerate() {
                    out.insert(ls + indent.len() + i, *ch);
                }
                self.assign_text(out.iter().collect());
                self.bump_text_version();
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
            .pop_back()
            .unwrap_or_else(|| (self.text.clone(), self.cursor, self.undo_seq));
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
            hist_pos: None,
            hist_saved: String::new(),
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
        self.pending_mark = None;
        self.pending_set_mark = false;
        self.pending_g = false;
        self.pending_bracket = None;
        self.pending_textobj = None;
        self.pending_gs_surround = false;
        self.pending_sneak = None;
        self.pending_easymotion = None;
        self.pending_replace = false;
        self.register_prefix = None;
        self.pending_plugin_op = None;
        self.pending_surround = None;
        self.pending_gs = false;
        self.pending_ctrl_w = false;
        self.pending_zz = false;
    }

    fn cancel_visual_pending(&mut self) {
        self.pending_sneak = None;
        self.pending_easymotion = None;
        self.pending_find = None;
        self.pending_mark = None;
        self.pending_set_mark = false;
        self.pending_textobj = None;
        self.pending_g = false;
        self.pending_bracket = None;
        self.pending_visual_surround = false;
        self.pending_gs_visual = false;
        self.pending_gs = false;
        self.count = None;
    }

    fn cancel_pending_counts(&mut self) {
        self.count = None;
        self.op_count = None;
    }

    fn push_undo(&mut self) {
        self.push_undo_snapshot_taken((self.text.clone(), self.cursor, self.undo_seq));
    }

    fn push_undo_snapshot(&mut self, text: String, cursor: usize) {
        self.push_undo_snapshot_taken((text, cursor, self.undo_seq));
    }

    fn push_undo_snapshot_taken(&mut self, snap: UndoSnapshot) {
        if self.undo_suppress > 0 {
            return;
        }
        // A snapshot of the current state records a change: the
        // changed state takes the next sequence number. A
        // re-pushed insert-session snapshot (`o`/`O` entry pops
        // its entry into the session) already took its number
        // at entry, so it is stored as-is (issue #737).
        if snap.2 == self.undo_seq {
            self.undo_seq_high += 1;
            self.undo_seq = self.undo_seq_high;
        }
        self.undo_stack.push_back(snap);
        if self.undo_stack.len() > 1000 {
            // O(1) eviction (#375): `Vec::remove(0)` memmoved the
            // whole 1000-entry stack on every edit past the cap.
            self.undo_stack.pop_front();
        }
        self.redo_stack.clear();
    }

    fn clamp_cursor(&mut self) {
        if self.mode == crate::Mode::Insert || self.mode == crate::Mode::Replace {
            self.cursor = self.cursor.min(char_len(&self.text));
        } else {
            self.cursor = clamp_normal_cursor_str(&self.text, self.cursor);
        }
        self.cursor = self.snap_hidden_cursor_pos(self.cursor);
    }

    fn sync_goal(&mut self) {
        let col = col_of_char(&self.text, self.cursor);
        if self.motion_ctx.goal_column != GoalColumn::EndOfLine {
            self.motion_ctx.goal_column = GoalColumn::Column(col);
        }
    }
}

/// Finds the first number in `chars[from..le]` (within the line
/// starting at `ls`) and returns `(replace_start, replace_end,
/// replacement, number_start)` for `value + delta`: decimal, `0x`
/// hex or leading-`0` octal, with an optional `-` directly before
/// the digits (not preceded by another digit). Digit width and hex
/// case are preserved. Returns `None` when the line holds no number
/// at/after `from` or the value overflows `i128`.
#[allow(clippy::too_many_lines)]
/// Whether `c` may appear in a file name under the cursor for
/// `gf` (Vim's default `isfname` set: alphanumerics plus
/// `/ . - _ + , $ % ~ =`).
fn is_fname_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | '+' | ',' | '$' | '%' | '~' | '=')
}

/// The file name at `cursor` (char offset) for `gf`: the maximal
/// run of [`is_fname_char`] around the cursor, or `None` when the
/// cursor is not on a file-name character (whitespace, brackets,
/// quotes, …). Separators like `/` and `.` are file-name chars,
/// so `src/Main.java` and `./inputs/day15.txt` come back whole —
/// unlike [`crate::search::word_at`], which stops at both.
fn filename_at_cursor(text: &str, cursor: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let cur = *chars.get(cursor)?;
    if !is_fname_char(cur) {
        return None;
    }
    let mut start = cursor;
    while start > 0 && is_fname_char(chars[start - 1]) {
        start -= 1;
    }
    let mut end = cursor + 1;
    while end < chars.len() && is_fname_char(chars[end]) {
        end += 1;
    }
    let token: String = chars[start..end].iter().collect();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Whether `c` may appear inside a URL span for `gx` (#740):
/// anything except whitespace, quotes and brackets — the span
/// stop set Vim/netrw uses, so `(https://example.com)` and
/// `"https://example.com"` yield the bare URL. Sentence
/// punctuation at the end of the span is trimmed separately in
/// [`url_at_cursor`].
fn is_url_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}'
        )
}

/// The URL at `cursor` (char offset) for `gx` (#740): the maximal
/// run of [`is_url_char`] around the cursor, trimmed of trailing
/// sentence punctuation (`. , ; : ! ?`), from which a
/// `scheme://…` URL is cut. The scheme is the run of scheme
/// characters (`https`, `file`, `ftp`, … — any
/// letter-led `[A-Za-z0-9+.-]` run) ending at the first `://`,
/// so a prefix glued to the span (`url=https://…`) does not
/// leak in, and the cursor must sit at or after the scheme
/// start. Returns `None` when the cursor is not on a URL
/// character or the span holds no `://` with a valid scheme and
/// a non-empty rest.
fn url_at_cursor(text: &str, cursor: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let cur = *chars.get(cursor)?;
    if !is_url_char(cur) {
        return None;
    }
    let mut start = cursor;
    while start > 0 && is_url_char(chars[start - 1]) {
        start -= 1;
    }
    let mut end = cursor + 1;
    while end < chars.len() && is_url_char(chars[end]) {
        end += 1;
    }
    while end > start && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?') {
        end -= 1;
    }
    // First `://` in the span.
    let mut delim = None;
    let mut i = start;
    while i + 2 < end {
        if chars[i] == ':' && chars[i + 1] == '/' && chars[i + 2] == '/' {
            delim = Some(i);
            break;
        }
        i += 1;
    }
    let delim = delim?;
    // The scheme is the scheme-character run ending at `://`.
    let mut scheme_start = delim;
    while scheme_start > start {
        let c = chars[scheme_start - 1];
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            break;
        }
        scheme_start -= 1;
    }
    if scheme_start == delim || !chars[scheme_start].is_ascii_alphabetic() {
        return None;
    }
    // Something must follow `://`, and the cursor must be on the
    // URL itself (at or after the scheme start).
    if end <= delim + 3 || cursor < scheme_start {
        return None;
    }
    Some(chars[scheme_start..end].iter().collect())
}

/// Whether a `gx` file-name token looks like a file rather than a
/// plain word (#740): it must carry a `.` or a `/` (`Day1.java`,
/// `src/Day1.java`, `../shared/Input.java`) and at least one
/// alphanumeric, so plain words, `.`/`..` and `/` alone are the
/// no-op message instead of a bogus open.
fn looks_like_file_for_gx(raw: &str) -> bool {
    (raw.contains('.') || raw.contains('/')) && raw.chars().any(|c| c.is_alphanumeric())
}

/// Lexically normalises a `/`-separated path: empty and `.`
/// segments drop, `..` pops the previous segment (never above
/// the root of an absolute path; a leading `..` of a relative
/// path is kept). No filesystem access — symlinks are the
/// shell's problem, as with `:e`.
fn normalize_path_lexical(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(&"..")) || (out.is_empty() && !absolute) {
                    out.push("..");
                } else {
                    out.pop();
                }
            }
            s => out.push(s),
        }
    }
    let mut normalized = if absolute {
        "/".to_string()
    } else {
        String::new()
    };
    normalized.push_str(&out.join("/"));
    if normalized.is_empty() {
        ".".to_string()
    } else {
        normalized
    }
}

/// Resolves a raw `gf` file name (issue #531): absolute names
/// normalise in place and `~/…` names pass through untouched for
/// the shell to expand; relative names join onto the current
/// file's directory when it has one, else onto the workspace
/// root, else stay as written (`./` stripped by normalisation).
fn resolve_open_file_path(
    raw: &str,
    current: Option<&str>,
    workspace_root: Option<&str>,
) -> String {
    if raw == "~" || raw.starts_with("~/") {
        return raw.to_string();
    }
    if raw.starts_with('/') {
        return normalize_path_lexical(raw);
    }
    let base = current
        .and_then(|cur| cur.rsplit_once('/').map(|(dir, _)| dir))
        .filter(|dir| !dir.is_empty())
        .map(|dir| dir.to_string())
        .or_else(|| match current {
            // Current file at a filesystem root (`/Day.java`):
            // its directory is `/`, which the filter above drops
            // as empty-looking only for the no-slash case.
            Some(cur) if cur.starts_with('/') => Some("/".to_string()),
            _ => workspace_root
                .filter(|root| !root.is_empty())
                .map(str::to_string),
        });
    match base {
        Some(base) => normalize_path_lexical(&format!("{}/{raw}", base.trim_end_matches('/'))),
        None => normalize_path_lexical(raw),
    }
}

fn add_subtract_edit(
    chars: &[char],
    ls: usize,
    le: usize,
    from: usize,
    delta: i128,
) -> Option<(usize, usize, Vec<char>, usize)> {
    let mut i = from.max(ls);
    while i < le {
        let c = chars[i];
        let negative = c == '-'
            && i + 1 < le
            && chars[i + 1].is_ascii_digit()
            && (i == ls || !chars[i - 1].is_ascii_digit());
        if !negative && !c.is_ascii_digit() {
            i += 1;
            continue;
        }
        // The cursor may sit inside the number: extend the digit run
        // backwards to its start, then reclaim a qualifying `-`.
        let mut ds = if negative { i + 1 } else { i };
        while ds > ls && chars[ds - 1].is_ascii_digit() {
            ds -= 1;
        }
        let negative = negative
            || (ds > ls
                && chars[ds - 1] == '-'
                && (ds - 1 == ls || !chars[ds - 2].is_ascii_digit()));
        let start = if negative { ds - 1 } else { ds };
        // Hex: 0x<hexdigits> (prefix case preserved).
        if chars[ds] == '0'
            && ds + 2 < le
            && (chars[ds + 1] == 'x' || chars[ds + 1] == 'X')
            && chars[ds + 2].is_ascii_hexdigit()
        {
            let mut end = ds + 2;
            while end < le && chars[end].is_ascii_hexdigit() {
                end += 1;
            }
            let digits: String = chars[ds + 2..end].iter().collect();
            let magnitude = i128::from_str_radix(&digits, 16).ok()?;
            let value = if negative { -magnitude } else { magnitude };
            let new = value.checked_add(delta)?;
            let upper = digits.chars().any(|d| d.is_ascii_uppercase());
            let mut body = format_radix(new.unsigned_abs(), 16, end - (ds + 2));
            if upper {
                body = body.to_ascii_uppercase();
            }
            let mut replacement: Vec<char> = Vec::new();
            if new < 0 {
                replacement.push('-');
            }
            replacement.push(chars[ds]);
            replacement.push(chars[ds + 1]);
            replacement.extend(body.chars());
            return Some((start, end, replacement, start));
        }
        let mut end = ds;
        while end < le && chars[end].is_ascii_digit() {
            end += 1;
        }
        let digits: String = chars[ds..end].iter().collect();
        let width = end - ds;
        let octal = width > 1
            && digits.starts_with('0')
            && digits.chars().all(|d| ('0'..='7').contains(&d));
        let radix = if octal { 8 } else { 10 };
        let magnitude = i128::from_str_radix(&digits, radix).ok()?;
        let value = if negative { -magnitude } else { magnitude };
        let new = value.checked_add(delta)?;
        // Vim pads octal results to the original width; decimal
        // results print plain — including invalid-octal tokens
        // parsed as decimal (`008` + 1 = `9`, not `009`) and
        // shrinking values (`100` - 1 = `99`; #697).
        let body = format_radix(new.unsigned_abs(), radix, if octal { width } else { 0 });
        let mut replacement: Vec<char> = Vec::new();
        if new < 0 {
            replacement.push('-');
        }
        replacement.extend(body.chars());
        return Some((start, end, replacement, start));
    }
    None
}

/// Formats `value` in `radix`, left-padded with `0` to `width`.
fn format_radix(value: u128, radix: u32, width: usize) -> String {
    let mut s = String::new();
    let mut v = value;
    loop {
        let digit = char::from_digit((v % u128::from(radix)) as u32, radix).expect("radix digit");
        s.push(digit);
        v /= u128::from(radix);
        if v == 0 {
            break;
        }
    }
    let mut out: String = s.chars().rev().collect();
    while out.len() < width {
        out.insert(0, '0');
    }
    out
}

/// Appends `pos` to a jump/change list (issue #520): a new entry
/// after navigating backwards truncates the forward entries (the
/// entry the cursor sits on is kept, and re-recording it is a
/// no-op); consecutive duplicates are collapsed. Lists cap at 100
/// entries (oldest dropped).
fn record_position(list: &mut Vec<usize>, index: &mut Option<usize>, pos: usize) {
    if let Some(idx) = *index {
        if list.len() > idx + 1 {
            list.truncate(idx + 1);
        }
        *index = None;
        if list.get(idx) == Some(&pos) {
            return;
        }
    }
    if list.last() != Some(&pos) {
        list.push(pos);
        if list.len() > 100 {
            list.remove(0);
        }
    }
}

/// Steps `*cursor` one entry backward/forward in a jump/change
/// list (issue #520). Backward from the present first pushes the
/// cursor as the newest entry, so forward returns to it. Returns
/// whether the cursor moved to a (possibly identical) entry.
fn step_position(
    list: &mut Vec<usize>,
    index: &mut Option<usize>,
    cursor: &mut usize,
    backward: bool,
    text_len: usize,
) -> bool {
    if backward {
        if list.is_empty() {
            return false;
        }
        if index.is_none() {
            list.push(*cursor);
            if list.len() > 100 {
                list.remove(0);
            }
        }
        let idx = index.unwrap_or(list.len() - 1);
        if idx == 0 {
            *index = Some(0);
            return false;
        }
        *index = Some(idx - 1);
        *cursor = list[idx - 1].min(text_len);
        true
    } else {
        let Some(idx) = *index else {
            return false;
        };
        if idx + 1 >= list.len() {
            return false;
        }
        *index = Some(idx + 1);
        *cursor = list[idx + 1].min(text_len);
        true
    }
}

fn line_col_of(text: &str, pos: usize) -> (usize, usize) {
    let pos = clamp_normal_cursor_str(text, pos);
    (line_of_char(text, pos), col_of_char(text, pos))
}

fn offset_of_line_col(text: &str, line_col: (usize, usize)) -> usize {
    let (ls, le) = line_range_by_index_char(text, line_col.0);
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
            | (Operator::Format, 'q')
            | (Operator::Format, 'w')
    )
}

fn visual_mode_of(kind: VisualKind) -> crate::Mode {
    match kind {
        VisualKind::Char => crate::Mode::Visual,
        VisualKind::Line => crate::Mode::VisualLine,
        VisualKind::Block => crate::Mode::VisualBlock,
    }
}

/// The Select counterpart of a visual kind (`gh`/`gH`/`<C-G>`, #208).
fn select_mode_of(kind: VisualKind) -> crate::Mode {
    match kind {
        VisualKind::Char => crate::Mode::Select,
        VisualKind::Line => crate::Mode::SelectLine,
        VisualKind::Block => crate::Mode::SelectBlock,
    }
}

/// The effective spec for an operator+motion pair (see module docs on
/// counts): repetition counts multiply; `gg`/`G`/counted `%` take the
/// motion count, falling back to the operator count.
fn effective_spec(raw: MotionSpec, op_count: Option<usize>) -> MotionSpec {
    let total = multiply_counts(op_count, raw.count.map(NonZeroUsize::get));
    let count = match raw.motion {
        Motion::FirstLine | Motion::LastLine | Motion::Percent | Motion::Column => {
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

/// Escapes a literal char for dot-repeat body recording: a bare
/// `<` would be reparsed as the start of an angle-bracket key
/// name (see `note_insert_key`).
fn notation_char(c: char) -> String {
    if c == '<' {
        "<lt>".to_string()
    } else {
        c.to_string()
    }
}

/// Parses a `:normal` argument into keys: literal characters plus
/// `<…>` notation (via [`parse_keys`]), with `<C-V>`-quoted control
/// characters (stored raw in the cmdline buffer) mapped back to
/// the named keys they were quoted from.
fn parse_normal_keys(keys: &str) -> Vec<Key> {
    parse_keys(keys)
        .into_iter()
        .map(|k| match k {
            Key::Char('\u{1b}') => Key::Esc,
            Key::Char('\r') => Key::Enter,
            Key::Char('\u{3}') => Key::Ctrl('c'),
            other => other,
        })
        .collect()
}

/// Cmdline `<C-W>` (#623): delete the word before the cursor the
/// way Vim does — trailing blanks go with the preceding word run,
/// and a "word" is a run of one character class (keyword chars,
/// or other non-blank chars), so `:s/two/three|` loses only
/// `three`. The prompt model keeps its cursor at the end.
fn delete_word_before_cursor(buf: &mut String) {
    let class_of = |c: char| -> u8 {
        if c.is_whitespace() {
            0
        } else if c.is_alphanumeric() || c == '_' {
            1
        } else {
            2
        }
    };
    while buf.chars().last().is_some_and(|c| class_of(c) == 0) {
        buf.pop();
    }
    if let Some(last) = buf.chars().last() {
        let run = class_of(last);
        while buf.chars().last().is_some_and(|c| class_of(c) == run) {
            buf.pop();
        }
    }
}

/// Whether an effect is a Vim-style `E###:` error message.
fn is_error_message(e: &VimEffect) -> bool {
    matches!(e, VimEffect::Message(m)
        if m.starts_with('E') && m.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
}

/// The dot-repeat body for a Visual `r{char}` (#725), normalized
/// to the selection's start corner — where the cursor parks after
/// the replace, and where Vim's visual repeat (`|visual-repeat|`)
/// starts the repeated selection. `nc` is the replacement char in
/// key notation (`<CR>` for the unquoted-Enter path). Shapes:
/// linewise repeats the same number of lines (`V` + `j`s);
/// charwise repeats the same span (`v` + `j`s + `l`/`h`s to the
/// end column — `l` stops at end-of-line, so a short target line
/// clips the replay the way Vim's repeat clips); blockwise
/// repeats rows x cols (`<C-V>` + `j`s + `l`s), or to end-of-line
/// on every row for a `$`-stretched block (`<C-V>` + `j`s + `$`).
fn visual_replace_dot_body(
    sel: &crate::visual::VisualSelection,
    nc: &str,
    text: &str,
) -> Option<String> {
    let chars = to_chars(text);
    let len = chars.len();
    match sel.kind {
        crate::visual::VisualKind::Line => {
            let r = sel.ranges.first()?;
            let first = line_of(&chars, r.start.min(len));
            let last = line_of(&chars, r.end.min(len));
            let lines = last.saturating_sub(first) + 1;
            Some(format!("V{}r{nc}", "j".repeat(lines - 1)))
        }
        crate::visual::VisualKind::Char => {
            let r = sel.ranges.first()?;
            let start = r.start.min(len);
            let end = r.end.min(len).max(start);
            if end <= start {
                return None;
            }
            let last_pos = end - 1;
            let start_line = line_of(&chars, start);
            let end_line = line_of(&chars, last_pos);
            let dlines = end_line.saturating_sub(start_line);
            if dlines == 0 {
                return Some(format!("v{}r{nc}", "l".repeat(end - start - 1)));
            }
            let start_col = col_of(&chars, start);
            let end_col = col_of(&chars, last_pos);
            let mut body = format!("v{}", "j".repeat(dlines));
            if end_col > start_col {
                body.push_str(&"l".repeat(end_col - start_col));
            } else if end_col < start_col {
                body.push_str(&"h".repeat(start_col - end_col));
            }
            body.push_str(&format!("r{nc}"));
            Some(body)
        }
        crate::visual::VisualKind::Block => {
            if sel.ranges.is_empty() {
                return None;
            }
            if sel.to_eol {
                return Some(format!("<C-v>{}$r{nc}", "j".repeat(sel.ranges.len() - 1)));
            }
            let cols = (sel.block_right + 1).saturating_sub(sel.block_left);
            if cols == 0 {
                return None;
            }
            Some(format!(
                "<C-v>{}r{nc}",
                "j".repeat(sel.ranges.len() - 1) + &"l".repeat(cols - 1)
            ))
        }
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
        Motion::NextLineFirstNonBlank => "+".into(),
        Motion::PrevLineFirstNonBlank => "-".into(),
        Motion::DownLinesFirstNonBlank => "_".into(),
        Motion::Column => "|".into(),
        Motion::LineEnd => "$".into(),
        Motion::LastNonBlank => "g_".into(),
        Motion::FirstLine => "gg".into(),
        Motion::LastLine => "G".into(),
        Motion::FindChar(c) => format!("f{}", notation_char(c)),
        Motion::FindCharBackward(c) => format!("F{}", notation_char(c)),
        Motion::TillChar(c) => format!("t{}", notation_char(c)),
        Motion::TillCharBackward(c) => format!("T{}", notation_char(c)),
        Motion::RepeatFind => ";".into(),
        Motion::RepeatFindReverse => ",".into(),
        Motion::Percent => "%".into(),
        Motion::ParagraphForward => "}".into(),
        Motion::ScreenTop => "H".into(),
        Motion::ScreenMiddle => "M".into(),
        Motion::ScreenBottom => "L".into(),
        Motion::ParagraphBackward => "{".into(),
        Motion::SentenceForward => ")".into(),
        Motion::SentenceBackward => "(".into(),
        Motion::SectionOpenBackward => "[[".into(),
        Motion::SectionOpenForward => "]]".into(),
        Motion::SectionCloseForward => "][".into(),
        Motion::SectionCloseBackward => "[]".into(),
        Motion::UnmatchedBraceBackward => "[{".into(),
        Motion::UnmatchedBraceForward => "]}".into(),
        Motion::MarkToLine(c) => format!("'{}", notation_char(c)),
        Motion::MarkToExact(c) => format!("`{}", notation_char(c)),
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
        crate::operator::TextObjectKind::Tag => 't',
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
            Operator::Format => "gq",
        }
    }

    fn char_key(&self) -> char {
        self.keys().chars().last().unwrap_or('d')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(text: &str) -> VimState {
        VimState::new(text)
    }

    /// `st` + the three plugin gates on (`set commentary` /
    /// `set surround` / `set mini-ai`, #351), for the replay tests
    /// that exercise plugin gestures.
    fn stp(text: &str) -> VimState {
        let mut s = VimState::new(text);
        s.load_ideavimrc("set commentary\nset surround\nset mini-ai\n");
        s
    }

    fn messages_of(effects: &[VimEffect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|e| match e {
                VimEffect::Message(m) => Some(m.as_str()),
                _ => None,
            })
            .collect()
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
    fn replay_bracket_count_clamps_to_outermost() {
        // Regression (#251): `d2i(`/`d5i(`/`2di(` on a single pair
        // clamped to that pair instead of silently cancelling.
        for keys in ["lld2i(", "lld5i(", "ll2di("] {
            let mut s = st("f(a, b) g");
            s.feed(keys);
            assert_eq!(s.text(), "f() g", "{keys}");
        }
        // Cascade: `c2i(` must enter Insert so the typed text is
        // inserted rather than replayed as Normal-mode commands.
        let mut s = st("f(a, b) g");
        s.feed("llc2i(xyz");
        assert_eq!(s.mode(), crate::Mode::Insert);
        s.feed("<Esc>");
        assert_eq!(s.text(), "f(xyz) g");
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn replay_visual_put_on_empty_buffer_does_not_panic() {
        // Regression (#251): char-visual `p` on an empty buffer (and
        // on the trailing empty line) panicked on the `0..1` range.
        let mut s = st("");
        s.feed("v");
        assert_eq!(s.visual_selections(), vec![0..0]);
        s.feed("p");
        assert_eq!(s.text(), "");
        assert_eq!(s.mode(), crate::Mode::Normal);
        let mut s = st("abc\n");
        s.feed("jv");
        assert_eq!(s.visual_selections(), vec![4..4]);
        s.feed("p");
        assert_eq!(s.text(), "abc\n");
        // With register content present the put still lands (the
        // insertion point is the clamped empty range).
        let mut s = st("xy");
        s.feed("yiw");
        s.feed("daw");
        assert_eq!(s.text(), "");
        s.feed("vp");
        assert_eq!(s.text(), "xy");
    }

    #[test]
    fn replay_add_subtract_decimal_not_padded() {
        // #697 (probed against Vim 9.1): only octal results keep
        // the original zero-padded width; decimal results print
        // plain, including invalid-octal tokens containing 8/9.
        let mut s = st("v 008 x");
        s.set_cursor(2);
        s.feed("<C-a>");
        assert_eq!(s.text(), "v 9 x");

        let mut s = st("v 019 x");
        s.set_cursor(2);
        s.feed("<C-a>");
        assert_eq!(s.text(), "v 20 x");

        let mut s = st("v 008 x");
        s.set_cursor(2);
        s.feed("<C-x>");
        assert_eq!(s.text(), "v 7 x");

        let mut s = st("v 100 x");
        s.set_cursor(2);
        s.feed("<C-x>");
        assert_eq!(s.text(), "v 99 x");

        // Valid octal keeps its padding; hex is unchanged.
        let mut s = st("v 007 x");
        s.set_cursor(2);
        s.feed("<C-a>");
        assert_eq!(s.text(), "v 010 x");
        let mut s = st("v 0x1f x");
        s.set_cursor(2);
        s.feed("<C-a>");
        assert_eq!(s.text(), "v 0x20 x");
    }

    #[test]
    fn replay_gp_g_p_put_with_cursor_after_text() {
        // #695 (probed against Vim 9.1): `gp` pastes after the
        // cursor, `gP` before it, and both leave the cursor after
        // the pasted text instead of on its last char.
        let mut s = st("hello world");
        s.feed("ywgp");
        assert_eq!(s.text(), "hhello ello world");
        assert_eq!(s.cursor(), 7);

        let mut s = st("hello world");
        s.set_cursor(6);
        s.feed("yiwgP");
        assert_eq!(s.text(), "hello worldworld");
        assert_eq!(s.cursor(), 11);

        // Counts repeat the paste; dot-repeat replays `gp`.
        let mut s = st("hello world");
        s.feed("yw3gp");
        assert_eq!(s.text(), "hhello hello hello ello world");
        assert_eq!(s.cursor(), 19);
        let mut s = st("hello world");
        s.feed("ywgp.");
        assert_eq!(s.text(), "hhello ehello llo world");

        // Linewise: cursor lands on the line after the inserted
        // block (or the last inserted line at EOF).
        let mut s = st("aaa\nbbb");
        s.feed("yyGgp");
        assert_eq!(s.text(), "aaa\nbbb\naaa");
        assert_eq!(s.cursor(), 8);
        let mut s = st("aaa\nbbb");
        s.feed("jyy");
        s.feed("gggP");
        assert_eq!(s.text(), "bbb\naaa\nbbb");
        assert_eq!(s.cursor(), 4);
    }

    #[test]
    fn replay_g_underscore_last_nonblank() {
        // #755 probe: over "ab  \n", `g_` lands on 'b' (char 1)
        // while `$` lands on the last blank (char 3).
        let mut s = st("ab  \ncd");
        s.feed("g_");
        assert_eq!(s.cursor(), 1);
        let mut s = st("ab  \ncd");
        s.feed("$");
        assert_eq!(s.cursor(), 3);

        // A count moves count-1 lines down first.
        let mut s = st("ab  \ncd  \nef");
        s.feed("2g_");
        assert_eq!(s.cursor(), 6);

        // Inclusive for operators: `dg_` deletes through 'b' and
        // leaves the trailing blanks; `yg_` yanks only "ab".
        let mut s = st("ab  \ncd");
        s.feed("dg_");
        assert_eq!(s.text(), "  \ncd");
        assert_eq!(s.cursor(), 0);
        let mut s = st("ab  \ncd");
        s.feed("yg_");
        assert_eq!(s.text(), "ab  \ncd");
        assert_eq!(s.registers().get(RegisterName::Unnamed).unwrap().text, "ab");

        // Operator counts multiply like `$`'s: `d2g_` and `2dg_`
        // both reach the last non-blank of the next line.
        let mut s = st("ab  \ncd  \nef");
        s.feed("d2g_");
        assert_eq!(s.text(), "  \nef");
        let mut s = st("ab  \ncd  \nef");
        s.feed("2dg_");
        assert_eq!(s.text(), "  \nef");

        // `2g_` on the last line fails and aborts the operator.
        let mut s = st("ab\ncd  ");
        s.feed("j");
        s.feed("d2g_");
        assert_eq!(s.text(), "ab\ncd  ");

        // Dot-repeat replays `dg_`.
        let mut s = st("ab  \ncd  \nef");
        s.feed("dg_");
        s.feed("j.");
        assert_eq!(s.text(), "  \n  \nef");

        // Visual `g_` extends the head; a count goes lines down.
        let mut s = st("ab  \ncd");
        s.feed("vg_");
        assert_eq!(s.cursor(), 1);
        assert_eq!(s.visual_selections(), vec![0..2]);
        s.feed("d");
        assert_eq!(s.text(), "  \ncd");
        let mut s = st("ab  \ncd  ");
        s.feed("v2g_");
        assert_eq!(s.cursor(), 6);

        // `cg_` changes only through the last non-blank, and its
        // dot-repeat replays the same range on the next line.
        let mut s = st("ab  \ncd  \nef");
        s.feed("cg_X<Esc>j.");
        assert_eq!(s.text(), "X  \nX  \nef");

        // Block visual `g_` lands on the last non-blank column; it
        // does not stretch the block to end-of-line like `$` does.
        let mut s = st("ab  \nlonger  \nx");
        s.feed("<C-V>g_y");
        assert_eq!(s.registers().get(RegisterName::Unnamed).unwrap().text, "ab");

        // CRLF (#755): the content end excludes the '\r', so `g_`
        // (and `dg_`) never land on or delete it.
        let mut s = st("ab  \r\ncd");
        s.feed("g_");
        assert_eq!(s.cursor(), 1);
        let mut s = st("ab  \r\ncd");
        s.feed("dg_");
        assert_eq!(s.text(), "  \r\ncd");
    }

    #[test]
    fn replay_visual_put_replaces_selection_in_place() {
        // #694 (probed against Vim 9.1): charwise visual `p`
        // replaces the selection at its start, cursor on the last
        // pasted char, and the replaced text lands in the register.
        let mut s = st("one two");
        s.feed("yiw");
        s.feed("vllp");
        assert_eq!(s.text(), "one two");
        assert_eq!(s.cursor(), 2);
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "one"
        );
        // Replacement at end of buffer splices at the old end, not
        // after the clamped post-delete cursor char.
        let mut s = st("one two");
        s.feed("yiw");
        s.feed("wvllp");
        assert_eq!(s.text(), "one one");
        assert_eq!(s.cursor(), 6);

        // Linewise visual `p` over the whole buffer leaves no
        // trailing empty line; a partial replace keeps neighbours.
        let mut s = st("aaa\nbbb");
        s.feed("yyVjp");
        assert_eq!(s.text(), "aaa");
        assert_eq!(s.cursor(), 0);
        let mut s = st("aaa\nbbb\nccc");
        s.feed("yyjVp");
        assert_eq!(s.text(), "aaa\naaa\nccc");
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
    fn visual_block_dollar_stretches_every_covered_line() {
        // #626: blockwise `$` stretches the block edge to
        // end-of-line on every covered line, and operators act on
        // all of them. From column 1 the covered segments are the
        // per-line tails [1..3], [5..9], [11..12].
        let mut s = st("abc\ndefgh\nij");
        s.feed("l<C-V>jj$");
        assert_eq!(s.visual_selections(), vec![1..3, 5..9, 11..12]);
        s.feed("y");
        let reg = s.registers().get(RegisterName::Unnamed).unwrap();
        assert_eq!(reg.text, "bc\nefgh\nj");
        assert_eq!(
            reg.kind,
            crate::register::RegisterKind::Blockwise { width: 4 }
        );
        assert_eq!(s.text(), "abc\ndefgh\nij");

        // `$` first, then straight down: the stretch survives `j`.
        let mut s = st("abc\ndefgh\nij");
        s.feed("l<C-V>$jj");
        assert_eq!(s.visual_selections(), vec![1..3, 5..9, 11..12]);
        s.feed("d");
        assert_eq!(s.text(), "a\nd\ni");
        let reg = s.registers().get(RegisterName::Unnamed).unwrap();
        assert_eq!(reg.text, "bc\nefgh\nj");
        assert_eq!(
            reg.kind,
            crate::register::RegisterKind::Blockwise { width: 4 }
        );

        // `gj` (with wrap on) is also straight-down: `$` survives it
        // instead of collapsing the block to a one-column rectangle.
        let mut s = st("abc\ndefgh\nij");
        s.set_wrap_width(80);
        s.feed("l<C-V>$gjgj");
        assert_eq!(s.visual_selections(), vec![1..3, 5..9, 11..12]);
        s.feed("d");
        assert_eq!(s.text(), "a\nd\ni");

        // `$G`: `G` keeps the block column/left edge and the `$`
        // stretch, so every covered line still ends at its EOL tail
        // from column 1 (not whole lines from column 0).
        let mut s = st("abc\ndefgh\nij");
        s.feed("l<C-V>$G");
        assert_eq!(s.visual_selections(), vec![1..3, 5..9, 11..12]);
        s.feed("d");
        assert_eq!(s.text(), "a\nd\ni");

        // CRLF (#626/#639): segments stop at content ends, the
        // delete keeps every `"\r\n"` terminator, and the register
        // carries no `'\r'`.
        let mut s = st("abc\r\ndefgh\r\nij");
        s.feed("l<C-V>$jj");
        assert_eq!(s.visual_selections(), vec![1..3, 6..10, 13..14]);
        s.feed("y");
        let reg = s.registers().get(RegisterName::Unnamed).unwrap();
        assert_eq!(reg.text, "bc\nefgh\nj");
        assert_eq!(
            reg.kind,
            crate::register::RegisterKind::Blockwise { width: 4 }
        );
        let mut s = st("abc\r\ndefgh\r\nij");
        s.feed("l<C-V>jj$d");
        assert_eq!(s.text(), "a\r\nd\r\ni");
        let reg = s.registers().get(RegisterName::Unnamed).unwrap();
        assert_eq!(reg.text, "bc\nefgh\nj");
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
    fn typed_count_before_colon_becomes_range() {
        // The cmdline is prefilled with `.,.+count-1` (#420, probed
        // in Vim); a count of 1 prefills nothing (cursor line only).
        let mut s = st("aa\nbb\nbb\nbb");
        s.feed("2:");
        assert_eq!(s.pending_ex.as_deref(), Some(".,.+1"));
        s.feed("<Esc>");
        s.feed("1:");
        assert_eq!(s.pending_ex.as_deref(), Some(""));
        s.feed("<Esc>");
        // `:s` rewrites the cursor line and the next one only
        // (line 1 is `aa`, so only line 2's `bb` changes).
        s.feed("2:s/bb/XX/<CR>");
        assert_eq!(s.text(), "aa\nXX\nbb\nbb");
        // (The same prefill drives `:d`/`:normal`/`:g` ranges once
        // those commands land — #437, still open.)
        // Bare `2:<CR>` goes to the next line (range's last line).
        let mut s = st("aa\nbb\ncc");
        s.feed("2:<CR>");
        assert_eq!(line_of_char(s.text(), s.cursor()), 1);
        // The count does not leak into the next key after the ex
        // command (or after Esc from the cmdline): `j` moves once.
        let mut s = st("aa\nbb\ncc\ndd");
        s.feed("2:s/aa/AA/<CR>");
        let before = line_of_char(s.text(), s.cursor());
        s.feed("j");
        assert_eq!(line_of_char(s.text(), s.cursor()), before + 1);
        let mut s = st("aa\nbb\ncc\ndd");
        s.feed("2:<Esc>j");
        assert_eq!(line_of_char(s.text(), s.cursor()), 1);
    }

    #[test]
    fn dot_register_holds_last_insert() {
        // Plain insert: `".` = typed text, and `".p` pastes it (#419,
        // probed in Vim). Cursor after Esc sits on the last typed
        // char, so `p` inserts right after it.
        let mut s = st("ab\ncd");
        s.feed("ihello<Esc>");
        assert_eq!(s.text(), "helloab\ncd");
        assert_eq!(
            s.registers().get(RegisterName::InsertText).unwrap().text,
            "hello"
        );
        s.feed("\".p");
        assert_eq!(s.text(), "hellohelloab\ncd");
        // A delete does not clobber `".`.
        s.feed("dw");
        assert_eq!(
            s.registers().get(RegisterName::InsertText).unwrap().text,
            "hello"
        );
        // An empty insert clears it (probed).
        s.feed("i<Esc>");
        assert_eq!(s.registers().get(RegisterName::InsertText), None);
    }

    #[test]
    fn dot_register_counted_insert_stores_segment_once() {
        let mut s = st("ab");
        s.feed("2ihello<Esc>");
        assert_eq!(s.text(), "hellohelloab");
        assert_eq!(
            s.registers().get(RegisterName::InsertText).unwrap().text,
            "hello"
        );
    }

    #[test]
    fn dot_register_replace_and_block_insert() {
        // Replace mode stores the overwriting text (probed).
        let mut s = st("abc");
        s.feed("Rxy<Esc>");
        assert_eq!(s.text(), "xyc");
        assert_eq!(
            s.registers().get(RegisterName::InsertText).unwrap().text,
            "xy"
        );
        // Visual-block insert stores the typed text (probed).
        let mut s = st("ab\ncd");
        s.feed("<C-V>jIxx<Esc>");
        assert_eq!(s.text(), "xxab\nxxcd");
        assert_eq!(
            s.registers().get(RegisterName::InsertText).unwrap().text,
            "xx"
        );
    }

    #[test]
    fn replay_insert_ctrl_t_d_shift_line() {
        // #696 (probed against Vim 9.1): Insert `<C-t>` indents the
        // current line by shiftwidth, `<C-d>` dedents it; the cursor
        // rides with its character.
        let mut s = st("int x;");
        s.set_shiftwidth(4);
        s.feed("I<C-t>");
        assert_eq!(s.text(), "    int x;");
        assert_eq!(s.cursor(), 4);
        assert_eq!(s.mode(), crate::Mode::Insert);
        s.feed("<C-d>");
        assert_eq!(s.text(), "int x;");
        assert_eq!(s.cursor(), 0);

        // Mid-line cursor shifts by the same delta; no leftover
        // UnconsumedKey effect for either key.
        let mut s = st("    int x;");
        s.set_shiftwidth(4);
        s.set_cursor(8);
        s.feed("a");
        let fx = s.feed("<C-d>");
        assert_eq!(s.text(), "int x;");
        assert_eq!(s.cursor(), 5);
        assert!(
            !fx.iter().any(|e| matches!(e, VimEffect::UnconsumedKey(_))),
            "{fx:?}"
        );
        let fx = s.feed("<C-t><C-t>");
        assert_eq!(s.text(), "        int x;");
        assert!(
            !fx.iter().any(|e| matches!(e, VimEffect::UnconsumedKey(_))),
            "{fx:?}"
        );

        // Dot-repeat replays the shift (`<C-t>` recorded in the
        // insert session), and undo leaves the session whole.
        let mut s = st("int x;\nint y;");
        s.set_shiftwidth(4);
        s.feed("I<C-t>X<Esc>");
        assert_eq!(s.text(), "    Xint x;\nint y;");
        s.feed("j.");
        assert_eq!(s.text(), "    Xint x;\n    Xint y;");
        s.feed("u");
        assert_eq!(s.text(), "    Xint x;\nint y;");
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

    // `U` (#742): undo all latest changes on the line where the
    // latest change was made (Vim undo.txt), as one undoable step.
    #[test]
    fn replay_u_probe_and_no_history() {
        // The issue probe: `xU` on "abc" restores "abc".
        let mut s = st("abc");
        s.feed("xU");
        assert_eq!(s.text(), "abc");
        // No changes yet: `U` is a no-op.
        let mut s = st("abc");
        s.feed("U");
        assert_eq!(s.text(), "abc");
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn replay_u_undoes_multiple_edits_on_the_line() {
        // Separate undo steps on one line are reverted together.
        let mut s = st("abcde");
        s.feed("xxU");
        assert_eq!(s.text(), "abcde");
        // Mixed kinds of edits in the run.
        let mut s = st("abc");
        s.feed("xxaZZ<Esc>U");
        assert_eq!(s.text(), "abc");
        // An insert session is one step in the run, and the
        // cursor lands where that (earliest) change was made.
        let mut s = st("abc");
        s.feed("axyz<Esc>U");
        assert_eq!(s.text(), "abc");
        assert_eq!(s.cursor(), 1);
        let mut s = st("abcde");
        s.feed("$xU");
        assert_eq!(s.text(), "abcde");
        assert_eq!(s.cursor(), 4);
    }

    #[test]
    fn replay_u_after_moving_lines_acts_on_latest_change_line() {
        // Cursor moved away and back to the edited line: Vim's
        // `U` still restores that line (its target is the line
        // of the latest change, not the cursor's line).
        let mut s = st("abc\ndef");
        s.feed("xjkU");
        assert_eq!(s.text(), "abc\ndef");
        // Cursor left on another line: `U` restores the edited
        // line and moves the cursor to it.
        let mut s = st("abc\ndef");
        s.feed("xjU");
        assert_eq!(s.text(), "abc\ndef");
        assert_eq!(s.cursor(), 0);
        // Edits on both lines, cursor back on line 1: `U`
        // reverts only the latest change's line (line 2); the
        // earlier edit on line 1 survives.
        let mut s = st("abc\ndef");
        s.feed("xjxkU");
        assert_eq!(s.text(), "bc\ndef");
        assert_eq!(s.cursor(), 3);
        // No edits on the cursor's line and an earlier edit on
        // another line already covered above; with no edits at
        // all on any line `U` stays a no-op after moving.
        let mut s = st("abc\ndef");
        s.feed("jU");
        assert_eq!(s.text(), "abc\ndef");
    }

    #[test]
    fn replay_u_is_one_undoable_step() {
        // `u` after `U` undoes the whole `U` at once...
        let mut s = st("abc");
        s.feed("xUu");
        assert_eq!(s.text(), "bc");
        // ...and `<C-R>` redoes it.
        let mut s = st("abc");
        s.feed("xUu<C-R>");
        assert_eq!(s.text(), "abc");
        // A further `u` then steps into the edits before the `U`,
        // one original change at a time.
        let mut s = st("abcde");
        s.feed("xxUuu");
        assert_eq!(s.text(), "bcde");
        // After `u` already undid the edit, `U` has nothing to
        // walk and must not disturb the redo stack.
        let mut s = st("abc");
        s.feed("xuU<C-R>");
        assert_eq!(s.text(), "bc");
        // Repeated `U` with no intervening change: the line is
        // already at its pre-run text, so it stays a no-op here
        // (Vim toggles instead; see `do_undo_line`).
        let mut s = st("abc");
        s.feed("xUU");
        assert_eq!(s.text(), "abc");
    }

    #[test]
    fn replay_u_noop_when_latest_change_spans_lines() {
        // Vim: `U` only works when the line was not changed by a
        // command that changes other lines too.
        let mut s = st("abc\ndef\nghi");
        s.feed("ddU");
        assert_eq!(s.text(), "def\nghi");
        let mut s = st("abc\ndef");
        s.feed("JU");
        assert_eq!(s.text(), "abc def");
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
    fn macro_insert_playback_replays_functionally_at_scale() {
        // Regression tripwire for #375: a macro that enters Insert,
        // types one char and leaves (`qa iy<Esc> q`) played back
        // hundreds of times must insert exactly one `y` per play at
        // the cursor. Before the in-place insert fixes each play
        // rebuilt the whole buffer via `Vec<char>` (O(n) alloc per
        // key, O(k·n) per burst); the functional result here is the
        // pin, kept at a size that stays fast in debug builds.
        let original = "a".repeat(2_000);
        let mut s = VimState::new(&original);
        let plays = 1_000usize;
        s.feed("qaiy<Esc>q"); // the recorded keys execute once while recording
        s.feed(&"@a".repeat(plays));
        let expected = format!("{}{original}", "y".repeat(plays + 1));
        assert_eq!(s.text(), expected);
    }

    #[test]
    fn self_playing_macro_terminates_at_depth_cap() {
        // `qa@aq` records @a into a and plays it back while recording;
        // before the depth cap this nested play_macro until the stack
        // overflowed and aborted the process.
        let mut s = st("hello world");
        let effects = s.feed("qa@aq");
        assert_eq!(s.text(), "hello world");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("recursive"))),
            "depth cap should report recursion: {effects:?}"
        );
        // The recorded macro still self-plays on a later top-level
        // feed and must terminate the same way.
        let effects = s.feed("@a");
        assert_eq!(s.text(), "hello world");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("recursive"))),
            "{effects:?}"
        );
    }

    #[test]
    fn mutually_recursive_macros_terminate_at_depth_cap() {
        let mut s = st("hello world");
        s.feed("qa@bq"); // a := @b
        s.feed("qb@aq"); // b := @a
        let effects = s.feed("@a");
        assert_eq!(s.text(), "hello world");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("recursive"))),
            "{effects:?}"
        );
    }

    #[test]
    fn branching_self_playing_macro_is_bounded_per_feed() {
        // Fuzz-found (#494): `qa.<Esc>@a.a@a<Esc>@a` records a macro
        // whose playback branches (`@a` twice per level, dot-repeat
        // replaying insert entries). Depth caps bound nesting but
        // total expansions were exponential inside the 100k key
        // budget: ~4.7k E223 messages, text grown 1 -> 28k chars by
        // replayed insert entries, and the O(text) insert-entry
        // collect per replay made one feed exceed a 10s timeout
        // under ASan. The shared per-feed expansion budget bounds
        // total work across macro/dot/mapping expansions.
        let mut s = st("x");
        let effects = s.feed("qa.<Esc>@a.a@a<Esc>@a");
        assert!(
            s.text().chars().count() <= 4096,
            "branching playback grew text unboundedly: {} chars",
            s.text().chars().count()
        );
        assert!(
            effects.len() <= 600,
            "branching playback emitted unbounded effects: {}",
            effects.len()
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E223"))),
            "expected a recursion report: {effects:?}"
        );

        // The pure branching form (no dot/insert interplay) is
        // bounded the same way, and a fresh feed gets a fresh
        // budget (legitimate playback still works afterwards).
        let mut s = st("x");
        let effects = s.feed("qa.<Esc>@a@a");
        assert!(effects.len() <= 600, "effects: {}", effects.len());

        let mut s = st("xy");
        let effects = s.feed("qa.xq@a");
        assert_eq!(s.text(), "");
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E223"))),
            "fresh feed must not inherit the capped budget: {effects:?}"
        );
    }

    #[test]
    fn rebuffering_mapping_pingpong_is_bounded() {
        // Fuzz-found (#675): a corrupted ideavimrc line
        // `nmap <leader> <leader>nmap [d <Action>(…)` makes <Space>
        // itself a recursive mapping whose RHS re-buffers <Space>.
        // With another <leader> mapping keeping <Space> a mapping
        // prefix, each arriving key executed the buffered mapping,
        // re-buffered it, and reprocessed the key via unbounded
        // feed_mapped tail recursion — mapping_depth resets between
        // rounds so no cap trips, the stack overflows under ASan,
        // and text grew by ~33k chars per feed. feed_mapped now
        // loops with a bounded round count and reports E223.
        let mut s = st("fn main() { let x = 1; }\nsecond line \"quoted\"");
        s.load_ideavimrc(
            "let mapleader = \" \"\n\
             nmap <leader>x y\n\
             nmap <leader> <leader>nmap [d <Action>(GotoPreviousError)\n",
        );
        let effects = s.feed(" ff");
        let chars = s.text().chars().count();
        assert!(
            chars <= 4096,
            "ping-pong mapping grew text unboundedly: {chars} chars"
        );
        // Bound recalibrated for #801 (was <= 600, observed 503):
        // bypassing pending_bracket makes the `[d` inside the
        // corrupted RHS consume `d` literally as a bracket second
        // char instead of buffering it as a mapping prefix, so
        // more bounded feed_mapped rounds emit effects before the
        // E223/round caps trip — observed deterministically 1497
        // effects for this fixed 3-char feed, text still <= 4096
        // chars above. The caps, not this number, are the safety
        // property; 1600 leaves headroom for the exact count
        // while still failing on the original unbounded blowup
        // (tens of thousands).
        assert!(
            effects.len() <= 1600,
            "ping-pong mapping emitted unbounded effects: {}",
            effects.len()
        );
        // The engine is still usable afterwards (no wedged buffer
        // or stuck pending state that panics on the next feed).
        let _ = s.feed("dw");
        assert!(s.cursor() <= s.text().chars().count() + 1);
    }

    #[test]
    fn nested_macro_playback_still_works() {
        // Recording executes keys, so the recordings themselves
        // delete: b records x (deletes a), a records @b@b (deletes
        // b, c), and playback of a then deletes d, e.
        let mut s = st("abcdef");
        s.feed("qbxq"); // b := x
        s.feed("qa@b@bq"); // a := @b@b
        assert_eq!(s.text(), "def");
        s.feed("@a");
        assert_eq!(s.text(), "f");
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
        let mut s = stp("x = \"hello\" + 'world' end");
        s.set_cursor(6);
        s.feed("diq");
        assert_eq!(s.text(), "x = \"\" + 'world' end");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "hello"
        );
        // Between pairs, `iq` takes the nearest forward pair.
        let mut s = stp("x = \"hello\" + 'world' end");
        s.set_cursor(12);
        s.feed("diq");
        assert_eq!(s.text(), "x = \"hello\" + '' end");
        // `ib` picks the innermost bracket pair of any type.
        let mut s = stp("cfg = {key: [1, 2], other: 3}");
        s.set_cursor(16);
        s.feed("dib");
        assert_eq!(s.text(), "cfg = {key: [], other: 3}");
        assert_eq!(
            s.registers().get(RegisterName::Unnamed).unwrap().text,
            "1, 2"
        );
        // Visual `iq` selects without an operator.
        let mut s = stp("run `make build` now");
        s.set_cursor(6);
        s.feed("viq");
        assert_eq!(s.mode(), crate::Mode::Visual);
        assert_eq!(s.visual_selections(), vec![5..15]);
        s.feed("d");
        assert_eq!(s.text(), "run `` now");
    }

    #[test]
    fn replay_surround() {
        // `ys{motion}{char}` with text objects, motions and counts.
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        s.feed("ysiw\"");
        assert_eq!(s.text(), "say \"hello\" there friend");
        assert_eq!(s.cursor(), 5);
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        s.feed("ys2w\"");
        assert_eq!(s.text(), "say \"hello there\" friend");
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        s.feed("2ysw\"");
        assert_eq!(s.text(), "say \"hello there\" friend");
        // Opening-bracket targets pad with spaces.
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        s.feed("ysiw(");
        assert_eq!(s.text(), "say ( hello ) there friend");
        assert_eq!(s.cursor(), 6);
        // `yss` surrounds the whole line.
        let mut s = stp("say hello there friend");
        s.feed("yss\"");
        assert_eq!(s.text(), "\"say hello there friend\"");
        assert_eq!(s.cursor(), 1);
        // `ds` removes the pair and tracks the cursor character.
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("ds\"");
        assert_eq!(s.text(), "say hello there");
        assert_eq!(s.cursor(), 4);
        let mut s = stp("f(a, (b, c), d)");
        s.set_cursor(6);
        s.feed("ds(");
        assert_eq!(s.text(), "f(a, b, c, d)");
        assert_eq!(s.cursor(), 5);
        // Dot-repeat replays `ds`.
        let mut s = stp("say \"hello\" there\nsay \"hi\" there");
        s.set_cursor(5);
        s.feed("ds\"");
        s.feed("j.");
        assert_eq!(s.text(), "say hello there\nsay hi there");
        // `cs` swaps delimiters, padding per the new target.
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("cs\"'");
        assert_eq!(s.text(), "say 'hello' there");
        assert_eq!(s.cursor(), 5);
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("cs\"(");
        assert_eq!(s.text(), "say ( hello ) there");
        assert_eq!(s.cursor(), 6);
        // `gsa`/`gsd`/`gsr` aliases (Will's config).
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        s.feed("gsaiw\"");
        assert_eq!(s.text(), "say \"hello\" there friend");
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("gsd\"");
        assert_eq!(s.text(), "say hello there");
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("gsr\")");
        assert_eq!(s.text(), "say (hello) there");
        // Visual `S` and `gsa` wrap the selection.
        let mut s = stp("say hello there");
        s.set_cursor(4);
        s.feed("vllS\"");
        assert_eq!(s.text(), "say \"hel\"lo there");
        assert_eq!(s.cursor(), 5);
        assert_eq!(s.mode(), crate::Mode::Normal);
        let mut s = stp("say hello there");
        s.set_cursor(4);
        s.feed("vllgsa\"");
        assert_eq!(s.text(), "say \"hel\"lo there");
        // Visual-line `S` wraps each line and parks at line start.
        let mut s = stp("one\ntwo");
        s.feed("VjS\"");
        assert_eq!(s.text(), "\"one\"\n\"two\"");
        assert_eq!(s.cursor(), 0);
        // Esc cancels a pending surround without edits.
        let mut s = stp("say \"hello\" there");
        s.set_cursor(5);
        s.feed("ds<Esc>");
        assert_eq!(s.text(), "say \"hello\" there");
        assert_eq!(s.cursor(), 5);
        // `ds` with no pair around is a no-op.
        let mut s = stp("say hello there");
        s.set_cursor(5);
        s.feed("ds\"");
        assert_eq!(s.text(), "say hello there");
    }

    #[test]
    fn replay_surround_tag_typed_path() {
        // Issue #630: on the built-in operator path (`set surround`
        // with no `<Plug>` mappings) `t` after the motion used to
        // wrap with a literal `t` pair and mangle the rest of the
        // feed. The whole gesture in a single feed must read the
        // tag (including attributes) up to `>`, like split feeds do.
        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        let effects = s.feed(concat!("ysiw", "t", "span>"));
        assert!(messages_of(&effects).is_empty(), "{effects:?}");
        assert_eq!(s.text(), "say <span>hello</span> there friend");
        assert_eq!(s.cursor(), 10, "cursor parks on the first content char");
        assert_eq!(s.mode(), crate::Mode::Normal);

        let mut s = stp("say hello there friend");
        s.set_cursor(4);
        let effects = s.feed(concat!("ysiw", "t", "span class=\"x\">"));
        assert!(messages_of(&effects).is_empty(), "{effects:?}");
        assert_eq!(s.text(), "say <span class=\"x\">hello</span> there friend");
        assert_eq!(s.cursor(), 20, "cursor parks on the first content char");

        // Split feeds reach the same result.
        let mut s = stp("hello world");
        s.feed("ysiw");
        s.feed("tspan>");
        assert_eq!(s.text(), "<span>hello</span> world");

        // `cs{old}t{tag}>` and `cst{tag}>` (old target is a tag).
        let mut s = stp("\"hi\" ok");
        s.set_cursor(1);
        s.feed(concat!("cs\"t", "span class=\"x\">"));
        assert_eq!(s.text(), "<span class=\"x\">hi</span> ok");
        assert_eq!(s.cursor(), 16);
        let mut s = stp("<div>hi</div> ok");
        s.set_cursor(6);
        s.feed(concat!("cst", "span>"));
        assert_eq!(s.text(), "<span>hi</span> ok");
        assert_eq!(s.cursor(), 7);

        // `dst` deletes a tag pair (attributed opener included).
        let mut s = stp("<div>hi</div> ok");
        s.set_cursor(6);
        s.feed("dst");
        assert_eq!(s.text(), "hi ok");
        assert_eq!(s.cursor(), 1);
        let mut s = stp("<span class=\"x\">hi</span> ok");
        s.set_cursor(17);
        s.feed("dst");
        assert_eq!(s.text(), "hi ok");

        // Visual `S{t}` (typed path) collects the tag input too.
        let mut s = stp("hello world");
        let effects = s.feed(concat!("viwSt", "span class=\"x\">"));
        assert!(messages_of(&effects).is_empty(), "{effects:?}");
        assert_eq!(s.text(), "<span class=\"x\">hello</span> world");
        assert_eq!(s.mode(), crate::Mode::Normal);

        // Dot-repeat replays the typed tag gesture.
        let mut s = stp("hello world\nfoo bar baz");
        s.feed(concat!("ysiw", "t", "span>"));
        assert_eq!(s.text(), "<span>hello</span> world\nfoo bar baz");
        s.feed("j.");
        assert_eq!(
            s.text(),
            "<span>hello</span> world\nfoo <span>bar</span> baz"
        );

        // An invalid tag input is refused without touching the text.
        let mut s = stp("hello world");
        let effects = s.feed("ysiwtoops<>");
        assert_eq!(messages_of(&effects), vec!["Invalid tag name: oops<"]);
        assert_eq!(s.text(), "hello world");
        assert_eq!(s.mode(), crate::Mode::Normal);

        // Esc cancels a pending tag without edits.
        let mut s = stp("hello world");
        s.feed(concat!("ysiw", "t", "span<Esc>"));
        assert_eq!(s.text(), "hello world");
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

    #[test]
    fn dot_replays_literal_angle_bracket_insert_text() {
        // Typed literally in Insert: `<` must not become `<Esc>`
        // on dot-replay (the recorded notation is reparsed).
        let mut s = st("hello world\nfoo bar baz");
        s.feed("ciw");
        s.feed("<lt>Esc>xx");
        s.feed("<Esc>");
        assert_eq!(s.text(), "<Esc>xx world\nfoo bar baz");
        s.feed("j.");
        assert_eq!(s.text(), "<Esc>xx world\nfoo <Esc>xx baz");
    }

    #[test]
    fn dot_repeat_nesting_is_capped() {
        // Regression (#382, found by the capi_vim fuzz target): a
        // change recorded as `s` + typed `.` insert text, replayed
        // on an empty line. There `s` no-ops (never re-enters
        // insert mode or overwrites last_change), so the replayed
        // `.` dispatches dot-repeat again — unbounded recursion
        // overflowed the stack before the depth cap.
        let mut s = st("x\n\ny");
        s.feed("s.<Esc>");
        assert_eq!(s.text(), ".\n\ny");
        let effects = s.feed("j.");
        assert_eq!(
            s.text(),
            ".\n\ny",
            "replay on the empty line changes nothing"
        );
        assert_eq!(s.mode(), crate::Mode::Normal);
        assert!(
            effects.iter().any(|e| matches!(
                e,
                VimEffect::Message(m) if m.contains("E223: recursive dot-repeat")
            )),
            "expected the depth-cap message, got {effects:?}"
        );
        // Ordinary dot-repeat still works afterwards.
        let mut s = st("one two three");
        s.feed("dw");
        s.feed(".");
        assert_eq!(s.text(), "three");
    }

    #[test]
    fn huge_counts_saturate_instead_of_overflowing() {
        // Counts saturate at parse time, so ~20 digits yield
        // usize::MAX; every consumer must saturate/clamp, never
        // overflow (debug panic) or wrap (release wrong range).
        const HUGE: &str = "99999999999999999999999";

        let mut s = st("hello world");
        s.set_cursor(5);
        s.feed(&format!("{HUGE}x"));
        assert_eq!(s.text(), "hello");

        let mut a = st("one\ntwo\nthree\nfour");
        a.set_cursor(8);
        a.feed(&format!("{HUGE}dd"));
        let mut b = st("one\ntwo\nthree\nfour");
        b.set_cursor(8);
        b.feed("2dd");
        assert_eq!(a.text(), b.text());

        let mut s = st("one\ntwo\nthree");
        s.feed(&format!("{HUGE}J"));
        assert_eq!(s.text(), "one two three");

        let mut s = st("abc");
        s.feed(&format!("{HUGE}rx"));
        assert_eq!(s.text(), "abc");

        let mut s = st("abc");
        s.feed(&format!("{HUGE}~"));
        assert_eq!(s.text(), "ABC");

        let mut s = st("say \"hi\" there");
        s.set_cursor(5);
        s.feed(&format!("{HUGE}di\""));
        assert_eq!(s.text(), "say \"\" there");

        let mut s = st("l1\nl2\nl3");
        s.feed(&format!("{HUGE}<C-D>"));
        assert!(s.cursor() <= s.text().len());

        let mut s = st("");
        s.feed(&format!("{HUGE}iab<Esc>"));
        assert!(s.text().len() <= 4 * 1024 * 1024 + 2);
        assert!(s.text().starts_with("ab"));

        let mut s = st("one\ntwo\nthree");
        s.feed(":.+9223372036854775807+1<CR>");
        assert_eq!(s.text(), "one\ntwo\nthree");

        let mut s = st("");
        s.feed("5gg");
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn shiftwidth_is_clamped() {
        let mut s = st("x");
        s.set_shiftwidth(usize::MAX);
        s.feed(">>");
        assert_eq!(s.text().len(), 1025);
        assert!(s.text().ends_with('x'));
    }

    #[test]
    fn gf_opens_file_under_cursor() {
        // Issue #531: `gf` on `Main.java` in running text emits a
        // path-carrying OpenFile effect (previously: silence).
        let mut s = st("see Main.java here");
        s.feed("w");
        let effects = s.feed("gf");
        assert_eq!(
            effects,
            vec![VimEffect::OpenFile {
                path: "Main.java".to_string(),
                raw: "Main.java".to_string(),
            }]
        );
        assert_eq!(s.text(), "see Main.java here");
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn gf_resolves_against_current_file_dir() {
        let mut s = st("open Helper.java now");
        s.set_filename("/aoc/src/Day01.java");
        s.feed("w");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "/aoc/src/Helper.java".to_string(),
                raw: "Helper.java".to_string(),
            }]
        );
    }

    #[test]
    fn gf_resolves_dotdot_against_current_dir() {
        let mut s = st("../shared/Input.java is input");
        s.set_filename("/aoc/src/Day01.java");
        // Cursor starts on the `.` of `../…`.
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "/aoc/shared/Input.java".to_string(),
                raw: "../shared/Input.java".to_string(),
            }]
        );
    }

    #[test]
    fn gf_falls_back_to_workspace_root() {
        let mut s = st("read inputs/day15.txt");
        s.set_workspace_root("/aoc");
        assert_eq!(s.workspace_root(), Some("/aoc"));
        s.feed("w");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "/aoc/inputs/day15.txt".to_string(),
                raw: "inputs/day15.txt".to_string(),
            }]
        );
        // An empty root clears it; the raw name passes through
        // (with `./` stripped by normalisation).
        s.set_workspace_root("");
        assert_eq!(s.workspace_root(), None);
        let mut s = st("./inputs/day15.txt");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "inputs/day15.txt".to_string(),
                raw: "./inputs/day15.txt".to_string(),
            }]
        );
    }

    #[test]
    fn gf_current_file_without_dir_uses_workspace_root() {
        // `build.gradle` (no directory component) + a mention of a
        // project-relative path: the workspace root wins.
        let mut s = st("src/Day01.java is main");
        s.set_filename("build.gradle");
        s.set_workspace_root("/aoc");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "/aoc/src/Day01.java".to_string(),
                raw: "src/Day01.java".to_string(),
            }]
        );
    }

    #[test]
    fn gf_absolute_and_tilde_names() {
        // Absolute names normalise in place…
        let mut s = st("/aoc/src/../Day.java");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "/aoc/Day.java".to_string(),
                raw: "/aoc/src/../Day.java".to_string(),
            }]
        );
        // …and `~/…` passes through for the shell to expand.
        let mut s = st("~/notes.txt");
        s.set_filename("/aoc/Day01.java");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "~/notes.txt".to_string(),
                raw: "~/notes.txt".to_string(),
            }]
        );
    }

    #[test]
    fn gf_without_file_under_cursor_says_e447() {
        // On punctuation/whitespace (and in an empty buffer) `gf`
        // reports Vim's E447 instead of silently doing nothing.
        let mut s = st("hello (world)");
        s.feed("f(");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::Message(
                "E447: Can't find file under cursor".to_string()
            )]
        );
        let mut s = st("");
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::Message(
                "E447: Can't find file under cursor".to_string()
            )]
        );
    }

    #[test]
    fn gf_is_not_an_operator_motion_and_gf_capital_works() {
        // `dgf` cancels (no deletion, no OpenFile)…
        let mut s = st("see Main.java here");
        s.feed("w");
        let effects = s.feed("dgf");
        assert_eq!(s.text(), "see Main.java here");
        assert!(effects.is_empty(), "got {effects:?}");
        // …`gF` opens like `gf`, and a count is accepted.
        assert_eq!(
            s.feed("2gF"),
            vec![VimEffect::OpenFile {
                path: "Main.java".to_string(),
                raw: "Main.java".to_string(),
            }]
        );
    }

    #[test]
    fn gf_in_visual_exits_visual_and_opens() {
        let mut s = st("see Main.java here");
        s.feed("w");
        s.feed("v");
        assert_eq!(s.mode(), crate::Mode::Visual);
        assert_eq!(
            s.feed("gf"),
            vec![VimEffect::OpenFile {
                path: "Main.java".to_string(),
                raw: "Main.java".to_string(),
            }]
        );
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn gx_opens_https_url_mid_span() {
        // Issue #740: `gx` with the cursor in the middle of an
        // `https://…` span emits the whole URL as an OpenUrl
        // effect (previously: silence).
        let mut s = st("go https://example.com/day1 end");
        s.feed("w");
        s.feed("10l");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenUrl {
                url: "https://example.com/day1".to_string(),
            }]
        );
        assert_eq!(s.text(), "go https://example.com/day1 end");
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn gx_url_span_stops_at_brackets_and_sentence_punctuation() {
        // Quotes/brackets delimit the span and a trailing `.`
        // is sentence punctuation, not part of the URL.
        let mut s = st("(https://example.com/day1)");
        s.feed("l");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenUrl {
                url: "https://example.com/day1".to_string(),
            }]
        );
        let mut s = st("see https://example.com/day1.");
        s.feed("w");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenUrl {
                url: "https://example.com/day1".to_string(),
            }]
        );
        // `file://` is a URL scheme too, not an OpenFile.
        let mut s = st("file:///tmp/Day1.java");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenUrl {
                url: "file:///tmp/Day1.java".to_string(),
            }]
        );
    }

    #[test]
    fn gx_opens_file_under_cursor_like_gf() {
        // Issue #740: `gx` on a file name reuses the `gf`
        // OpenFile channel, resolved against the current file's
        // directory the same way.
        let mut s = st("see Day1.java here");
        s.set_filename("/aoc/src/Main.java");
        s.feed("w");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenFile {
                path: "/aoc/src/Day1.java".to_string(),
                raw: "Day1.java".to_string(),
            }]
        );
        assert_eq!(s.text(), "see Day1.java here");
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn gx_on_plain_word_is_a_noop_message() {
        // A plain word is neither a URL nor a file-like name:
        // no open effect, just the no-op message (and nothing
        // changes). Punctuation and an empty buffer agree.
        let mut s = st("hello world");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::Message(
                "No URL or file under cursor".to_string()
            )]
        );
        assert_eq!(s.text(), "hello world");
        assert_eq!(s.cursor(), 0);
        assert_eq!(s.mode(), crate::Mode::Normal);
        let mut s = st("hello (world)");
        s.feed("f(");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::Message(
                "No URL or file under cursor".to_string()
            )]
        );
        let mut s = st("");
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::Message(
                "No URL or file under cursor".to_string()
            )]
        );
    }

    #[test]
    fn gx_is_not_an_operator_motion_and_count_works() {
        // `dgx` cancels (no deletion, no OpenUrl), like `dgf`…
        let mut s = st("go https://example.com/day1 end");
        s.feed("w");
        let effects = s.feed("dgx");
        assert_eq!(s.text(), "go https://example.com/day1 end");
        assert!(effects.is_empty(), "got {effects:?}");
        // …and a count is accepted, like `2gF`.
        assert_eq!(
            s.feed("2gx"),
            vec![VimEffect::OpenUrl {
                url: "https://example.com/day1".to_string(),
            }]
        );
    }

    #[test]
    fn gx_in_visual_exits_visual_and_opens() {
        let mut s = st("go https://example.com/day1 end");
        s.feed("w");
        s.feed("v");
        assert_eq!(s.mode(), crate::Mode::Visual);
        assert_eq!(
            s.feed("gx"),
            vec![VimEffect::OpenUrl {
                url: "https://example.com/day1".to_string(),
            }]
        );
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn filename_derives_shiftwidth_from_language() {
        // Java/Gradle indent 4 (the Advent of Code day-in-the-life:
        // `>>` on a fresh DayNN.java must not insert Vim's 8).
        let mut s = st("int x;");
        s.set_filename("src/main/java/Day01.java");
        assert_eq!(s.shiftwidth(), 4);
        s.feed(">>");
        assert_eq!(s.text(), "    int x;");
        s.feed("<<");
        assert_eq!(s.text(), "int x;");

        let mut s = st("plugins {}");
        s.set_filename("build.gradle");
        assert_eq!(s.shiftwidth(), 4);

        // TypeScript-family files indent 2.
        let mut s = st("x");
        s.set_filename("Component.tsx");
        assert_eq!(s.shiftwidth(), 2);

        // Unknown extensions keep the current width (default 8).
        let mut s = st("x");
        s.set_filename("notes.txt");
        assert_eq!(s.shiftwidth(), 8);
        s.feed(">>");
        assert_eq!(s.text(), "        x");
    }

    #[test]
    fn explicit_shiftwidth_wins_over_filename_derivation() {
        // An API choice made before the file name lands survives.
        let mut s = st("int x;");
        s.set_shiftwidth(2);
        s.set_filename("Day01.java");
        assert_eq!(s.shiftwidth(), 2);

        // An ideavimrc choice survives too (the shell loads the
        // shipped rc, then sets the file name).
        let mut s = st("int x;");
        s.load_ideavimrc("set shiftwidth=3\n");
        s.set_filename("Day01.java");
        assert_eq!(s.shiftwidth(), 3);
        s.feed(">>");
        assert_eq!(s.text(), "   int x;");

        // A runtime `:set` after derivation wins, and a later
        // unrelated `:set` does not reset the width to the
        // options default.
        let mut s = st("int x;");
        s.set_filename("Day01.java");
        s.feed(":set shiftwidth=6<CR>");
        assert_eq!(s.shiftwidth(), 6);
        s.feed(":set number<CR>");
        assert_eq!(s.shiftwidth(), 6);
        s.feed(">>");
        assert_eq!(s.text(), "      int x;");
    }

    #[test]
    fn derived_shiftwidth_survives_unrelated_set() {
        let mut s = st("int x;");
        s.set_filename("Day01.java");
        s.feed(":set number<CR>");
        assert_eq!(s.shiftwidth(), 4);
        s.feed(">>");
        assert_eq!(s.text(), "    int x;");
    }

    #[test]
    fn newline_below_after_opener_gains_one_shiftwidth_595() {
        // The issue probe: `3Go` after the method opener in a Java
        // file opens the body line at 8 spaces (the method line's
        // 4 + one filename-derived shiftwidth), not the legacy
        // copy-indent of 4.
        let mut s = st(
            "class Day15 {\n\n    static long solve(String data) {\n        return 0;\n    }\n}",
        );
        s.set_filename("Day15.java");
        assert_eq!(s.shiftwidth(), 4);
        s.feed("3GoX<Esc>");
        assert_eq!(
            s.text(),
            "class Day15 {\n\n    static long solve(String data) {\n        X\n        return 0;\n    }\n}"
        );
        assert_eq!(s.cursor(), s.text().find("        X").unwrap() + 8);

        // `[`/`(` openers gain a level too (the editor's rules via
        // `suggest_indent`, not a Java-only special case).
        let mut s = st("let xs = vec![");
        s.set_filename("main.rs");
        s.feed("oX<Esc>");
        assert_eq!(s.text(), "let xs = vec![\n    X");

        // An explicit shiftwidth wins over the filename-derived
        // one as the gained level (4 + 2 here).
        let mut s = st("    static long solve(String data) {");
        s.set_shiftwidth(2);
        s.set_filename("Day15.java");
        s.feed("oX<Esc>");
        assert_eq!(s.text(), "    static long solve(String data) {\n      X");

        // A tab-indented file gains a tab, not trailing spaces
        // (`suggest_indent`'s homogeneous-indent rule, #344).
        let mut s = st("\tclass Day15 {\n\t\tstatic long solve(String data) {");
        s.set_filename("Day15.java");
        s.feed("joX<Esc>");
        assert_eq!(
            s.text(),
            "\tclass Day15 {\n\t\tstatic long solve(String data) {\n\t\t\tX"
        );
    }

    #[test]
    fn newline_above_indents_from_line_above_595() {
        let java =
            "class Day15 {\n    static long solve(String data) {\n        return 0;\n    }\n}";
        // `O` on the method line (above it: the class opener)
        // opens at class-body level, 4 spaces.
        let mut s = st(java);
        s.set_filename("Day15.java");
        s.feed("2GOX<Esc>");
        assert_eq!(
            s.text(),
            "class Day15 {\n    X\n    static long solve(String data) {\n        return 0;\n    }\n}"
        );
        // `O` on the closer line opens at body level (8), from the
        // previous statement line — the closer stays on the line
        // below, so it must not dedent the new line.
        let mut s = st(java);
        s.set_filename("Day15.java");
        s.feed("4GOX<Esc>");
        assert_eq!(
            s.text(),
            "class Day15 {\n    static long solve(String data) {\n        return 0;\n        X\n    }\n}"
        );
        // On the first line there is no line above: the legacy
        // copy-indent of the current line stands.
        let mut s = st("    static long solve(String data) {\n        return 0;\n    }");
        s.set_filename("Day15.java");
        s.feed("OX<Esc>");
        assert_eq!(
            s.text(),
            "    X\n    static long solve(String data) {\n        return 0;\n    }"
        );
    }

    #[test]
    fn insert_enter_splits_and_indents_like_editor_595() {
        // After an opener: +1 level.
        let mut s = st("    static long solve(String data) {");
        s.set_filename("Day15.java");
        s.feed("A<CR>X<Esc>");
        assert_eq!(s.text(), "    static long solve(String data) {\n        X");

        // Closer-first remainder: the `}` that follows the split
        // dedents the new line back to the opener line's level
        // (4), not the body level (8).
        let text = "    static long solve(String data) {}";
        let mut s = st(text);
        s.set_filename("Day15.java");
        s.set_cursor(text.find('}').unwrap());
        s.feed("i<CR>");
        assert_eq!(s.text(), "    static long solve(String data) {\n    }");
        assert_eq!(s.cursor(), s.text().find("\n    }").unwrap() + 5);

        // A plain mid-line split copies the line's indent.
        let text = "    hello world";
        let mut s = st(text);
        s.set_filename("Day15.java");
        s.set_cursor(text.find('w').unwrap());
        s.feed("i<CR>");
        assert_eq!(s.text(), "    hello \n    world");

        // Python block colon (editor rule reused, not just
        // brackets): +1 level after `def f():`.
        let mut s = st("def f():");
        s.set_filename("main.py");
        s.feed("A<CR>X<Esc>");
        assert_eq!(s.text(), "def f():\n    X");

        // CRLF: the smart break opens a CRLF line (#639 style).
        let mut s = st("    static long solve(String data) {\r\n        return 0;\r\n    }\r\n");
        s.set_filename("Day15.java");
        s.feed("A<CR>X<Esc>");
        assert_eq!(
            s.text(),
            "    static long solve(String data) {\r\n        X\r\n        return 0;\r\n    }\r\n"
        );
    }

    #[test]
    fn newline_indent_plain_line_copies_and_plain_file_unchanged_595() {
        // Plain statement line in a code file: still copies indent.
        let mut s = st("    static long x;\n    static long y;");
        s.set_filename("Day15.java");
        s.feed("oX<Esc>");
        assert_eq!(s.text(), "    static long x;\n    X\n    static long y;");

        // Unknown extension: no detected language, so `o` keeps
        // the legacy copy-indent (no +shiftwidth after `{`).
        let mut s = st("    if (x) {");
        s.set_filename("notes.txt");
        s.feed("oX<Esc>");
        assert_eq!(s.text(), "    if (x) {\n    X");

        // No file name at all: same legacy copy-indent.
        let mut s = st("    if (x) {");
        s.feed("oX<Esc>");
        assert_eq!(s.text(), "    if (x) {\n    X");

        // Plain file insert `<CR>` after an opener: the legacy
        // bare break, with no indent inserted.
        let text = "foo {bar}";
        let mut s = st(text);
        s.set_filename("notes.txt");
        s.set_cursor(text.find('{').unwrap() + 1);
        s.feed("i<CR>");
        assert_eq!(s.text(), "foo {\nbar}");
    }

    #[test]
    fn bracket_object_count_beyond_depth_clamps() {
        // Vim clamps to the outermost pair instead of cancelling.
        let mut s = st("f(a, b) g");
        s.set_cursor(3);
        s.feed("d2i(");
        assert_eq!(s.text(), "f() g");
        let mut s = st("f(a, b) g");
        s.set_cursor(3);
        s.feed("d5i(");
        assert_eq!(s.text(), "f() g");
    }

    #[test]
    fn visual_put_on_empty_buffer_does_not_panic() {
        let mut s = st("");
        s.feed("vp");
        assert_eq!(s.text(), "");
        let mut s = st("abc\n");
        s.set_cursor(4);
        s.feed("vp");
        assert_eq!(s.text(), "abc\n");
        // Selections handed to the editor stay in bounds.
        let mut s = st("");
        s.feed("v");
        let selections = s.visual_selections();
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0], 0..0);
    }

    #[test]
    fn arrow_keys_move_in_normal_with_counts_and_operators() {
        let mut s = st("one\ntwo\nthree");
        s.feed("<Down><Down>");
        assert_eq!(s.cursor(), 8);
        s.feed("2<Up>");
        assert_eq!(s.cursor(), 0);
        // Operator + arrow deletes like the motion char.
        let mut s = st("hello world");
        s.feed("d<Right>");
        assert_eq!(s.text(), "ello world");
        // Home/End are 0/$ motions in Normal.
        let mut s = st("hello world");
        s.feed("$<Home>");
        assert_eq!(s.cursor(), 0);
        s.feed("<End>");
        assert_eq!(s.cursor(), 10);
    }

    #[test]
    fn arrow_keys_extend_visual_selection() {
        let mut s = st("hello world");
        s.feed("v<Right><Right>");
        assert_eq!(s.mode(), crate::Mode::Visual);
        assert_eq!(s.visual_selections(), vec![0..3]);
        assert_eq!(s.cursor(), 2);
    }

    #[test]
    fn arrow_keys_in_insert_move_without_typing_or_leaving() {
        let mut s = st("ab\ncd");
        s.feed("i");
        assert_eq!(s.mode(), crate::Mode::Insert);
        s.feed("<Right><Right>");
        assert_eq!(s.cursor(), 2);
        s.feed("<Down>");
        assert_eq!(s.cursor(), 5);
        s.feed("X");
        assert_eq!(s.text(), "ab\ncdX");
        s.feed("<Home>Y<End>Z");
        assert_eq!(s.text(), "ab\nYcdXZ");
        assert_eq!(s.mode(), crate::Mode::Insert);
        s.feed("<Left><Left>");
        assert_eq!(s.cursor(), 6);
    }

    #[test]
    fn arrow_after_find_pending_cancels_instead_of_typing_a_motion() {
        let mut s = st("hello world");
        s.feed("f<Right>l");
        // The arrow cancelled the find; the following `l` is a plain
        // motion, so nothing was deleted and the cursor moved by one.
        assert_eq!(s.text(), "hello world");
        assert_eq!(s.cursor(), 1);
    }

    #[test]
    fn select_mode_arrows_extend_selection_instead_of_replacing() {
        let mut s = st("hello world");
        s.feed("gh");
        assert_eq!(s.mode(), crate::Mode::Select);
        s.feed("<Right><Right>");
        assert_eq!(s.mode(), crate::Mode::Select);
        assert_eq!(s.cursor(), 2);
        assert_eq!(s.visual_selections(), vec![0..3]);
        // Typing still replaces the selection.
        s.feed("H");
        assert_eq!(s.text(), "Hlo world");
    }

    #[test]
    fn notation_parses_arrows_home_end() {
        assert_eq!(
            parse_keys("<Left><Right><Up><Down><Home><End>"),
            vec![
                Key::Left,
                Key::Right,
                Key::Up,
                Key::Down,
                Key::Home,
                Key::End
            ]
        );
        assert_eq!(Key::Left.notation(), "<Left>");
        assert_eq!(Key::End.notation(), "<End>");
    }

    #[test]
    fn set_cursor_exact_allows_end_of_line_in_insert() {
        let mut s = st("ab\ncd");
        s.feed("i");
        s.set_cursor_exact(2);
        assert_eq!(s.cursor(), 2);
        s.feed("X");
        assert_eq!(s.text(), "abX\ncd");
        // Clamps to the buffer.
        s.set_cursor_exact(999);
        assert_eq!(s.cursor(), 6);
    }

    #[test]
    fn replace_text_keeps_insert_mode_and_drops_visual() {
        let mut s = st("hello");
        s.feed("viw");
        assert_eq!(s.mode(), crate::Mode::Visual);
        s.replace_text("bye world", 3);
        assert_eq!(s.text(), "bye world");
        assert_eq!(s.cursor(), 3);
        assert_eq!(s.mode(), crate::Mode::Normal);
        assert!(s.visual_selections().is_empty());
        assert!(s.modified());
        // Insert mode survives a shell-side edit (undo while typing).
        let mut s = st("hello");
        s.feed("i");
        s.replace_text("hallo", 1);
        assert_eq!(s.mode(), crate::Mode::Insert);
        s.feed("X");
        assert_eq!(s.text(), "hXallo");
    }

    #[test]
    fn marks_follow_text_when_lines_above_are_deleted() {
        // Regression (#575): marks used to be stale (line, col)
        // snapshots. Deleting line 1 must shift the mark on
        // 'target' up with its line, as in Vim.
        let mut s = st("l1\nl2\ntarget\nl4");
        s.feed("jjma");
        s.feed("ggdd");
        assert_eq!(s.text(), "l2\ntarget\nl4");
        s.feed("`a");
        assert_eq!(s.cursor(), 3, "mark followed 'target' to line 2");
        // Undo restores the deleted line; the mark follows back.
        s.feed("u");
        assert_eq!(s.text(), "l1\nl2\ntarget\nl4");
        s.feed("`a");
        assert_eq!(s.cursor(), 6, "mark followed 'target' back to line 3");
    }

    #[test]
    fn marks_follow_text_when_lines_are_inserted_above() {
        // Regression (#575): inserting a line above the mark shifts
        // it down with its text.
        let mut s = st("l1\ntarget\nl3");
        s.feed("jma");
        s.feed("ggOinserted<Esc>");
        assert_eq!(s.text(), "inserted\nl1\ntarget\nl3");
        s.feed("`a");
        assert_eq!(s.cursor(), 12, "mark followed 'target' to line 3");
    }

    #[test]
    fn mark_address_after_edit_uses_adjusted_line() {
        // Regression (#575): an ex mark address after an edit above
        // the mark resolves to the mark's adjusted line, so :'a,$d
        // deletes the marked line and below — not whatever line
        // now sits at the mark's stale number.
        let mut s = st("l1\nl2\ntarget\nl4");
        s.feed("jjma");
        s.feed("ggdd");
        s.feed("gg:'a,$d<CR>");
        assert_eq!(s.text(), "l2");
    }

    #[test]
    fn mark_at_replaced_char_stays_at_edit_start() {
        // Regression (#575): a mark inside a replaced region clamps
        // to the region start (now holding the replacement text).
        let mut s = st("abcd");
        s.feed("llma"); // mark on 'c' (offset 2)
        s.feed("rx");
        assert_eq!(s.text(), "abxd");
        s.feed("`a");
        assert_eq!(s.cursor(), 2);
    }

    #[test]
    fn marks_survive_multi_site_substitute() {
        // Regression (issue #634): `assign_text` used to diff a
        // `:%s/a/b/g` as one contiguous span and clamp every mark
        // inside it to the span start — a mark on the unchanged
        // middle line jumped to offset 0. Marks now map by line
        // structure, so the mark stays on its line/column.
        let mut s = st("ax\ntarget\nax");
        s.feed("jma"); // mark on 't' of "target" (offset 3)
        s.feed(":%s/a/b/g<CR>");
        assert_eq!(s.text(), "bx\ntbrget\nbx");
        s.feed("`a");
        assert_eq!(s.cursor(), 3, "mark stays on 't' after :%s/a/b/g");
        // Undo restores the text; the mark follows back.
        s.feed("u");
        assert_eq!(s.text(), "ax\ntarget\nax");
        s.feed("`a");
        assert_eq!(s.cursor(), 3);
    }

    #[test]
    fn marks_survive_multiline_case_operator() {
        // Regression (issue #634): case-changing several lines at
        // once goes through the same whole-text mark adjustment;
        // the mark must stay on its character, not clamp to the
        // region start.
        let mut s = st("abc\ndef\nghi");
        s.feed("jllma"); // mark on 'f' (offset 6)
        s.feed("ggVGU");
        assert_eq!(s.text(), "ABC\nDEF\nGHI");
        s.feed("`a");
        assert_eq!(s.cursor(), 6, "mark stays on 'F'");
    }

    #[test]
    fn marks_set_jump_and_context() {
        // `ma` on line 2 col 0; `'a` → first non-blank, `` `a `` →
        // exact column (Vim-probed).
        let mut s = st("l1\n  l2\nl3");
        s.feed("jma");
        s.feed("gg");
        s.feed("'a");
        assert_eq!(s.cursor(), 5); // line 2, first non-blank 'l'
        s.feed("gg");
        s.feed("`a");
        assert_eq!(s.cursor(), 3); // line 2, column 0
                                   // Unset mark: no move, no message.
        let mut s = st("l1\nl2");
        let fx = s.feed("'z");
        assert_eq!(s.cursor(), 0);
        assert!(fx.is_empty());
    }

    #[test]
    fn mark_operator_and_context_toggle() {
        // `d'a` is linewise inclusive (Vim-probed: lines 1-3 go).
        let mut s = st("l1\nl2\nl3\nl4");
        s.feed("jjma");
        s.feed("ggd'a");
        assert_eq!(s.text(), "l4");
        // `` d`a `` is exclusive forward (mark char survives).
        let mut s = st("abcd\nefgh\nijkl");
        s.feed("jllma");
        s.feed("ggd`a");
        assert_eq!(s.text(), "gh\nijkl");
        // Jump motions set the context mark; `''` toggles.
        let mut s = st("l1\nl2\nl3");
        s.feed("G");
        assert_eq!(s.cursor(), 6);
        s.feed("''");
        assert_eq!(s.cursor(), 0);
        s.feed("''");
        assert_eq!(s.cursor(), 6);
    }

    #[test]
    fn visual_colon_prefills_range_and_marks() {
        // Visual `:` applies to the selected lines only.
        let mut s = st("aa aa\nbb bb\ncc cc");
        s.feed("Vj:s/bb/XX/g<CR>");
        assert_eq!(s.text(), "aa aa\nXX XX\ncc cc");
        assert_eq!(s.mode(), crate::Mode::Normal);
        // The selection was recorded as `'<`/`'>` marks, reusable
        // from Normal mode afterwards.
        s.feed(":'<,'>s/XX/YY/g<CR>");
        assert_eq!(s.text(), "aa aa\nYY YY\ncc cc");
        // Escaping the cmdline returns to the visual selection.
        let mut s = st("aa\nbb");
        s.feed("Vj:");
        assert_eq!(s.ex_input(), Some("'<,'>"));
        assert_eq!(s.mode(), crate::Mode::VisualLine);
        s.feed("<Esc>");
        assert_eq!(s.mode(), crate::Mode::VisualLine);
        s.feed("<Esc>");
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    #[test]
    fn mark_address_in_ex_command() {
        let mut s = st("l1\nl2 target\nl3");
        s.feed("jma");
        s.feed("gg");
        s.feed(":'as/l2/L2/<CR>");
        assert_eq!(s.text(), "l1\nL2 target\nl3");
        assert_eq!(s.cursor(), 3); // mark line, first non-blank
                                   // Unset mark address surfaces E20 and changes nothing.
        let mut s = st("aa\nbb");
        let fx = s.feed(":'zs/bb/XX/<CR>");
        assert_eq!(s.text(), "aa\nbb");
        assert!(fx
            .iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m == "E20: Mark not set")));
    }

    #[test]
    fn pattern_address_in_ex_command() {
        // `:/three/` goes to the next line matching `three` below
        // the cursor line, first non-blank column (#421).
        let mut s = st("one\ntwo\nthree");
        s.feed(":/three/<CR>");
        assert_eq!(s.cursor(), 8);
        assert_eq!(s.mode(), crate::Mode::Normal);
        // A range substitutes on the found line only; the same text
        // on the cursor line is not part of the range.
        let mut s = st("two\ntwo\ntwo");
        s.feed(":/two/s/two/TWO/<CR>");
        assert_eq!(s.text(), "two\nTWO\ntwo");
        // No match at all surfaces E486 and changes nothing.
        let mut s = st("aa\nbb");
        let fx = s.feed(":/zzz/<CR>");
        assert_eq!(s.text(), "aa\nbb");
        assert!(fx
            .iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m == "E486: Pattern not found: zzz")));
    }

    #[test]
    fn global_resolves_range_before_setting_its_pattern_via_feed() {
        // Regression (#599), VimState-layer twin: the range
        // resolves against the preset @/ (bb -> line 2) before
        // the :g pattern (cc) replaces it, so nothing matches
        // and nothing is deleted.
        let mut s = st("aa x\nbb x\ncc x\ndd x");
        s.feed("/bb<CR>");
        s.feed("gg");
        s.feed("://g/cc/d<CR>");
        assert_eq!(s.text(), "aa x\nbb x\ncc x\ndd x");
    }

    #[test]
    fn global_delete_and_substitute_via_feed() {
        let mut s = st("foo1\nbar\nfoo2");
        s.feed(":g/foo/d<CR>");
        assert_eq!(s.text(), "bar");
        // The last `:d` wins the numbered register (Vim-probed).
        assert_eq!(
            s.registers.get(RegisterName::Numbered(1)).unwrap().text,
            "foo2"
        );
        let mut s = st("foo1\nbar\nfoo2");
        s.feed(":v/foo/d<CR>");
        assert_eq!(s.text(), "foo1\nfoo2");
        let mut s = st("foo1\nbar\nfoo2");
        s.feed(":g/foo/s/foo/FOO/g<CR>");
        assert_eq!(s.text(), "FOO1\nbar\nFOO2");
        // Typed range restricts candidates (probed: 1,2 only).
        let mut s = st("foo1\nfoo2\nfoo3");
        s.feed(":1,2g/foo/d<CR>");
        assert_eq!(s.text(), "foo3");
        // One undo restores the whole :g (single snapshot).
        let mut s = st("foo1\nbar\nfoo2");
        s.feed(":g/foo/d<CR>");
        s.feed("u");
        assert_eq!(s.text(), "foo1\nbar\nfoo2");
    }

    #[test]
    fn normal_command_ranges_via_feed() {
        // Bare :normal acts on the cursor line, keys at column 0.
        let mut s = st("aa\n  bb\ncc");
        s.feed(":2normal ix<CR>");
        assert_eq!(s.text(), "aa\nx  bb\ncc");
        assert_eq!(s.mode(), crate::Mode::Normal); // insert ended
                                                   // %normal appends per line; cursor ends on the last line.
        let mut s = st("aa\nbb\ncc");
        s.feed(":%normal A!<CR>");
        assert_eq!(s.text(), "aa!\nbb!\ncc!");
        assert_eq!(s.cursor(), 10);
        // Explicit range.
        let mut s = st("aa\nbb\ncc");
        s.feed(":2,3normal A!<CR>");
        assert_eq!(s.text(), "aa\nbb!\ncc!");
        // <C-V><Esc> inside the argument quotes a literal Esc, so
        // keys can continue after leaving Insert (Vim-probed).
        let mut s = st("aa\nbb");
        s.feed(":normal ix<C-V><Esc>j<CR>");
        assert_eq!(s.text(), "xaa\nbb");
        assert_eq!(s.cursor(), 4); // line 2 column 0 (`j` ran)
                                   // One undo for the whole ranged :normal.
        let mut s = st("aa\nbb");
        s.feed(":%normal A!<CR>");
        s.feed("u");
        assert_eq!(s.text(), "aa\nbb");
    }

    #[test]
    fn global_with_normal_inner_via_feed() {
        let mut s = st("  foo a\nbar\n  foo b");
        s.feed(":g/foo/normal ix<CR>");
        assert_eq!(s.search.pattern(), "foo"); // :g sets @/ (probed)
        assert_eq!(s.text(), "x  foo a\nbar\nx  foo b");
        // Inner insert left open is ended per line (probed).
        assert_eq!(s.mode(), crate::Mode::Normal);
    }

    fn fold_line_starts(text: &str) -> Vec<usize> {
        let mut starts = vec![0usize];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        starts
    }

    fn line_off(text: &str, line: usize) -> usize {
        fold_line_starts(text)
            .get(line)
            .copied()
            .unwrap_or(text.len())
    }

    fn line_of_cursor(s: &VimState) -> usize {
        line_of_char(s.text(), s.cursor())
    }

    fn with_folds(text: &str, folds: &[(usize, usize)], closed: bool) -> VimState {
        let starts = fold_line_starts(text);
        let ranges: Vec<kestrel_syntax::FoldRange> = folds
            .iter()
            .map(|&(s, e)| {
                let start_byte = starts[s];
                let end_byte = starts.get(e + 1).copied().unwrap_or(text.len());
                kestrel_syntax::FoldRange {
                    start_byte,
                    end_byte,
                    start_row: s,
                    end_row: e,
                }
            })
            .collect();
        let mut fs = FoldState::new();
        fs.install(&ranges);
        if closed {
            for &(s, _) in folds {
                fs.apply_action(FoldAction::Close, s, None);
            }
        }
        let mut v = VimState::new(text);
        v.set_fold_state(fs);
        v
    }

    const FOLD_OP_TEXT: &str = "above one\nHEADER alpha\nhidden one\nhidden two\nbelow beta\ntail";

    #[test]
    fn fold_visible_motions_and_counts_via_feed() {
        let text = (0..10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        // j / k step visible lines, a closed fold is one step.
        s.feed("j");
        assert_eq!(line_of_cursor(&s), 1);
        s.feed("j");
        assert_eq!(line_of_cursor(&s), 4);
        s.feed("j");
        assert_eq!(line_of_cursor(&s), 7);
        s.feed("k");
        assert_eq!(line_of_cursor(&s), 4);
        s.feed("k");
        assert_eq!(line_of_cursor(&s), 1);
        // 3j counts visible steps: 0 -> 1 -> 4 -> 7.
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("3j");
        assert_eq!(line_of_cursor(&s), 7);
        // Counts on class-A $/+/-/_ use visible descent.
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("2$");
        assert_eq!(line_of_cursor(&s), 1);
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("3+");
        assert_eq!(line_of_cursor(&s), 7);
        // gg / G: uncounted G is last visible line; counted targets
        // stay logical and snap hidden landings to the header.
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("G");
        assert_eq!(line_of_cursor(&s), 9);
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("3gg");
        assert_eq!(line_of_cursor(&s), 1);
        assert_eq!(s.cursor(), line_off(&text, 1));
        let mut s = with_folds(&text, &[(1, 3), (4, 6)], true);
        s.feed("3G");
        assert_eq!(line_of_cursor(&s), 1);
        // Last line hidden: G lands on its header.
        let mut s = with_folds("a\nb\nc\nd\ne\nf", &[(2, 5)], true);
        s.feed("G");
        assert_eq!(line_of_cursor(&s), 2);
    }

    #[test]
    fn fold_h_m_l_via_feed() {
        let text = (0..10)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut s = with_folds(&text, &[(1, 3)], true); // visible 0,1,4,5,6,7,8,9
        s.set_page_lines(5);
        s.set_viewport_top(0);
        s.set_cursor(line_off(&text, 9));
        s.feed("H");
        assert_eq!(line_of_cursor(&s), 0);
        s.set_cursor(line_off(&text, 9));
        s.feed("M");
        assert_eq!(line_of_cursor(&s), 4);
        s.set_cursor(line_off(&text, 0));
        s.feed("L");
        assert_eq!(line_of_cursor(&s), 6);
        s.set_cursor(line_off(&text, 9));
        s.feed("2H");
        assert_eq!(line_of_cursor(&s), 1);
        s.set_cursor(line_off(&text, 0));
        s.feed("2L");
        assert_eq!(line_of_cursor(&s), 5);
    }

    #[test]
    fn fold_word_motions_via_feed() {
        let mut s = with_folds(FOLD_OP_TEXT, &[(1, 3)], true);
        s.set_cursor(line_off(FOLD_OP_TEXT, 1)); // header start
        s.feed("w");
        assert_eq!(s.cursor(), line_off(FOLD_OP_TEXT, 4));
        s.set_cursor(line_off(FOLD_OP_TEXT, 1));
        s.feed("e");
        assert_eq!(s.cursor(), line_off(FOLD_OP_TEXT, 4) + 4);
        s.set_cursor(line_off(FOLD_OP_TEXT, 1));
        s.feed("b");
        assert_eq!(s.cursor(), line_off(FOLD_OP_TEXT, 0) + 6);
        // From below, b snaps to the header instead of a hidden line.
        s.set_cursor(line_off(FOLD_OP_TEXT, 4));
        s.feed("b");
        assert_eq!(line_of_cursor(&s), 1);
        assert_eq!(s.cursor(), line_off(FOLD_OP_TEXT, 1));
    }

    #[test]
    fn fold_search_n_n_reveal_and_zv() {
        let text = "start\nHEADER\nhidden alpha\nhidden beta\ntail";
        let mut s = with_folds(text, &[(1, 3)], true);
        s.feed("/hidden<CR>");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        // Close again at the header, then n lands on the next hidden
        // match and reveals its fold.
        s.feed("2Gzc");
        assert!(!s.fold_hidden_lines().is_empty());
        s.feed("n");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        s.feed("2Gzc");
        s.feed("N");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 3);
        // zv (shipped n/N mappings end in it) opens covering folds.
        let mut s = with_folds(text, &[(1, 3)], true);
        assert!(!s.fold_hidden_lines().is_empty());
        s.set_cursor(line_off(text, 1));
        s.feed("zv");
        assert!(s.fold_hidden_lines().is_empty());
        // Shipped ideavimrc n/N mappings keep working after a reveal.
        let mut s = with_folds(text, &[(1, 3)], true);
        s.load_shipped_ideavimrc();
        s.feed("/hidden<CR>");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        s.feed("2Gzc");
        s.feed("n");
        assert!(s.fold_hidden_lines().is_empty());
    }

    #[test]
    fn fold_percent_marks_and_undo_redo_reveal() {
        // `%` bracket match inside a closed fold reveals it.
        let text = "x(a\nHEADER\nhidden )\ny";
        let mut s = with_folds(text, &[(1, 2)], true);
        s.set_cursor(1); // '('
        s.feed("%");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        assert_eq!(char_at(s.text(), s.cursor()), Some(')'));
        // Counted % targeting a hidden line reveals it.
        let text2 = "l0\nHEADER\nhidden\nl3";
        let mut s = with_folds(text2, &[(1, 2)], true);
        s.feed("60%");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);

        // Marks set while open, then hidden by a closed fold, reveal on
        // jump (`` ` `` exact and `'` linewise).
        let text3 = "alpha\nHEADER\nhidden mark\ntail";
        let mut s = with_folds(text3, &[(1, 2)], false);
        s.set_cursor(line_off(text3, 2));
        s.feed("ma");
        s.feed("gg");
        s.feed("2Gzc");
        assert!(!s.fold_hidden_lines().is_empty());
        s.feed("`a");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        let mut s = with_folds(text3, &[(1, 2)], false);
        s.set_cursor(line_off(text3, 2));
        s.feed("ma");
        s.feed("gg2Gzc");
        assert!(!s.fold_hidden_lines().is_empty());
        s.feed("'a");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);

        // Undo restoring a cursor into a line hidden by a re-closed fold
        // opens the fold.
        let text4 = "alpha\nHEADER\nhidden\ntail";
        let mut s = with_folds(text4, &[(1, 2)], false);
        s.set_cursor(line_off(text4, 2));
        s.feed("iX<Esc>");
        s.feed("2Gzc");
        assert!(!s.fold_hidden_lines().is_empty());
        s.feed("u");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(s.text(), text4);
        assert_eq!(line_of_cursor(&s), 2);

        // Redo restoring a cursor into a re-closed fold opens it too.
        let mut s = with_folds(text4, &[(1, 2)], false);
        s.set_cursor(line_off(text4, 2));
        s.feed("iX<Esc>");
        s.feed("u");
        s.set_cursor(line_off(text4, 1));
        s.feed("zc");
        assert!(!s.fold_hidden_lines().is_empty());
        s.feed("<C-r>");
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(line_of_cursor(&s), 2);
        assert!(s.text().contains("Xhidden"));
    }

    #[test]
    fn fold_ex_goto_snaps_hidden_target_to_header_without_opening() {
        let text = "alpha\n  HEADER\nhidden\ntail";
        let mut s = with_folds(text, &[(1, 2)], true);
        s.feed(":3<CR>");
        assert_eq!(line_of_cursor(&s), 1);
        assert_eq!(s.cursor(), line_off(text, 1) + 2); // header first non-blank
        assert!(!s.fold_hidden_lines().is_empty());
    }

    #[test]
    fn fold_spanning_operators_expand_to_linewise() {
        let folded = FOLD_OP_TEXT;
        let removed = "above one\nbelow beta\ntail";
        for keys in ["dd", "x", "dl", "dw", "D"] {
            let mut s = with_folds(folded, &[(1, 3)], true);
            s.set_cursor(line_off(folded, 1));
            s.feed(keys);
            assert_eq!(s.text(), removed, "operator {keys}");
            assert_eq!(
                s.registers.get(RegisterName::Unnamed).unwrap().text,
                "HEADER alpha\nhidden one\nhidden two",
                "register for {keys}"
            );
        }
        // cc replaces the whole fold with one empty line.
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("cc<Esc>");
        assert_eq!(s.text(), "above one\n\nbelow beta\ntail");
        // yy yanks the whole fold linewise without changing text.
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("yy");
        assert_eq!(s.text(), folded);
        let reg = s.registers.get(RegisterName::Unnamed).unwrap();
        assert_eq!(reg.kind, crate::register::RegisterKind::Linewise);
        assert_eq!(reg.text, "HEADER alpha\nhidden one\nhidden two");
        // dj from the header takes the whole fold plus the next visible
        // line; dj from the line above takes that line plus the fold.
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("dj");
        assert_eq!(s.text(), "above one\ntail");
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 0));
        s.feed("dj");
        assert_eq!(s.text(), "below beta\ntail");
    }

    #[test]
    fn fold_visual_line_and_char_operators_expand() {
        let folded = FOLD_OP_TEXT;
        // Vj over the fold: linewise selection touching the fold.
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("Vjd");
        assert_eq!(s.text(), "above one\ntail");
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 0));
        s.feed("Vjd");
        assert_eq!(s.text(), "below beta\ntail");
        // Charwise visual touching a closed fold expands linewise over
        // the whole fold.
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("vd");
        assert_eq!(s.text(), "above one\nbelow beta\ntail");
    }

    #[test]
    fn fold_visual_put_replaces_whole_fold() {
        let folded = FOLD_OP_TEXT;
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.feed("yl"); // unnamed charwise register = "a"
        s.set_cursor(line_off(folded, 1));
        s.feed("vp");
        // The charwise visual selection on the header expanded to the
        // whole fold linewise, so no hidden fold line survives.
        assert!(!s.text().contains("hidden"), "text was {:?}", s.text());
        assert!(s.fold_hidden_lines().is_empty());
        assert_eq!(s.text(), "above one\nabelow beta\ntail");
    }

    #[test]
    fn fold_visual_block_opens_covering_folds() {
        let folded = FOLD_OP_TEXT;
        let mut s = with_folds(folded, &[(1, 3)], true);
        s.set_cursor(line_off(folded, 1));
        s.feed("<C-V>j");
        assert!(s.fold_hidden_lines().is_empty());
        s.feed("ld");
        assert_eq!(
            s.text(),
            "above one\nADER alpha\ndden one\ndden two\nlow beta\ntail"
        );
    }

    #[test]
    fn fold_scrolloff_zt_zz_zb_and_ctrl_e_y_visible_arithmetic() {
        let text = (0..10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        // Fold header 2 hides lines 3..5: visible lines 0,1,2,6,7,8,9.
        let hidden_count = 3;
        let mut s = with_folds(&text, &[(2, 5)], true);
        assert_eq!(s.fold_hidden_lines().len(), 1);
        assert_eq!(
            s.fold_hidden_lines()[0].end - s.fold_hidden_lines()[0].start,
            hidden_count
        );
        s.set_page_lines(5);
        s.options.scrolloff = 2;
        s.set_viewport_top(0);
        s.set_cursor(line_off(&text, 0));
        s.feed("j"); // line 1
        assert_eq!(s.viewport_top(), 0);
        s.feed("j"); // line 2 (header)
        assert_eq!(s.viewport_top(), 0);
        s.feed("j"); // line 6 (visible index 3)
        assert_eq!(line_of_cursor(&s), 6);
        assert_eq!(s.viewport_top(), 1);
        s.feed("j"); // line 7 (visible index 4)
        assert_eq!(line_of_cursor(&s), 7);
        assert_eq!(s.viewport_top(), 2);
        s.feed("k"); // back to line 6
        assert_eq!(s.viewport_top(), 1);

        // zt/zz/zb count visible lines.
        let mut s = with_folds(&text, &[(2, 5)], true);
        s.set_page_lines(5);
        s.options.scrolloff = 0;
        s.set_cursor(line_off(&text, 7));
        s.feed("zt");
        assert_eq!(s.viewport_top(), 7);
        s.feed("zz");
        assert_eq!(s.viewport_top(), 2);
        s.feed("zb");
        assert_eq!(s.viewport_top(), 0);
        s.set_cursor(line_off(&text, 6));
        s.feed("2zt");
        assert_eq!(s.viewport_top(), 2);
        s.set_cursor(line_off(&text, 8));
        s.feed("2zb");
        assert_eq!(s.viewport_top(), 2);

        // <C-e>/<C-y> scroll visible lines and drag the cursor only
        // when it leaves the window.
        let mut s = with_folds(&text, &[(2, 5)], true);
        s.set_page_lines(5);
        s.set_cursor(line_off(&text, 0));
        s.feed("<C-e>");
        assert_eq!(s.viewport_top(), 1);
        assert_eq!(line_of_cursor(&s), 1);
        s.feed("<C-e>");
        assert_eq!(s.viewport_top(), 2);
        assert_eq!(line_of_cursor(&s), 2);
        s.feed("<C-e>");
        assert_eq!(s.viewport_top(), 6);
        assert_eq!(line_of_cursor(&s), 6);
        s.feed("<C-y>");
        assert_eq!(s.viewport_top(), 2);
        assert_eq!(line_of_cursor(&s), 6);
    }

    #[test]
    fn fold_cursor_clamp_snap_and_viewport_top_normalization() {
        let text = "alpha\nHEADER\nhidden\ntail";
        let mut s = with_folds(text, &[(1, 2)], true);
        s.set_cursor(line_off(text, 2));
        assert_eq!(s.cursor(), line_off(text, 1));
        assert_eq!(line_of_cursor(&s), 1);
        s.set_viewport_top(2);
        assert_eq!(s.viewport_top(), 1);
        // Closing a fold under the cursor snaps it to the header.
        let mut s = with_folds(text, &[(1, 2)], false);
        s.set_cursor(line_off(text, 2));
        s.feed("zc");
        assert!(!s.fold_hidden_lines().is_empty());
        assert_eq!(s.cursor(), line_off(text, 1));
        assert_eq!(line_of_cursor(&s), 1);
    }

    #[test]
    fn fold_empty_hidden_lines_behaves_like_plain_state() {
        let text = FOLD_OP_TEXT;
        let mut plain = st(text);
        let mut open = with_folds(text, &[(1, 3)], false);
        assert!(open.fold_hidden_lines().is_empty());
        for keys in ["j", "j", "k", "dd", "j", "x", "u", "G", "gg", "2w", "D"] {
            plain.feed(keys);
            open.feed(keys);
            assert_eq!(open.text(), plain.text(), "text after {keys}");
            assert_eq!(open.cursor(), plain.cursor(), "cursor after {keys}");
            assert_eq!(
                open.viewport_top(),
                plain.viewport_top(),
                "viewport after {keys}"
            );
        }
    }

    #[test]
    fn delete_command_and_registers_via_feed() {
        let mut s = st("one\ntwo\nthree");
        s.feed(":2d<CR>");
        assert_eq!(s.text(), "one\nthree");
        assert_eq!(
            s.registers.get(RegisterName::Numbered(1)).unwrap().text,
            "two"
        );
        assert_eq!(s.registers.get(RegisterName::Unnamed).unwrap().text, "two");
        // `:d a` fills both the named register and `1` (probed).
        let mut s = st("one\ntwo\nthree");
        s.feed(":2d a<CR>");
        assert_eq!(
            s.registers.get(RegisterName::Named('a')).unwrap().text,
            "two"
        );
        assert_eq!(
            s.registers.get(RegisterName::Numbered(1)).unwrap().text,
            "two"
        );
        // Black hole discards.
        let mut s = st("one\ntwo");
        s.feed(":1d _<CR>");
        assert_eq!(s.text(), "two");
        assert!(s.registers.get(RegisterName::Numbered(1)).is_none());
    }

    #[test]
    fn join_shift_print_via_feed() {
        // #629 issue probes via feed: `:1,3j`, `:1,2>`, `:1p`
        // used to be E492 (and `:>` parsed to an empty name).
        let mut s = st("one two\n  three\nfour\nfive");
        s.feed(":1,3j<CR>");
        assert_eq!(s.text(), "one two three four\nfive");
        assert_eq!(s.cursor(), 0);
        // Shift uses the state's shiftwidth (4 here, via the ex
        // context), and one undo restores the whole command.
        let mut s = st("foo\nbar\nbaz");
        s.set_shiftwidth(4);
        s.feed(":1,2><CR>");
        assert_eq!(s.text(), "    foo\n    bar\nbaz");
        s.feed("u");
        assert_eq!(s.text(), "foo\nbar\nbaz");
        let mut s = st("    foo\n  bar");
        s.set_shiftwidth(4);
        // `<lt>` feeds a literal `<` (a bare `<` would start a
        // `<…>` key token in feed notation).
        s.feed(":1,2<lt><CR>");
        assert_eq!(s.text(), "foo\nbar");
        // Print leaves the text, lands on the last printed line,
        // and reports the lines as a message (no E492).
        let mut s = st("one\ntwo\nthree");
        let effects = s.feed(":1p<CR>");
        assert_eq!(s.text(), "one\ntwo\nthree");
        assert_eq!(s.cursor(), 0);
        assert!(effects.iter().any(|e| matches!(
            e,
            VimEffect::Message(m) if m == "one"
        )));
        let mut s = st("one\ntwo\nthree");
        let effects = s.feed(":1,2print<CR>");
        assert_eq!(s.cursor(), 4);
        assert!(effects.iter().any(|e| matches!(
            e,
            VimEffect::Message(m) if m == "one\ntwo"
        )));
    }
}
