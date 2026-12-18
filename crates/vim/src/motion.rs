//! Vim motions as pure functions over a text slice and a char offset.
//!
//! A motion is computed from `(text, cursor, spec, ctx)` and returns the new
//! cursor as a **Unicode scalar (char) offset**, matching the char-offset
//! model of `kestrel-buffer` and `kestrel-editor`. Nothing here knows about
//! ropes, editors, display columns or grapheme clusters: offsets are scalar
//! values, so a combining mark is a position of its own (word *classification*
//! still treats combining marks as word characters, as Vim does).
//!
//! Semantics follow Vim 9.1 (`motion.txt`) as probed against a real Vim
//! binary; the table-driven tests in this module are those fixtures. Two
//! deliberate deviations, both documented at the relevant motion:
//!
//! * `l`/`h` step one scalar, where Vim skips over combining marks.
//! * `%` only matches `()`, `[]` and `{}`, not C comments or `#if` blocks
//!   (those belong to the matchit plugin in Vim).
//!
//! `ctx` carries the two pieces of state motions need across invocations:
//! the goal column for `j`/`k`, and the last `f`/`F`/`t`/`T` find for
//! `;`/`,`. Failures leave the cursor and goal column untouched; a failed
//! find-family motion clears the remembered find, exactly as Vim does.
//!
//! Complexity: O(cursor) to locate the char offset in the slice, plus
//! O(distance travelled) per step. No allocation happens on any path.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::motion::{apply_motion, parse_motion, MotionContext};
//!
//! let text = "hello world";
//! let mut ctx = MotionContext::default();
//! let w = parse_motion("w").unwrap();
//! assert_eq!(apply_motion(text, 0, w, &mut ctx), Some(6));
//! let two_w = parse_motion("2w").unwrap();
//! // No second word exists, so the second step clamps to the last char.
//! assert_eq!(apply_motion(text, 0, two_w, &mut ctx), Some(10));
//! ```

use std::num::NonZeroUsize;
use std::ops::Range;

/// Sorted, disjoint hidden logical-line ranges (`FoldState::hidden_lines`).
pub(crate) fn hidden_range_containing(
    hidden: &[Range<usize>],
    line: usize,
) -> Option<&Range<usize>> {
    let index = hidden.partition_point(|range| range.end <= line);
    hidden
        .get(index)
        .filter(|range| range.start <= line && line < range.end)
}

/// Hidden range starting exactly at `start` (hidden lines are the header's
/// following lines, so a closed fold's header `line` has a range starting
/// at `line + 1`).
pub(crate) fn hidden_range_starting_at(
    hidden: &[Range<usize>],
    start: usize,
) -> Option<&Range<usize>> {
    let index = hidden.partition_point(|range| range.start < start);
    hidden.get(index).filter(|range| range.start == start)
}

/// The visible header line of the closed fold hiding `line`, if any.
pub(crate) fn hidden_header_line(hidden: &[Range<usize>], line: usize) -> Option<usize> {
    hidden_range_containing(hidden, line).map(|range| range.start.saturating_sub(1))
}

/// Normalizes a hidden logical line to its enclosing closed fold's header;
/// visible lines are unchanged.
pub(crate) fn normalize_visible_line(hidden: &[Range<usize>], line: usize) -> usize {
    hidden_header_line(hidden, line).unwrap_or(line)
}

pub(crate) fn hidden_total_lines(hidden: &[Range<usize>]) -> usize {
    hidden
        .iter()
        .map(|range| range.end.saturating_sub(range.start))
        .sum()
}

/// Zero-based visible-line index of a visible logical line (hidden lines
/// before it are not counted).
pub(crate) fn visible_line_index(hidden: &[Range<usize>], line: usize) -> usize {
    let hidden_before: usize = hidden
        .iter()
        .filter(|range| range.start < line)
        .map(|range| range.end.min(line).saturating_sub(range.start))
        .sum();
    line.saturating_sub(hidden_before)
}

/// Logical line at visible-line index `index`, clamped to the visible
/// lines of a buffer with `total_lines` logical lines.
pub(crate) fn visible_line_at_index(
    hidden: &[Range<usize>],
    index: usize,
    total_lines: usize,
) -> usize {
    let last_line = total_lines.saturating_sub(1);
    let total_visible = total_lines.saturating_sub(hidden_total_lines(hidden));
    let index = index.min(total_visible.saturating_sub(1));
    let mut line = index;
    for range in hidden {
        if line < range.start {
            break;
        }
        line = line.saturating_add(range.end.saturating_sub(range.start));
    }
    normalize_visible_line(hidden, line.min(last_line))
}

/// Logical line reached by stepping `count` visible lines forward/backward
/// from `line`, clamped to the first/last visible line.
pub(crate) fn visible_line_after_steps(
    hidden: &[Range<usize>],
    line: usize,
    count: usize,
    forward: bool,
    total_lines: usize,
) -> usize {
    let line = normalize_visible_line(hidden, line);
    if hidden.is_empty() {
        let last = total_lines.saturating_sub(1);
        return if forward {
            line.saturating_add(count).min(last)
        } else {
            line.saturating_sub(count)
        };
    }
    let index = visible_line_index(hidden, line);
    let total_visible = total_lines.saturating_sub(hidden_total_lines(hidden));
    let last_index = total_visible.saturating_sub(1);
    let target = if forward {
        index.saturating_add(count).min(last_index)
    } else {
        index.saturating_sub(count)
    };
    visible_line_at_index(hidden, target, total_lines)
}

/// Whether a motion lands on a logical target that opens covering closed
/// folds (§4.1 class B). Everything else is class A (visible stepping) or
/// class C (logical compute, header snap on landing).
pub fn opens_folds_on_land(motion: Motion) -> bool {
    matches!(
        motion,
        Motion::MarkToLine(_) | Motion::MarkToExact(_) | Motion::Percent
    )
}

/// A single Vim motion, without its count.
///
/// Counts travel separately in [`MotionSpec`], except that the line motions
/// ([`Motion::FirstLine`], [`Motion::LastLine`], [`Motion::Column`], and
/// [`Motion::Percent`] with a count) interpret the count as a target instead
/// of a repetition, again matching Vim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    /// `h` — one character left.
    Left,
    /// `j` — one line down, keeping the goal column.
    Down,
    /// `k` — one line up, keeping the goal column.
    Up,
    /// `l` — one character right.
    Right,
    /// `w` — to the start of the next word.
    WordForward,
    /// `W` — to the start of the next WORD.
    WordForwardBig,
    /// `b` — to the start of the previous word.
    WordBackward,
    /// `B` — to the start of the previous WORD.
    WordBackwardBig,
    /// `e` — to the end of the next word.
    WordEndForward,
    /// `E` — to the end of the next WORD.
    WordEndForwardBig,
    /// `ge` — to the end of the previous word.
    WordEndBackward,
    /// `gE` — to the end of the previous WORD.
    WordEndBackwardBig,
    /// `0` — to the first character of the line.
    LineStart,
    /// `^` — to the first non-blank character of the line.
    FirstNonBlank,
    /// `|` — to column {count} (1-based, default 1), inclusive.
    /// The count is a target column, not a repetition.
    Column,
    /// `+` — to the first non-blank of the next line (`count`
    /// lines down), linewise for operators (#724).
    NextLineFirstNonBlank,
    /// `-` — to the first non-blank of the previous line (`count`
    /// lines up), linewise for operators (#724).
    PrevLineFirstNonBlank,
    /// `_` — to the first non-blank `count - 1` lines down (the
    /// current line by default), linewise for operators (#724).
    DownLinesFirstNonBlank,
    /// `$` — to the last character of the line (count lines down).
    LineEnd,
    /// `g_` — to the last non-blank character of the line
    /// ([count - 1] lines down; inclusive, unlike `$` it skips
    /// trailing blanks).
    LastNonBlank,
    /// `gg` — to a line (first line by default), first non-blank.
    FirstLine,
    /// `G` — to a line (last line by default), first non-blank.
    LastLine,
    /// `f{char}` — to the next occurrence of the char on this line.
    FindChar(char),
    /// `F{char}` — to the previous occurrence of the char on this line.
    FindCharBackward(char),
    /// `t{char}` — to just before the next occurrence of the char.
    TillChar(char),
    /// `T{char}` — to just after the previous occurrence of the char.
    TillCharBackward(char),
    /// `;` — repeat the last find in the same direction.
    RepeatFind,
    /// `,` — repeat the last find in the opposite direction.
    RepeatFindReverse,
    /// `%` — jump to the matching bracket; with a count, to that
    /// percentage line of the file.
    Percent,
    /// `}` — to the next empty line (paragraph forward).
    ParagraphForward,
    /// `{` — to the previous empty line (paragraph backward).
    ParagraphBackward,
    /// `H` — to the top line of the screen (viewport).
    ScreenTop,
    /// `M` — to the middle line of the screen (viewport).
    ScreenMiddle,
    /// `L` — to the bottom line of the screen (viewport).
    ScreenBottom,
    /// `[[` — to the previous line starting with `{` in column 1.
    SectionOpenBackward,
    /// `]]` — to the next line starting with `{` in column 1.
    SectionOpenForward,
    /// `][` — to the next line starting with `}` in column 1.
    SectionCloseForward,
    /// `[]` — to the previous line starting with `}` in column 1.
    SectionCloseBackward,
    /// `[{` — to the previous unmatched `{`.
    UnmatchedBraceBackward,
    /// `]}` — to the next unmatched `}`.
    UnmatchedBraceForward,
    /// `)` — to the beginning of the next sentence.
    SentenceForward,
    /// `(` — to the beginning of the previous sentence.
    SentenceBackward,
    /// `'a` — to the first non-blank of the mark's line (linewise
    /// for operators). The mark name travels with the motion;
    /// `''` is the context mark (previous jump position).
    MarkToLine(char),
    /// `` `a `` — to the exact mark position (exclusive, like a
    /// find motion: the target character is excluded forward and
    /// included backward, as probed against Vim 9.1).
    MarkToExact(char),
}

/// A motion together with its optional count.
///
/// `None` means no count was typed. Most motions treat it as 1;
/// [`Motion::FirstLine`], [`Motion::LastLine`] and counted
/// [`Motion::Percent`] use it as a target instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionSpec {
    /// The motion itself.
    pub motion: Motion,
    /// The typed count, if any.
    pub count: Option<NonZeroUsize>,
}

impl MotionSpec {
    /// Creates a spec from a motion and an optional count.
    pub fn new(motion: Motion, count: Option<NonZeroUsize>) -> Self {
        Self { motion, count }
    }

    /// The repetition count: the typed count, or 1 when absent.
    ///
    /// For `gg`/`G`/counted `%` this is *not* how the count is consumed;
    /// see [`Motion`].
    pub fn repeat_count(&self) -> usize {
        self.count.map_or(1, NonZeroUsize::get)
    }

    /// Applies this spec. See [`apply_motion`].
    pub fn apply(&self, text: &str, cursor: usize, ctx: &mut MotionContext) -> Option<usize> {
        apply_motion(text, cursor, *self, ctx)
    }

    /// How an operator must treat the range of this motion, following the
    /// inclusive/exclusive/linewise tags in Vim's `motion.txt`.
    ///
    /// `;` and `,` inherit the classification of the find they repeat
    /// (with the direction flipped for `,`); with no remembered find they
    /// report [`MotionEffect::Exclusive`] and always fail.
    pub fn effect(&self, ctx: &MotionContext) -> MotionEffect {
        match self.motion {
            Motion::Left
            | Motion::Right
            | Motion::WordForward
            | Motion::WordForwardBig
            | Motion::WordBackward
            | Motion::WordBackwardBig
            | Motion::LineStart
            | Motion::FirstNonBlank
            | Motion::ParagraphForward
            | Motion::ParagraphBackward
            | Motion::ScreenTop
            | Motion::ScreenMiddle
            | Motion::ScreenBottom
            | Motion::SectionOpenBackward
            | Motion::SectionOpenForward
            | Motion::SectionCloseForward
            | Motion::SectionCloseBackward
            | Motion::UnmatchedBraceBackward
            | Motion::UnmatchedBraceForward
            | Motion::SentenceForward
            | Motion::SentenceBackward
            | Motion::MarkToExact(_) => MotionEffect::Exclusive,
            Motion::Down
            | Motion::Up
            | Motion::NextLineFirstNonBlank
            | Motion::PrevLineFirstNonBlank
            | Motion::DownLinesFirstNonBlank
            | Motion::FirstLine
            | Motion::LastLine
            | Motion::MarkToLine(_) => MotionEffect::Linewise,
            Motion::WordEndForward
            | Motion::WordEndForwardBig
            | Motion::WordEndBackward
            | Motion::WordEndBackwardBig
            | Motion::LineEnd
            | Motion::LastNonBlank
            | Motion::Column
            | Motion::FindChar(_)
            | Motion::TillChar(_) => MotionEffect::Inclusive,
            Motion::FindCharBackward(_) | Motion::TillCharBackward(_) => MotionEffect::Exclusive,
            Motion::Percent => {
                if self.count.is_some() {
                    MotionEffect::Linewise
                } else {
                    MotionEffect::Inclusive
                }
            }
            Motion::RepeatFind => repeat_find_effect(ctx.last_find, false),
            Motion::RepeatFindReverse => repeat_find_effect(ctx.last_find, true),
        }
    }
}

/// Whether an operator includes the character at the motion target.
/// Which screen line an `H`/`M`/`L` motion targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenPos {
    Top,
    Middle,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionEffect {
    /// The target character is included in the operated range
    /// (e.g. `e`, `$`, `f`, `%` without a count).
    Inclusive,
    /// The target character is not included (e.g. `w`, `b`, `h`, `F`).
    Exclusive,
    /// The motion is linewise; whole lines are operated on
    /// (e.g. `j`, `k`, `gg`, `G`, counted `%`).
    Linewise,
}

/// The column `j`/`k` tries to keep, in chars from the line start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalColumn {
    /// A concrete char column.
    Column(usize),
    /// Stick to the last character of each line (set by `$`).
    EndOfLine,
}

impl Default for GoalColumn {
    fn default() -> Self {
        GoalColumn::Column(0)
    }
}

/// Whether a remembered find lands on the found char (`f`/`F`) or beside
/// it (`t`/`T`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindKind {
    /// `f`/`F`: land on the found character.
    Find,
    /// `t`/`T`: land next to the found character.
    Till,
}

/// The last successful — or attempted — `f`/`F`/`t`/`T` find.
///
/// `backward` records the direction the find was originally performed in;
/// `;` repeats it as-is and `,` flips it, without overwriting this record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastFind {
    /// The character that was searched for.
    pub ch: char,
    /// Whether it was an `f`-family or `t`-family find.
    pub kind: FindKind,
    /// Whether the find searched backward (`F`/`T`).
    pub backward: bool,
}

/// Cross-invocation motion state: goal column, last find and marks.
///
/// Initialise [`MotionContext::goal_column`] from the cursor column when a
/// buffer is opened mid-line (see [`MotionContext::new`]); the default
/// context assumes column 0, which is wrong for a first `j`/`k` from
/// elsewhere in the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionContext {
    /// Column `j`/`k` preserves.
    pub goal_column: GoalColumn,
    /// 0-based line at the top of the screen, for `H`/`M`/`L`
    /// (synced from `VimState::set_viewport_top` and editor frames).
    pub viewport_top: usize,
    /// Screen height in lines, for `H`/`M`/`L` (synced from
    /// `VimState::set_page_lines`).
    pub page_lines: usize,
    /// The latest find for `;`/`,`, or `None` after a failed find.
    pub last_find: Option<LastFind>,
    /// Named marks by name (`a`–`z`, `A`–`Z`, `0`–`9`, `<`, `>`,
    /// and `'`/`` ` `` for the context mark), as `(line, col)` char
    /// positions. `VimState` adjusts them on every text mutation
    /// so they track the text they were set on (#575); motions
    /// clamp them into the buffer. Two entries share the context
    /// mark: `'` and `` ` ``.
    pub marks: std::collections::BTreeMap<char, (usize, usize)>,
    /// Sorted, disjoint hidden logical-line ranges from the fold snapshot
    /// (`docs/vim-folds.md` §4.1). Empty with no closed folds.
    pub hidden_lines: Vec<Range<usize>>,
}

impl Default for MotionContext {
    fn default() -> Self {
        Self {
            goal_column: GoalColumn::default(),
            viewport_top: 0,
            page_lines: 10,
            last_find: None,
            marks: Default::default(),
            hidden_lines: Vec::new(),
        }
    }
}

impl MotionContext {
    /// Creates a context whose goal column is `goal_column`, with no
    /// remembered find and no marks.
    pub fn new(goal_column: GoalColumn) -> Self {
        Self {
            goal_column,
            viewport_top: 0,
            page_lines: 10,
            last_find: None,
            marks: std::collections::BTreeMap::new(),
            hidden_lines: Vec::new(),
        }
    }
}

fn repeat_find_effect(last: Option<LastFind>, reverse: bool) -> MotionEffect {
    let Some(find) = last else {
        return MotionEffect::Exclusive;
    };
    let backward = find.backward ^ reverse;
    match (find.kind, backward) {
        // f is inclusive, F is exclusive, t is inclusive, T is exclusive.
        (FindKind::Find, false) | (FindKind::Till, false) => MotionEffect::Inclusive,
        (FindKind::Find, true) | (FindKind::Till, true) => MotionEffect::Exclusive,
    }
}

/// Parses one complete motion key sequence: an optional count (`[1-9][0-9]*`)
/// followed by a motion body (`w`, `gg`, `f.`, `3;`, ...).
///
/// Returns `None` for empty, unknown or trailing-garbage input (`""`, `"x"`,
/// `"f"`, `"g"`, `"3"`, `"ggx"`), and for motions outside this module's
/// scope (`gj`, `|`, `(`, `[[`, ...). A leading `0` is the
/// [`Motion::LineStart`] motion, never a count, so `"0"` parses as
/// `LineStart` with no count and `"10l"` as 10×`l`. Counts saturate at
/// `usize::MAX` instead of overflowing.
///
/// # Example
///
/// ```
/// use kestrel_vim::motion::{parse_motion, Motion};
/// use std::num::NonZeroUsize;
///
/// let spec = parse_motion("12gg").unwrap();
/// assert_eq!(spec.motion, Motion::FirstLine);
/// assert_eq!(spec.count, NonZeroUsize::new(12));
/// assert_eq!(parse_motion("f").is_none(), true);
/// ```
pub fn parse_motion(keys: &str) -> Option<MotionSpec> {
    let (count, rest) = parse_count(keys)?;
    let motion = parse_body(rest)?;
    Some(MotionSpec::new(motion, count))
}

fn parse_count(keys: &str) -> Option<(Option<NonZeroUsize>, &str)> {
    let bytes = keys.as_bytes();
    match bytes.first() {
        Some(b'1'..=b'9') => {
            let mut value: usize = 0;
            let mut end = 0;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                let digit = (bytes[end] - b'0') as usize;
                value = value
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(digit))
                    .unwrap_or(usize::MAX);
                end += 1;
            }
            Some((NonZeroUsize::new(value.max(1)), &keys[end..]))
        }
        _ => Some((None, keys)),
    }
}

fn parse_body(rest: &str) -> Option<Motion> {
    match rest {
        "h" => Some(Motion::Left),
        "j" => Some(Motion::Down),
        "k" => Some(Motion::Up),
        "l" => Some(Motion::Right),
        "w" => Some(Motion::WordForward),
        "W" => Some(Motion::WordForwardBig),
        "b" => Some(Motion::WordBackward),
        "B" => Some(Motion::WordBackwardBig),
        "e" => Some(Motion::WordEndForward),
        "E" => Some(Motion::WordEndForwardBig),
        "ge" => Some(Motion::WordEndBackward),
        "gE" => Some(Motion::WordEndBackwardBig),
        "0" => Some(Motion::LineStart),
        "^" => Some(Motion::FirstNonBlank),
        "+" => Some(Motion::NextLineFirstNonBlank),
        "-" => Some(Motion::PrevLineFirstNonBlank),
        "_" => Some(Motion::DownLinesFirstNonBlank),
        "|" => Some(Motion::Column),
        "$" => Some(Motion::LineEnd),
        "g_" => Some(Motion::LastNonBlank),
        "gg" => Some(Motion::FirstLine),
        "G" => Some(Motion::LastLine),
        ";" => Some(Motion::RepeatFind),
        "," => Some(Motion::RepeatFindReverse),
        "%" => Some(Motion::Percent),
        "H" => Some(Motion::ScreenTop),
        "M" => Some(Motion::ScreenMiddle),
        "L" => Some(Motion::ScreenBottom),
        "}" => Some(Motion::ParagraphForward),
        "{" => Some(Motion::ParagraphBackward),
        "[[" => Some(Motion::SectionOpenBackward),
        "]]" => Some(Motion::SectionOpenForward),
        "][" => Some(Motion::SectionCloseForward),
        "[]" => Some(Motion::SectionCloseBackward),
        "[{" => Some(Motion::UnmatchedBraceBackward),
        "]}" => Some(Motion::UnmatchedBraceForward),
        ")" => Some(Motion::SentenceForward),
        "(" => Some(Motion::SentenceBackward),
        _ => parse_find_body(rest),
    }
}

fn parse_find_body(rest: &str) -> Option<Motion> {
    let mut chars = rest.chars();
    let head = chars.next()?;
    let target = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match head {
        'f' => Some(Motion::FindChar(target)),
        'F' => Some(Motion::FindCharBackward(target)),
        't' => Some(Motion::TillChar(target)),
        'T' => Some(Motion::TillCharBackward(target)),
        '\'' => Some(Motion::MarkToLine(target)),
        '`' => Some(Motion::MarkToExact(target)),
        _ => None,
    }
}

/// Applies `spec` to `cursor` (a char offset into `text`) and returns the
/// new cursor offset, or `None` when the motion fails.
///
/// Failure rules, matching Vim:
///
/// * `h`/`l`/`j`/`k` clamp at line/file boundaries and fail only when they
///   cannot move at all.
/// * Word motions (`w`, `b`, `e`, `ge`, ...) clamp to the buffer boundary:
///   a counted motion succeeds if any step moved, even when it runs out of
///   words — `3w` on a two-word buffer lands on the last character.
/// * Find-family motions (`f`, `F`, `t`, `T`, `;`, `,`) are atomic: if the
///   (counted) target is not found the cursor does not move, the goal
///   column is unchanged, and the remembered find is cleared. Direct
///   `f`/`F`/`t`/`T` searches on success replace the remembered find.
/// * `}`/`{` are atomic per count, with the buffer ends as one extra
///   virtual step (see the paragraph code): `5}` on a paragraph with no
///   following empty line fails without moving, while `}` alone jumps to
///   the last character.
/// * `0`, `^`, `$`, `g_`, `gg`, `G` and counted `%` always succeed (except
///   `2$`/`2g_`… on the last line and `%` with count > 100, which fail), even
///   when the cursor is already at the target.
///
/// A failed motion never changes `ctx.goal_column`. On success the goal
/// becomes the landing column, except for `j`/`k`, which preserve it, and
/// `$`, which sets [`GoalColumn::EndOfLine`].
///
/// `cursor` past the end of `text` is clamped to the last position instead
/// of panicking; the only position past the last character is the start of
/// a trailing empty line (`text` ending in `'\n'`), mirroring Vim's extra
/// empty line.
///
/// # Example
///
/// ```
/// use kestrel_vim::motion::{apply_motion, parse_motion, MotionContext};
///
/// let mut ctx = MotionContext::default();
/// let text = "one two\nthree";
/// let w = parse_motion("w").unwrap();
/// assert_eq!(apply_motion(text, 0, w, &mut ctx), Some(4));
/// let dollar = parse_motion("$").unwrap();
/// assert_eq!(apply_motion(text, 4, dollar, &mut ctx), Some(6));
/// assert_eq!(apply_motion(text, 0, parse_motion("h").unwrap(), &mut ctx), None);
/// ```
pub fn apply_motion(
    text: &str,
    cursor: usize,
    spec: MotionSpec,
    ctx: &mut MotionContext,
) -> Option<usize> {
    let engine = Engine::new(text, cursor);
    let target = engine.dispatch(spec, ctx).map(|byte| {
        if opens_folds_on_land(spec.motion) {
            byte
        } else {
            engine.snap_hidden_landing(spec.motion, byte, &ctx.hidden_lines)
        }
    });
    match target {
        Some(byte) => {
            update_context_on_success(spec, ctx, &engine, byte);
            Some(engine.byte_to_char(byte))
        }
        None => {
            update_context_on_failure(spec, ctx);
            None
        }
    }
}

fn update_context_on_success(
    spec: MotionSpec,
    ctx: &mut MotionContext,
    engine: &Engine<'_>,
    byte: usize,
) {
    match spec.motion {
        Motion::FindChar(ch) => {
            ctx.last_find = Some(LastFind {
                ch,
                kind: FindKind::Find,
                backward: false,
            });
        }
        Motion::FindCharBackward(ch) => {
            ctx.last_find = Some(LastFind {
                ch,
                kind: FindKind::Find,
                backward: true,
            });
        }
        Motion::TillChar(ch) => {
            ctx.last_find = Some(LastFind {
                ch,
                kind: FindKind::Till,
                backward: false,
            });
        }
        Motion::TillCharBackward(ch) => {
            ctx.last_find = Some(LastFind {
                ch,
                kind: FindKind::Till,
                backward: true,
            });
        }
        Motion::RepeatFind | Motion::RepeatFindReverse => {
            // The remembered find keeps its original direction; `;` and
            // `,` recompute from it on every invocation.
        }
        _ => {}
    }
    match spec.motion {
        Motion::Down | Motion::Up => {
            // Preserve the goal column, clamped landing notwithstanding.
        }
        Motion::LineEnd => {
            ctx.goal_column = GoalColumn::EndOfLine;
        }
        _ => {
            ctx.goal_column = GoalColumn::Column(engine.col_of_byte(byte));
        }
    }
}

fn update_context_on_failure(spec: MotionSpec, ctx: &mut MotionContext) {
    match spec.motion {
        Motion::FindChar(_)
        | Motion::FindCharBackward(_)
        | Motion::TillChar(_)
        | Motion::TillCharBackward(_)
        | Motion::RepeatFind
        | Motion::RepeatFindReverse => {
            ctx.last_find = None;
        }
        _ => {}
    }
}

/// Character classes for the small-word definition ('word' in Vim):
/// keyword characters, other non-blank characters, and blanks.
/// Separators are space, tab and newline only — notably not other Unicode
/// whitespace, which Vim classifies as punctuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Blank,
    Keyword,
    Punct,
}

fn class_of(ch: char) -> CharClass {
    match ch {
        ' ' | '\t' | '\n' => CharClass::Blank,
        _ if is_word_char(ch) => CharClass::Keyword,
        _ => CharClass::Punct,
    }
}

/// Keyword characters: alphanumerics, underscore, and combining marks
/// (so an immaterially decomposed `é` stays one word, as in Vim). The mark
/// ranges are the principal Unicode combining blocks; this is an
/// approximation — `std` exposes no general-category API.
fn is_word_char(ch: char) -> bool {
    if ch.is_alphanumeric() || ch == '_' {
        return true;
    }
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

/// Byte-oriented motion engine over one text slice. All positions are byte
/// offsets on char boundaries; conversion to char offsets happens once, at
/// the API boundary.
struct Engine<'a> {
    text: &'a str,
    cursor: usize,
    /// ASCII text has char offset == byte offset; the SIMD scan in
    /// `new` still beats a scalar `char_indices().nth(cursor)` walk
    /// to a mid-document cursor (#339).
    ascii: bool,
}

impl<'a> Engine<'a> {
    fn new(text: &'a str, cursor_char: usize) -> Self {
        let ascii = text.is_ascii();
        let cursor = if ascii {
            cursor_char.min(text.len())
        } else {
            text.char_indices()
                .nth(cursor_char)
                .map_or(text.len(), |(byte, _)| byte)
        };
        Self {
            text,
            cursor,
            ascii,
        }
    }

    fn len(&self) -> usize {
        self.text.len()
    }

    fn byte_to_char(&self, byte: usize) -> usize {
        if self.ascii {
            byte
        } else {
            self.text[..byte].chars().count()
        }
    }

    fn char_at(&self, byte: usize) -> Option<char> {
        self.text.get(byte..)?.chars().next()
    }

    /// The start byte of the char ending at `byte`, with that char.
    fn prev_char(&self, byte: usize) -> Option<(usize, char)> {
        let ch = self.text[..byte].chars().next_back()?;
        Some((byte - ch.len_utf8(), ch))
    }

    fn line_start_of(&self, byte: usize) -> usize {
        self.text[..byte].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end_of(&self, byte: usize) -> usize {
        self.text[byte..]
            .find('\n')
            .map_or(self.len(), |i| byte + i)
    }

    /// Content end of the line containing `byte`: [`line_end_of`]
    /// excluding a CRLF `'\r'` (issue #639), so `$`, goal-column
    /// clamps and first-nonblank fallbacks land on content, never
    /// on the `'\r'` half of a `"\r\n"` terminator.
    fn content_end_of(&self, byte: usize) -> usize {
        let end = self.line_end_of(byte);
        if end > 0 && end < self.len() && self.text.as_bytes()[end - 1] == b'\r' {
            end - 1
        } else {
            end
        }
    }

    /// Word [`CharClass`] of the char at `byte`, with a `'\r'`
    /// immediately before a `'\n'` counting as blank (it is half
    /// the line terminator, not a punctuation word — issue #639).
    fn class_at(&self, byte: usize) -> Option<CharClass> {
        let ch = self.char_at(byte)?;
        if ch == '\r' && self.char_at(byte + 1) == Some('\n') {
            Some(CharClass::Blank)
        } else {
            Some(class_of(ch))
        }
    }

    fn col_of_byte(&self, byte: usize) -> usize {
        let start = self.line_start_of(byte);
        if self.ascii {
            byte - start
        } else {
            self.text[start..byte].chars().count()
        }
    }

    fn last_line_start(&self) -> usize {
        self.text.rfind('\n').map_or(0, |i| i + 1)
    }

    fn total_lines(&self) -> usize {
        self.text.bytes().filter(|&b| b == b'\n').count() + 1
    }

    /// Start byte of the line `count` lines below `line_start`, clamped to
    /// the last line.
    fn move_down(&self, line_start: usize, count: usize) -> usize {
        let mut pos = line_start;
        for _ in 0..count {
            match self.text[pos..].find('\n') {
                // Stop *on* the last line, never past it: landing on the
                // line after a trailing newline is a different line only
                // when that newline is not the final byte.
                Some(i) if pos + i < self.last_line_start() => pos += i + 1,
                _ => break,
            }
        }
        pos
    }

    /// Start byte of the line `count` lines above `line_start`, clamped to
    /// line 0.
    fn move_up(&self, line_start: usize, count: usize) -> usize {
        let mut pos = line_start;
        for _ in 0..count {
            if pos == 0 {
                break;
            }
            pos = self.line_start_of(pos - 1);
        }
        pos
    }

    fn line_index_of_byte(&self, byte: usize) -> usize {
        let byte = byte.min(self.len());
        self.text.as_bytes()[..byte]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    }

    fn line_start_of_index(&self, line: usize) -> usize {
        if self.ascii {
            let mut pos = 0usize;
            for _ in 0..line {
                match self.text[pos..].find('\n') {
                    Some(i) if pos + i < self.last_line_start() => pos += i + 1,
                    _ => break,
                }
            }
            pos
        } else {
            self.move_down(0, line)
        }
    }

    /// Visible-line step down: closed folds count as one step and are
    /// skipped as a single hidden-range jump. Empty `hidden` is exactly
    /// [`Self::move_down`].
    fn move_down_visible(&self, line_start: usize, count: usize, hidden: &[Range<usize>]) -> usize {
        if hidden.is_empty() {
            return self.move_down(line_start, count);
        }
        let line = self.line_index_of_byte(line_start);
        let target = visible_line_after_steps(hidden, line, count, true, self.total_lines());
        if target == line {
            return line_start;
        }
        self.line_start_of_index(target)
    }

    /// Visible-line step up: mirror of [`Self::move_down_visible`].
    fn move_up_visible(&self, line_start: usize, count: usize, hidden: &[Range<usize>]) -> usize {
        if hidden.is_empty() {
            return self.move_up(line_start, count);
        }
        let line = self.line_index_of_byte(line_start);
        let target = visible_line_after_steps(hidden, line, count, false, self.total_lines());
        if target == line {
            return line_start;
        }
        self.line_start_of_index(target)
    }

    /// Class C landing snap: a hidden logical target rests on its
    /// enclosing closed fold's header line instead (first non-blank rule
    /// for line-oriented motions; the fold stays closed).
    fn snap_hidden_landing(&self, motion: Motion, byte: usize, hidden: &[Range<usize>]) -> usize {
        if hidden.is_empty() {
            return byte;
        }
        let line = self.line_index_of_byte(byte);
        let Some(range) = hidden_range_containing(hidden, line) else {
            return byte;
        };
        let header = range.start.saturating_sub(1);
        let header_start = self.line_start_of_index(header);
        match motion {
            Motion::FirstLine
            | Motion::LastLine
            | Motion::ParagraphForward
            | Motion::ParagraphBackward
            | Motion::SentenceForward
            | Motion::SentenceBackward
            | Motion::SectionOpenBackward
            | Motion::SectionOpenForward
            | Motion::SectionCloseForward
            | Motion::SectionCloseBackward
            | Motion::UnmatchedBraceBackward
            | Motion::UnmatchedBraceForward => self.first_nonblank_of_line(header_start),
            _ => header_start,
        }
    }

    fn is_empty_line_start(&self, byte: usize) -> bool {
        // A CRLF empty line starts at its `'\r'` (issue #639).
        byte == self.line_start_of(byte) && matches!(self.char_at(byte), None | Some('\n'))
            || (byte == self.line_start_of(byte)
                && self.char_at(byte) == Some('\r')
                && self.char_at(byte + 1) == Some('\n'))
    }

    /// Last cursorable byte position: the last character, or the start of
    /// a trailing empty line when the text ends with a newline.
    fn last_pos(&self) -> usize {
        if self.text.is_empty() || self.text.ends_with('\n') {
            self.len()
        } else {
            self.prev_char(self.len()).map_or(0, |(start, _)| start)
        }
    }

    fn first_nonblank_of_line(&self, line_start: usize) -> usize {
        let end = self.content_end_of(line_start);
        for (offset, ch) in self.text[line_start..end].char_indices() {
            if ch != ' ' && ch != '\t' {
                return line_start + offset;
            }
        }
        // Empty or all-blank line: Vim falls back to the last character.
        if end == line_start {
            line_start
        } else {
            self.prev_char(end).map_or(line_start, |(start, _)| start)
        }
    }

    fn last_char_of_line(&self, line_start: usize) -> usize {
        let end = self.content_end_of(line_start);
        if end == line_start {
            line_start
        } else {
            self.prev_char(end).map_or(line_start, |(start, _)| start)
        }
    }

    /// Last non-blank (`g_`, #755): scan back from the content end
    /// over blanks (space/tab). A trailing `'\r'` is not content —
    /// on a CRLF line the content end excludes it, so `g_` lands
    /// before the blanks, never on the `'\r'`. An all-blank (or
    /// empty) line falls back to the line start.
    fn last_nonblank_of_line(&self, line_start: usize) -> usize {
        let mut end = self.line_end_of(line_start);
        if end > line_start && self.prev_char(end).is_some_and(|(_, ch)| ch == '\r') {
            end -= 1;
        }
        let mut pos = end;
        while pos > line_start {
            let Some((start, ch)) = self.prev_char(pos) else {
                break;
            };
            if ch != ' ' && ch != '\t' {
                return start;
            }
            pos = start;
        }
        line_start
    }

    fn byte_at_col(&self, line_start: usize, col: usize) -> usize {
        let end = self.content_end_of(line_start);
        match self.text[line_start..end].char_indices().nth(col) {
            Some((offset, _)) => line_start + offset,
            None => {
                if end == line_start {
                    line_start
                } else {
                    self.prev_char(end).map_or(line_start, |(start, _)| start)
                }
            }
        }
    }

    // -- word motions -----------------------------------------------------

    fn is_word_start(&self, byte: usize, big: bool) -> bool {
        let Some(class) = self.class_at(byte) else {
            return false;
        };
        if class == CharClass::Blank {
            return false;
        }
        let Some((prev_byte, _)) = self.prev_char(byte) else {
            return true;
        };
        match self.class_at(prev_byte) {
            Some(CharClass::Blank) | None => true,
            Some(prev_class) => !big && prev_class != class,
        }
    }

    fn is_word_end(&self, byte: usize, big: bool) -> bool {
        let Some(ch) = self.char_at(byte) else {
            return false;
        };
        let Some(class) = self.class_at(byte) else {
            return false;
        };
        if class == CharClass::Blank {
            return false;
        }
        let next_byte = byte + ch.len_utf8();
        let Some(next_class) = self.class_at(next_byte) else {
            return true;
        };
        match next_class {
            CharClass::Blank => true,
            next_class => !big && next_class != class,
        }
    }

    fn next_word_start(&self, from: usize, big: bool) -> Option<usize> {
        let first = self.char_at(from)?;
        let mut pos = from + first.len_utf8();
        loop {
            if pos > self.len() {
                return None;
            }
            if pos <= self.len() && self.is_empty_line_start(pos) && pos > from {
                return Some(pos);
            }
            if pos == self.len() {
                return None;
            }
            if self.is_word_start(pos, big) {
                return Some(pos);
            }
            let ch = self.char_at(pos)?;
            pos += ch.len_utf8();
        }
    }

    fn prev_word_start(&self, from: usize, big: bool) -> Option<usize> {
        let mut pos = self.prev_char(from)?.0;
        loop {
            if self.is_empty_line_start(pos) || self.is_word_start(pos, big) {
                return Some(pos);
            }
            if pos == 0 {
                return None;
            }
            pos = self.prev_char(pos)?.0;
        }
    }

    fn next_word_end(&self, from: usize, big: bool) -> Option<usize> {
        let first = self.char_at(from)?;
        let mut pos = from + first.len_utf8();
        while pos < self.len() {
            if self.is_word_end(pos, big) {
                return Some(pos);
            }
            let ch = self.char_at(pos)?;
            pos += ch.len_utf8();
        }
        None
    }

    fn prev_word_end(&self, from: usize, big: bool) -> Option<usize> {
        let mut pos = self.prev_char(from)?.0;
        loop {
            if self.is_empty_line_start(pos) || self.is_word_end(pos, big) {
                return Some(pos);
            }
            if pos == 0 {
                return None;
            }
            pos = self.prev_char(pos)?.0;
        }
    }

    fn word_forward_step(&self, from: usize, big: bool) -> Option<usize> {
        self.next_word_start(from, big)
            .or_else(|| (from < self.last_pos()).then_some(self.last_pos()))
    }

    fn word_end_forward_step(&self, from: usize, big: bool) -> Option<usize> {
        self.next_word_end(from, big)
            .or_else(|| (from < self.last_pos()).then_some(self.last_pos()))
    }

    fn word_backward_step(&self, from: usize, big: bool) -> Option<usize> {
        self.prev_word_start(from, big)
            .or_else(|| (from > 0).then_some(0))
    }

    fn word_end_backward_step(&self, from: usize, big: bool) -> Option<usize> {
        self.prev_word_end(from, big)
            .or_else(|| (from > 0).then_some(0))
    }

    /// Runs `step` up to `count` times. Word motions clamp: the result is
    /// the last position reached, provided at least one step moved.
    fn counted_word_motion(
        &self,
        count: usize,
        mut step: impl FnMut(usize) -> Option<usize>,
    ) -> Option<usize> {
        let mut pos = self.cursor;
        let mut moved = false;
        for _ in 0..count {
            match step(pos) {
                Some(next) if next != pos => {
                    pos = next;
                    moved = true;
                }
                _ => break,
            }
        }
        moved.then_some(pos)
    }

    fn word_step_plain(&self, from: usize, motion: Motion) -> Option<usize> {
        match motion {
            Motion::WordForward => self.word_forward_step(from, false),
            Motion::WordForwardBig => self.word_forward_step(from, true),
            Motion::WordBackward => self.word_backward_step(from, false),
            Motion::WordBackwardBig => self.word_backward_step(from, true),
            Motion::WordEndForward => self.word_end_forward_step(from, false),
            Motion::WordEndForwardBig => self.word_end_forward_step(from, true),
            Motion::WordEndBackward => self.word_end_backward_step(from, false),
            Motion::WordEndBackwardBig => self.word_end_backward_step(from, true),
            _ => None,
        }
    }

    /// Forward word origin adjustment (closed headers count as the fold,
    /// so the scan starts just before the first visible line after the
    /// fold, letting the normal step land on that line's first word).
    fn adjust_forward_word_origin(&self, origin: usize, hidden: &[Range<usize>]) -> Option<usize> {
        let last_line = self.total_lines().saturating_sub(1);
        let line = self.line_index_of_byte(origin);
        let range = hidden_range_containing(hidden, line)
            .or_else(|| hidden_range_starting_at(hidden, line.saturating_add(1)));
        let Some(range) = range else {
            return Some(origin);
        };
        if range.end > last_line {
            return None;
        }
        let after_start = self.line_start_of_index(range.end);
        Some(after_start.saturating_sub(1))
    }

    fn forward_word_origin_after_range(&self, range: &Range<usize>) -> Option<usize> {
        let last_line = self.total_lines().saturating_sub(1);
        if range.end > last_line {
            return None;
        }
        let after_start = self.line_start_of_index(range.end);
        Some(after_start.saturating_sub(1))
    }

    /// Backward word origin adjustment: from a closed header (or hidden
    /// origin) the scan starts before the fold, at the header line's start
    /// so the previous-word classifiers look at the line above it.
    fn adjust_backward_word_origin(&self, origin: usize, hidden: &[Range<usize>]) -> Option<usize> {
        let line = self.line_index_of_byte(origin);
        if hidden_range_starting_at(hidden, line.saturating_add(1)).is_some() {
            return Some(self.line_start_of(origin));
        }
        if let Some(range) = hidden_range_containing(hidden, line) {
            let header = range.start.saturating_sub(1);
            return Some(self.line_start_of_index(header));
        }
        Some(origin)
    }

    /// One counted word step with closed folds treated as one empty line
    /// (§4.2): the origin/landing adjust loop never consumes extra count.
    fn word_step_folded(
        &self,
        from: usize,
        motion: Motion,
        hidden: &[Range<usize>],
    ) -> Option<usize> {
        if hidden.is_empty() {
            return self.word_step_plain(from, motion);
        }
        let forward = matches!(
            motion,
            Motion::WordForward
                | Motion::WordForwardBig
                | Motion::WordEndForward
                | Motion::WordEndForwardBig
        );
        let origin = if forward {
            self.adjust_forward_word_origin(from, hidden)?
        } else {
            self.adjust_backward_word_origin(from, hidden)?
        };
        let mut target = self.word_step_plain(origin, motion)?;
        if forward {
            let limit = hidden.len().saturating_add(2);
            for _ in 0..limit {
                let line = self.line_index_of_byte(target);
                let Some(range) = hidden_range_containing(hidden, line) else {
                    break;
                };
                let origin = self.forward_word_origin_after_range(range)?;
                target = self.word_step_plain(origin, motion)?;
            }
            if hidden_range_containing(hidden, self.line_index_of_byte(target)).is_some() {
                return None;
            }
        } else if let Some(range) = hidden_range_containing(hidden, self.line_index_of_byte(target))
        {
            let header = range.start.saturating_sub(1);
            target = self.line_start_of_index(header);
        }
        Some(target)
    }

    fn counted_word_motion_folded(
        &self,
        count: usize,
        motion: Motion,
        hidden: &[Range<usize>],
    ) -> Option<usize> {
        self.counted_word_motion(count, |p| self.word_step_folded(p, motion, hidden))
    }

    // -- find motions -----------------------------------------------------

    fn line_range(&self, byte: usize) -> (usize, usize) {
        (self.line_start_of(byte), self.line_end_of(byte))
    }

    /// First occurrence of `ch` strictly after `from`, on the same line.
    fn find_after(&self, from: usize, ch: char) -> Option<usize> {
        let (_, end) = self.line_range(from);
        let first = self.char_at(from)?; // from is a char boundary < len here
        let mut pos = from + first.len_utf8();
        while pos < end {
            let c = self.char_at(pos)?;
            if c == ch {
                return Some(pos);
            }
            pos += c.len_utf8();
        }
        None
    }

    /// First occurrence of `ch` strictly before `from`, on the same line.
    fn find_before(&self, from: usize, ch: char) -> Option<usize> {
        let (start, _) = self.line_range(from);
        let mut pos = self.prev_char(from)?.0;
        loop {
            if pos < start {
                return None;
            }
            if self.char_at(pos)? == ch {
                return Some(pos);
            }
            if pos == start {
                return None;
            }
            pos = self.prev_char(pos)?.0;
        }
    }

    fn find_once(&self, from: usize, ch: char, backward: bool) -> Option<usize> {
        if backward {
            self.find_before(from, ch)
        } else {
            self.find_after(from, ch)
        }
    }

    /// Direct `f`/`F`/`t`/`T` with a count. Iterations continue searching
    /// from the *found* character, which is what makes `2to` land before
    /// the second `o` instead of getting stuck before the first.
    fn direct_find(&self, ch: char, backward: bool, till: bool, count: usize) -> Option<usize> {
        let mut pos = self.cursor;
        for _ in 0..count {
            pos = self.find_once(pos, ch, backward)?;
        }
        let found = pos;
        if !till {
            return Some(found);
        }
        if backward {
            let c = self.char_at(found)?;
            Some(found + c.len_utf8())
        } else {
            self.prev_char(found).map(|(start, _)| start)
        }
    }

    /// `;`/`,` repetition. A count of 1 (typed or default — Vim cannot tell
    /// them apart) repeats once, skipping the character `t`/`T` is sitting
    /// next to (the `cpoptions`-&nbsp;`;` behaviour). A count ≥ 2 jumps to
    /// the N-th occurrence strictly in the search direction, counting that
    /// adjacent character, and fails atomically when there are fewer.
    fn repeat_find(&self, last: LastFind, reverse: bool, count: usize) -> Option<usize> {
        let backward = last.backward ^ reverse;
        let till = last.kind == FindKind::Till;
        if count == 1 {
            let from = if till {
                self.skip_adjacent(self.cursor, backward)?
            } else {
                self.cursor
            };
            let found = self.find_once(from, last.ch, backward)?;
            return Some(self.till_adjust(found, backward, till));
        }
        // N-th occurrence strictly after/before the cursor.
        let mut pos = self.cursor;
        let mut found = 0usize;
        for _ in 0..count {
            found = self.find_once(pos, last.ch, backward)?;
            pos = found;
        }
        Some(self.till_adjust(found, backward, till))
    }

    /// For a repeated `t`/`T`, the search origin one extra char over, so
    /// the strict search excludes the character the previous find landed
    /// beside: forward searches strictly after the next char's start,
    /// backward searches strictly before the previous char's start.
    fn skip_adjacent(&self, from: usize, backward: bool) -> Option<usize> {
        if backward {
            let (start, _) = self.prev_char(from)?;
            (start >= self.line_start_of(from)).then_some(start)
        } else {
            let ch = self.char_at(from)?;
            let next = from + ch.len_utf8();
            (next <= self.line_end_of(from)).then_some(next)
        }
    }

    fn till_adjust(&self, found: usize, backward: bool, till: bool) -> usize {
        if !till {
            return found;
        }
        if backward {
            match self.char_at(found) {
                Some(ch) => found + ch.len_utf8(),
                None => found,
            }
        } else {
            self.prev_char(found).map_or(found, |(start, _)| start)
        }
    }

    // -- paragraph motions --------------------------------------------------

    fn next_line_start(&self, line_start: usize) -> Option<usize> {
        let end = self.line_end_of(line_start);
        (end < self.len()).then_some(end + 1)
    }

    fn prev_line_start(&self, line_start: usize) -> usize {
        // line_start > 0: the byte before it is the previous line's '\n'.
        self.line_start_of(line_start - 1)
    }

    /// One `}` step: cross the rest of the current paragraph (and the
    /// blank run first, when starting on a blank line) and land on the
    /// first empty line of the next blank run, or on the last position
    /// when there is none.
    fn paragraph_step_forward(&self, from: usize) -> Option<usize> {
        let start_line = self.line_start_of(from);
        let mut pos = start_line;
        while self.is_empty_line_start(pos) {
            match self.next_line_start(pos) {
                Some(next) => pos = next,
                None => break,
            }
        }
        loop {
            if pos > self.len() {
                break;
            }
            if self.is_empty_line_start(pos) {
                if pos == start_line {
                    break;
                }
                return Some(pos);
            }
            match self.next_line_start(pos) {
                Some(next) => pos = next,
                None => break,
            }
        }
        (from < self.last_pos()).then_some(self.last_pos())
    }

    /// One `{` step: mirror image of [`Engine::paragraph_step_forward`],
    /// landing on the last empty line of the preceding blank run.
    fn paragraph_step_backward(&self, from: usize) -> Option<usize> {
        let mut pos = self.line_start_of(from);
        if self.is_empty_line_start(pos) {
            while pos > 0 && self.is_empty_line_start(pos) {
                pos = self.prev_line_start(pos);
            }
        }
        while pos > 0 {
            let above = self.prev_line_start(pos);
            if self.is_empty_line_start(above) {
                return Some(above);
            }
            pos = above;
        }
        (from > 0).then_some(0)
    }

    /// `H`/`M`/`L` (#528): land on the first non-blank of the
    /// top/middle/bottom screen line. Counts offset from the
    /// edges (`2H` is one below the top, `2L` one above the
    /// bottom); `M` ignores its count. Targets clamp to the
    /// buffer's last line.
    fn screen_motion(&self, ctx: &MotionContext, count: usize, which: ScreenPos) -> Option<usize> {
        let height = ctx.page_lines.max(1);
        let hidden = &ctx.hidden_lines;
        if hidden.is_empty() {
            let top = ctx.viewport_top;
            let line = match which {
                ScreenPos::Top => top.saturating_add(count - 1),
                ScreenPos::Middle => top.saturating_add(height / 2),
                ScreenPos::Bottom => top
                    .saturating_add(height - 1)
                    .saturating_sub(count - 1)
                    .max(top),
            };
            let last_line = self.text.bytes().filter(|&b| b == b'\n').count();
            let line = line.min(last_line);
            let start = self.move_down(0, line);
            return Some(self.first_nonblank_of_line(start));
        }
        let total_lines = self.total_lines();
        let top = normalize_visible_line(hidden, ctx.viewport_top);
        let top_index = visible_line_index(hidden, top);
        let last_visible = total_lines
            .saturating_sub(hidden_total_lines(hidden))
            .saturating_sub(1);
        let index = match which {
            ScreenPos::Top => top_index.saturating_add(count - 1),
            ScreenPos::Middle => top_index.saturating_add(height / 2),
            ScreenPos::Bottom => top_index
                .saturating_add(height - 1)
                .saturating_sub(count - 1)
                .max(top_index),
        };
        let line = visible_line_at_index(hidden, index.min(last_visible), total_lines);
        let start = self.move_down(0, line);
        Some(self.first_nonblank_of_line(start))
    }

    fn counted_paragraph(&self, count: usize, forward: bool) -> Option<usize> {
        let mut pos = self.cursor;
        for _ in 0..count {
            pos = if forward {
                self.paragraph_step_forward(pos)?
            } else {
                self.paragraph_step_backward(pos)?
            };
        }
        Some(pos)
    }

    // -- sections and unmatched braces ----------------------------------
    // (`[[`/`]]`/`][`/`[]`/`[{`/`]}`, #523.)

    /// One `[[`-family step: the nearest line start strictly
    /// before (resp. after) `from`'s line whose first byte is
    /// `brace` (Vim requires column 1).
    fn section_step(&self, from: usize, brace: u8, forward: bool) -> Option<usize> {
        let bytes = self.text.as_bytes();
        let cur = self.line_start_of(from);
        if forward {
            let mut pos = self.next_line_start(cur)?;
            loop {
                if bytes.get(pos) == Some(&brace) {
                    return Some(pos);
                }
                pos = self.next_line_start(pos)?;
            }
        } else {
            let mut pos = cur;
            while pos > 0 {
                pos = self.prev_line_start(pos);
                if bytes.get(pos) == Some(&brace) {
                    return Some(pos);
                }
            }
            None
        }
    }

    fn counted_section(&self, count: usize, brace: u8, forward: bool) -> Option<usize> {
        let mut pos = self.cursor;
        for _ in 0..count {
            pos = self.section_step(pos, brace, forward)?;
        }
        Some(pos)
    }

    /// One `[{` step: scan backward from just before `from`,
    /// skipping braces whose partner lies between them and
    /// `from`; the first `{` at depth 0 is unmatched in Vim's
    /// sense. `]}` mirrors it forward.
    fn unmatched_brace_step(&self, from: usize, forward: bool) -> Option<usize> {
        let bytes = self.text.as_bytes();
        let mut depth = 0i64;
        if forward {
            let mut i = from + 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => {
                        if depth == 0 {
                            return Some(i);
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        } else {
            let mut i = from;
            while i > 0 {
                i -= 1;
                match bytes[i] {
                    b'}' => depth += 1,
                    b'{' => {
                        if depth == 0 {
                            return Some(i);
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
            None
        }
    }

    fn counted_unmatched_brace(&self, count: usize, forward: bool) -> Option<usize> {
        let mut pos = self.cursor;
        for _ in 0..count {
            pos = self.unmatched_brace_step(pos, forward)?;
        }
        Some(pos)
    }

    // -- sentences -------------------------------------------------------

    /// Byte offsets where sentences start: the first non-blank of
    /// the buffer, and the first non-blank after each `.`/`!`/`?`
    /// terminator followed by a blank or EOF. This mirrors the
    /// char-level `sentence_spans` definition the `is`/`as` text
    /// objects use (`operator.rs`), plus the trailing unterminated
    /// sentence, which Vim motions also land on. Byte scanning is
    /// safe: the delimiter/blank bytes never occur inside a
    /// multi-byte char.
    fn sentence_starts(&self) -> Vec<usize> {
        let bytes = self.text.as_bytes();
        let mut starts = Vec::new();
        let mut i = 0usize;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
            i += 1;
        }
        if i >= bytes.len() {
            return starts;
        }
        starts.push(i);
        while i < bytes.len() {
            if matches!(bytes[i], b'.' | b'!' | b'?')
                && (i + 1 >= bytes.len() || matches!(bytes[i + 1], b' ' | b'\t' | b'\n'))
            {
                let mut next = i + 1;
                while next < bytes.len() && matches!(bytes[next], b' ' | b'\t' | b'\n') {
                    next += 1;
                }
                if next < bytes.len() {
                    starts.push(next);
                }
                i = next;
            } else {
                i += 1;
            }
        }
        starts
    }

    fn counted_sentence(&self, count: usize, forward: bool) -> Option<usize> {
        let starts = self.sentence_starts();
        let mut pos = self.cursor;
        for _ in 0..count {
            pos = if forward {
                *starts.iter().find(|&&s| s > pos)?
            } else {
                *starts.iter().rev().find(|&&s| s < pos)?
            };
        }
        Some(pos)
    }

    // -- percent ------------------------------------------------------------

    fn bracket_pair(ch: char) -> Option<(char, char, bool)> {
        match ch {
            '(' => Some(('(', ')', true)),
            ')' => Some(('(', ')', false)),
            '[' => Some(('[', ']', true)),
            ']' => Some(('[', ']', false)),
            '{' => Some(('{', '}', true)),
            '}' => Some(('{', '}', false)),
            _ => None,
        }
    }

    fn percent_bracket(&self) -> Option<usize> {
        let (_line_start, line_end) = self.line_range(self.cursor);
        // The bracket under the cursor, else the first bracket at or after
        // it on this line (Vim's wording: "after or under").
        let mut pos = self.cursor;
        let initial = loop {
            if pos >= line_end {
                return None;
            }
            let ch = self.char_at(pos)?;
            if Self::bracket_pair(ch).is_some() {
                break (ch, pos);
            }
            pos += ch.len_utf8();
        };
        let (ch, start) = initial;
        let (open, close, is_open) = Self::bracket_pair(ch)?;
        if is_open {
            let mut depth = 0usize;
            let mut p = start;
            while p < self.len() {
                let c = self.char_at(p)?;
                if c == open {
                    depth += 1;
                } else if c == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(p);
                    }
                }
                p += c.len_utf8();
            }
            None
        } else {
            let mut depth = 0usize;
            let mut p = start;
            loop {
                let c = self.char_at(p)?;
                if c == close {
                    depth += 1;
                } else if c == open {
                    depth -= 1;
                    if depth == 0 {
                        return Some(p);
                    }
                }
                if p == 0 {
                    return None;
                }
                p = self.prev_char(p)?.0;
            }
        }
    }

    fn percent_line(&self, count: usize) -> Option<usize> {
        if count > 100 {
            return None;
        }
        let lines = self.total_lines();
        // Vim's formula: (count * number-of-lines + 99) / 100, clamped.
        let line_number = (count as u128 * lines as u128).div_ceil(100) as usize;
        let line_number = line_number.clamp(1, lines);
        let start = self.move_down(0, line_number - 1);
        Some(self.first_nonblank_of_line(start))
    }

    // -- dispatch -----------------------------------------------------------

    fn dispatch(&self, spec: MotionSpec, ctx: &MotionContext) -> Option<usize> {
        let count = spec.repeat_count();
        let cursor = self.cursor;
        let line_start = self.line_start_of(cursor);
        match spec.motion {
            Motion::Left => {
                if cursor == line_start {
                    return None;
                }
                let mut pos = cursor;
                for _ in 0..count {
                    if pos == line_start {
                        break;
                    }
                    pos = self.prev_char(pos)?.0;
                }
                Some(pos)
            }
            Motion::Right => {
                // Content end: `l` must not step onto a CRLF `'\r'`.
                let end = self.content_end_of(cursor);
                if cursor >= end {
                    return None;
                }
                let mut pos = cursor;
                for _ in 0..count {
                    // The cursor sits *on* a character; moving right is
                    // only possible when a character follows it.
                    let ch = self.char_at(pos)?;
                    let next = pos + ch.len_utf8();
                    if next >= end {
                        break;
                    }
                    pos = next;
                }
                if pos == cursor {
                    None
                } else {
                    Some(pos)
                }
            }
            Motion::Down | Motion::Up => {
                let forward = spec.motion == Motion::Down;
                let target_start = if forward {
                    self.move_down_visible(line_start, count, &ctx.hidden_lines)
                } else {
                    self.move_up_visible(line_start, count, &ctx.hidden_lines)
                };
                if target_start == line_start {
                    return None;
                }
                let col = match ctx.goal_column {
                    GoalColumn::Column(c) => {
                        let end = self.content_end_of(target_start);
                        let line_len = self.text[target_start..end].chars().count();
                        if line_len == 0 {
                            0
                        } else {
                            c.min(line_len - 1)
                        }
                    }
                    GoalColumn::EndOfLine => {
                        let end = self.content_end_of(target_start);
                        if end == target_start {
                            0
                        } else {
                            self.text[target_start..end].chars().count() - 1
                        }
                    }
                };
                Some(self.byte_at_col(target_start, col))
            }
            Motion::WordForward => {
                self.counted_word_motion_folded(count, Motion::WordForward, &ctx.hidden_lines)
            }
            Motion::WordForwardBig => {
                self.counted_word_motion_folded(count, Motion::WordForwardBig, &ctx.hidden_lines)
            }
            Motion::WordBackward => {
                self.counted_word_motion_folded(count, Motion::WordBackward, &ctx.hidden_lines)
            }
            Motion::WordBackwardBig => {
                self.counted_word_motion_folded(count, Motion::WordBackwardBig, &ctx.hidden_lines)
            }
            Motion::WordEndForward => {
                self.counted_word_motion_folded(count, Motion::WordEndForward, &ctx.hidden_lines)
            }
            Motion::WordEndForwardBig => {
                self.counted_word_motion_folded(count, Motion::WordEndForwardBig, &ctx.hidden_lines)
            }
            Motion::WordEndBackward => {
                self.counted_word_motion_folded(count, Motion::WordEndBackward, &ctx.hidden_lines)
            }
            Motion::WordEndBackwardBig => self.counted_word_motion_folded(
                count,
                Motion::WordEndBackwardBig,
                &ctx.hidden_lines,
            ),
            Motion::LineStart => Some(line_start),
            Motion::FirstNonBlank => Some(self.first_nonblank_of_line(line_start)),
            Motion::NextLineFirstNonBlank => {
                let target_start = self.move_down_visible(line_start, count, &ctx.hidden_lines);
                if target_start == line_start {
                    return None;
                }
                Some(self.first_nonblank_of_line(target_start))
            }
            Motion::PrevLineFirstNonBlank => {
                let target_start = self.move_up_visible(line_start, count, &ctx.hidden_lines);
                if target_start == line_start {
                    return None;
                }
                Some(self.first_nonblank_of_line(target_start))
            }
            Motion::DownLinesFirstNonBlank => {
                // `count - 1` lines down (absent count = current
                // line), clamped at the last line; never fails —
                // on a single-line buffer it still lands on the
                // first non-blank (#724).
                let target_start = self.move_down_visible(line_start, count - 1, &ctx.hidden_lines);
                Some(self.first_nonblank_of_line(target_start))
            }
            Motion::Column => {
                let col0 = spec.count.map_or(0, |n| n.get() - 1);
                Some(self.byte_at_col(line_start, col0))
            }
            Motion::LineEnd => {
                if count >= 2 && self.line_end_of(cursor) == self.len() {
                    // Vim: a count ≥ 2 on the last line is an error.
                    return None;
                }
                let target_start = self.move_down_visible(line_start, count - 1, &ctx.hidden_lines);
                Some(self.last_char_of_line(target_start))
            }
            Motion::LastNonBlank => {
                if count >= 2 && self.line_end_of(cursor) == self.len() {
                    // Like `$`: a count ≥ 2 on the last line is an error.
                    return None;
                }
                let target_start = self.move_down_visible(line_start, count - 1, &ctx.hidden_lines);
                Some(self.last_nonblank_of_line(target_start))
            }
            Motion::FirstLine => {
                let lines = self.total_lines();
                let target_line = match spec.count {
                    Some(n) => n.get().min(lines) - 1,
                    None => 0,
                };
                let target_line = normalize_visible_line(&ctx.hidden_lines, target_line);
                let target = self.move_down(0, target_line);
                Some(self.first_nonblank_of_line(target))
            }
            Motion::LastLine => {
                let lines = self.total_lines();
                let target_line = match spec.count {
                    Some(n) => n.get().min(lines) - 1,
                    // Uncounted `G` is class A: the last visible line
                    // (its header when the file's last line is hidden).
                    None => lines.saturating_sub(1),
                };
                let target_line = normalize_visible_line(&ctx.hidden_lines, target_line);
                let target = self.move_down(0, target_line);
                Some(self.first_nonblank_of_line(target))
            }
            Motion::FindChar(ch) => self.direct_find(ch, false, false, count),
            Motion::FindCharBackward(ch) => self.direct_find(ch, true, false, count),
            Motion::TillChar(ch) => self.direct_find(ch, false, true, count),
            Motion::TillCharBackward(ch) => self.direct_find(ch, true, true, count),
            Motion::RepeatFind => {
                let last = ctx.last_find?;
                self.repeat_find(last, false, count)
            }
            Motion::RepeatFindReverse => {
                let last = ctx.last_find?;
                self.repeat_find(last, true, count)
            }
            Motion::Percent => match spec.count {
                Some(n) => self.percent_line(n.get()),
                None => self.percent_bracket(),
            },
            Motion::ScreenTop => self.screen_motion(ctx, count, ScreenPos::Top),
            Motion::ScreenMiddle => self.screen_motion(ctx, count, ScreenPos::Middle),
            Motion::ScreenBottom => self.screen_motion(ctx, count, ScreenPos::Bottom),
            Motion::ParagraphForward => self.counted_paragraph(count, true),
            Motion::ParagraphBackward => self.counted_paragraph(count, false),
            Motion::SectionOpenBackward => self.counted_section(count, b'{', false),
            Motion::SectionOpenForward => self.counted_section(count, b'{', true),
            Motion::SectionCloseForward => self.counted_section(count, b'}', true),
            Motion::SectionCloseBackward => self.counted_section(count, b'}', false),
            Motion::UnmatchedBraceBackward => self.counted_unmatched_brace(count, false),
            Motion::UnmatchedBraceForward => self.counted_unmatched_brace(count, true),
            Motion::SentenceForward => self.counted_sentence(count, true),
            Motion::SentenceBackward => self.counted_sentence(count, false),
            Motion::MarkToLine(ch) => {
                let (line, _) = ctx.marks.get(&ch)?;
                let start = self.move_down(0, *line);
                Some(self.first_nonblank_of_line(start))
            }
            Motion::MarkToExact(ch) => {
                let (line, col) = ctx.marks.get(&ch)?;
                let start = self.move_down(0, *line);
                Some(self.byte_at_col(start, *col))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_keys(text: &str, cursor: usize, keys: &str) -> Option<usize> {
        let mut ctx = MotionContext::default();
        let spec = parse_motion(keys).unwrap_or_else(|| panic!("test keys {keys:?} should parse"));
        apply_motion(text, cursor, spec, &mut ctx)
    }

    fn apply_seq(text: &str, mut cursor: usize, keys_seq: &[&str]) -> Vec<Option<usize>> {
        let mut ctx = MotionContext::default();
        keys_seq
            .iter()
            .map(|keys| {
                let spec = parse_motion(keys).unwrap();
                let result = apply_motion(text, cursor, spec, &mut ctx);
                if let Some(next) = result {
                    cursor = next;
                }
                result
            })
            .collect()
    }

    struct Case {
        name: &'static str,
        text: &'static str,
        cursor: usize,
        keys: &'static str,
        expected: Option<usize>,
    }

    // Expectations are char offsets cross-checked against Vim 9.1 with
    // `vim -Nu NONE -es` (byte columns converted to char offsets).
    const CASES: &[Case] = &[
        // h j k l
        Case { name: "h at line start fails", text: "abc", cursor: 0, keys: "h", expected: None },
        Case { name: "h", text: "abc", cursor: 2, keys: "h", expected: Some(1) },
        Case { name: "3h clamps", text: "abc", cursor: 2, keys: "3h", expected: Some(0) },
        Case { name: "l at eol fails", text: "abc", cursor: 2, keys: "l", expected: None },
        Case { name: "3l clamps to last char", text: "abcdefghij", cursor: 4, keys: "3l", expected: Some(7) },
        Case { name: "l on empty line fails", text: "\nx", cursor: 0, keys: "l", expected: None },
        Case { name: "h on empty line fails", text: "x\n\ny", cursor: 2, keys: "h", expected: None },
        Case { name: "j at last line fails", text: "ab\ncd", cursor: 3, keys: "j", expected: None },
        Case { name: "k at first line fails", text: "ab\ncd", cursor: 0, keys: "k", expected: None },
        Case { name: "99j clamps to last line", text: "abc\nde\nfghi", cursor: 0, keys: "99j", expected: Some(7) },
        Case { name: "99k clamps to first line", text: "abc\nde\nfghi", cursor: 7, keys: "99k", expected: Some(0) },
        // small words
        Case { name: "w basic", text: "hello world foo", cursor: 0, keys: "w", expected: Some(6) },
        Case { name: "2w", text: "hello world foo", cursor: 0, keys: "2w", expected: Some(12) },
        Case { name: "w from word end", text: "hello world foo", cursor: 4, keys: "w", expected: Some(6) },
        Case { name: "w mid-word", text: "hello world foo", cursor: 2, keys: "w", expected: Some(6) },
        Case { name: "w from last word clamps to last char", text: "hello world", cursor: 6, keys: "w", expected: Some(10) },
        Case { name: "3w clamps", text: "hello world", cursor: 0, keys: "3w", expected: Some(10) },
        Case { name: "w at last char fails", text: "hello world", cursor: 10, keys: "w", expected: None },
        Case { name: "e basic", text: "hello world foo", cursor: 0, keys: "e", expected: Some(4) },
        Case { name: "e from word end", text: "hello world foo", cursor: 4, keys: "e", expected: Some(10) },
        Case { name: "e at last char fails", text: "hello world", cursor: 10, keys: "e", expected: None },
        Case { name: "b basic", text: "hello world foo", cursor: 6, keys: "b", expected: Some(0) },
        Case { name: "b mid-word", text: "hello world foo", cursor: 8, keys: "b", expected: Some(6) },
        Case { name: "b at buffer start fails", text: "hello world", cursor: 0, keys: "b", expected: None },
        Case { name: "3b clamps", text: "foo bar baz", cursor: 10, keys: "3b", expected: Some(0) },
        Case { name: "ge from word start", text: "hello world foo", cursor: 6, keys: "ge", expected: Some(4) },
        Case { name: "ge mid-word", text: "hello world foo", cursor: 8, keys: "ge", expected: Some(4) },
        Case { name: "2ge", text: "foo bar baz", cursor: 10, keys: "2ge", expected: Some(2) },
        // punctuation classes (small word)
        Case { name: "w onto punctuation", text: "foo.bar baz", cursor: 0, keys: "w", expected: Some(3) },
        Case { name: "w punctuation to word", text: "foo.bar baz", cursor: 3, keys: "w", expected: Some(4) },
        Case { name: "e to word end before punctuation", text: "foo.bar baz", cursor: 0, keys: "e", expected: Some(2) },
        Case { name: "W skips punctuation", text: "foo.bar baz", cursor: 0, keys: "W", expected: Some(8) },
        Case { name: "E to WORD end", text: "foo.bar baz", cursor: 0, keys: "E", expected: Some(6) },
        Case { name: "B to WORD start", text: "foo.bar baz", cursor: 8, keys: "B", expected: Some(0) },
        Case { name: "b to small word start", text: "foo.bar baz", cursor: 8, keys: "b", expected: Some(4) },
        Case { name: "gE to WORD end back", text: "foo.bar baz", cursor: 8, keys: "gE", expected: Some(6) },
        Case { name: "ge to word end back", text: "foo.bar baz", cursor: 8, keys: "ge", expected: Some(6) },
        Case { name: "w punct run", text: "a  ++  b", cursor: 0, keys: "w", expected: Some(3) },
        Case { name: "w punct run to word", text: "a  ++  b", cursor: 3, keys: "w", expected: Some(7) },
        Case { name: "e punct run", text: "a  ++  b", cursor: 0, keys: "e", expected: Some(4) },
        Case { name: "e inside punct run", text: "a  ++  b", cursor: 3, keys: "e", expected: Some(4) },
        Case { name: "underscore is word char", text: "foo_bar baz", cursor: 0, keys: "w", expected: Some(8) },
        Case { name: "w digits then punct", text: "x = 42 + y", cursor: 0, keys: "w", expected: Some(2) },
        Case { name: "w number to punct", text: "x = 42 + y", cursor: 4, keys: "w", expected: Some(7) },
        Case { name: "w punct to word", text: "x = 42 + y", cursor: 7, keys: "w", expected: Some(9) },
        Case { name: "w tab separator", text: "a\tb\tc", cursor: 0, keys: "w", expected: Some(2) },
        // crossing lines, empty lines as words
        Case { name: "w crosses line", text: "hello\nworld", cursor: 0, keys: "w", expected: Some(6) },
        Case { name: "w stops on empty line", text: "hello\n\nworld", cursor: 0, keys: "w", expected: Some(6) },
        Case { name: "2w crosses empty line", text: "hello\n\nworld", cursor: 0, keys: "2w", expected: Some(7) },
        Case { name: "e skips empty line", text: "ab\n\ncd", cursor: 1, keys: "e", expected: Some(5) },
        Case { name: "w on empty line", text: "\nabc", cursor: 0, keys: "w", expected: Some(1) },
        Case { name: "e on empty line", text: "\nabc", cursor: 0, keys: "e", expected: Some(3) },
        Case { name: "b onto empty line", text: "ab\n\ncd", cursor: 4, keys: "b", expected: Some(3) },
        Case { name: "ge onto empty line", text: "ab\n\ncd", cursor: 4, keys: "ge", expected: Some(3) },
        Case { name: "w after trailing spaces", text: "hello   \nworld", cursor: 0, keys: "w", expected: Some(9) },
        Case { name: "w from leading spaces", text: "   foo bar", cursor: 0, keys: "w", expected: Some(3) },
        Case { name: "w onto trailing empty line", text: "ab\n", cursor: 0, keys: "w", expected: Some(3) },
        Case { name: "b from trailing empty line", text: "ab\n", cursor: 3, keys: "b", expected: Some(0) },
        Case { name: "ge from trailing empty line", text: "ab\n", cursor: 3, keys: "ge", expected: Some(1) },
        Case { name: "e from trailing empty line fails", text: "ab\n", cursor: 3, keys: "e", expected: None },
        Case { name: "e on spaces-only line", text: "ab\n   \ncd", cursor: 4, keys: "e", expected: Some(8) },
        Case { name: "w on spaces-only line", text: "ab\n   \ncd", cursor: 4, keys: "w", expected: Some(7) },
        Case { name: "b on spaces-only line", text: "ab\n   \ncd", cursor: 4, keys: "b", expected: Some(0) },
        Case { name: "e crosses lines", text: "hello\nworld", cursor: 4, keys: "e", expected: Some(10) },
        Case { name: "b crosses lines", text: "hello\nworld", cursor: 6, keys: "b", expected: Some(0) },
        Case { name: "ge crosses lines", text: "hello\nworld", cursor: 6, keys: "ge", expected: Some(4) },
        // 0 ^ $
        Case { name: "$ basic", text: "    hello world   \n        foo\n\n  bar baz  ", cursor: 0, keys: "$", expected: Some(17) },
        Case { name: "2$ down inclusive", text: "    hello world   \n        foo\n\n  bar baz  ", cursor: 0, keys: "2$", expected: Some(29) },
        Case { name: "3$ onto empty line", text: "    hello world   \n        foo\n\n  bar baz  ", cursor: 0, keys: "3$", expected: Some(31) },
        Case { name: "$ on empty line", text: "abc\n\ndef", cursor: 4, keys: "$", expected: Some(4) },
        Case { name: "2$ on last line fails", text: "abc\ndef", cursor: 5, keys: "2$", expected: None },
        Case { name: "99$ clamps to last line end", text: "abc\nde", cursor: 0, keys: "99$", expected: Some(5) },
        // g_ (last non-blank, #755): unlike $, trailing blanks are skipped.
        Case { name: "g_ basic last non-blank", text: "ab  \n", cursor: 0, keys: "g_", expected: Some(1) },
        Case { name: "$ lands on last blank", text: "ab  \n", cursor: 0, keys: "$", expected: Some(3) },
        Case { name: "g_ skips tab blanks", text: "ab\t \ncd", cursor: 0, keys: "g_", expected: Some(1) },
        Case { name: "g_ no trailing blanks", text: "abcd\nx", cursor: 0, keys: "g_", expected: Some(3) },
        Case { name: "g_ already at target succeeds", text: "ab  ", cursor: 1, keys: "g_", expected: Some(1) },
        Case { name: "2g_ one line down", text: "ab  \ncd  \nef", cursor: 0, keys: "2g_", expected: Some(6) },
        Case { name: "3g_ two lines down", text: "ab  \ncd  \nef  ", cursor: 0, keys: "3g_", expected: Some(11) },
        Case { name: "99g_ clamps to last line", text: "ab  \ncd", cursor: 0, keys: "99g_", expected: Some(6) },
        Case { name: "2g_ on last line fails", text: "ab\ncd  ", cursor: 3, keys: "2g_", expected: None },
        Case { name: "g_ all-blank line to line start", text: "ab\n   \ncd", cursor: 0, keys: "2g_", expected: Some(3) },
        Case { name: "g_ empty line", text: "ab\n\ncd", cursor: 3, keys: "g_", expected: Some(3) },
        Case { name: "g_ CRLF excludes CR over blanks", text: "ab  \r\ncd", cursor: 0, keys: "g_", expected: Some(1) },
        Case { name: "g_ CRLF no trailing blanks", text: "ab\r\ncd", cursor: 0, keys: "g_", expected: Some(1) },
        Case { name: "g_ CRLF all-blank line", text: "ab\n   \r\ncd", cursor: 0, keys: "2g_", expected: Some(3) },
        Case { name: "g_ CRLF count down", text: "ab  \r\ncd  \r\nef", cursor: 0, keys: "2g_", expected: Some(7) },
        Case { name: "empty buffer g_ succeeds at 0", text: "", cursor: 0, keys: "g_", expected: Some(0) },
        Case { name: "^ basic", text: "    hello world", cursor: 9, keys: "^", expected: Some(4) },
        Case { name: "^ ignores count", text: "    hello world", cursor: 9, keys: "2^", expected: Some(4) },
        Case { name: "^ all-blank line to last char", text: "   \nx", cursor: 1, keys: "^", expected: Some(2) },
        Case { name: "^ empty line", text: "abc\n\ndef", cursor: 4, keys: "^", expected: Some(4) },
        Case { name: "0 basic", text: "    hello", cursor: 6, keys: "0", expected: Some(0) },
        // gg / G
        Case { name: "gg to first non-blank", text: "  abc\ndef", cursor: 4, keys: "gg", expected: Some(2) },
        Case { name: "3gg", text: "abc\ndef\n  ghi", cursor: 0, keys: "3gg", expected: Some(10) },
        Case { name: "99gg clamps", text: "abc\ndef", cursor: 0, keys: "99gg", expected: Some(4) },
        Case { name: "G to last line first non-blank", text: "abc\n  def", cursor: 0, keys: "G", expected: Some(6) },
        Case { name: "1G is first line", text: "abc\ndef\nghi", cursor: 5, keys: "1G", expected: Some(0) },
        Case { name: "2G", text: "abc\n  def\nghi", cursor: 11, keys: "2G", expected: Some(6) },
        Case { name: "99G clamps", text: "abc\ndef", cursor: 0, keys: "99G", expected: Some(4) },
        // f F t T (direct, fresh ctx)
        Case { name: "fo", text: "hello world hello", cursor: 0, keys: "fo", expected: Some(4) },
        Case { name: "2fo", text: "hello world hello", cursor: 0, keys: "2fo", expected: Some(7) },
        Case { name: "fz missing fails", text: "hello world hello", cursor: 0, keys: "fz", expected: None },
        Case { name: "Fl", text: "hello world hello", cursor: 16, keys: "Fl", expected: Some(15) },
        Case { name: "to", text: "hello world hello", cursor: 0, keys: "to", expected: Some(3) },
        Case { name: "to from on-char", text: "hello world hello", cursor: 4, keys: "to", expected: Some(6) },
        Case { name: "Tl", text: "hello world hello", cursor: 12, keys: "Tl", expected: Some(10) },
        Case { name: "Tl no-move success", text: "hello world hello", cursor: 16, keys: "Tl", expected: Some(16) },
        Case { name: "th skips own char", text: "hello world hello", cursor: 0, keys: "th", expected: Some(11) },
        Case { name: "tl no-move success", text: "hello world hello", cursor: 2, keys: "tl", expected: Some(2) },
        Case { name: "fl finds next", text: "hello world hello", cursor: 2, keys: "fl", expected: Some(3) },
        Case { name: "fl from on-char", text: "hello world hello", cursor: 3, keys: "fl", expected: Some(9) },
        Case { name: "2to counted till", text: "hello world hello", cursor: 0, keys: "2to", expected: Some(6) },
        Case { name: "3to counted till", text: "hello world hello", cursor: 0, keys: "3to", expected: Some(15) },
        Case { name: "4to fails atomically", text: "hello world hello", cursor: 0, keys: "4to", expected: None },
        Case { name: "4fo fails atomically", text: "hello world hello", cursor: 0, keys: "4fo", expected: None },
        Case { name: "3fo", text: "hello world hello", cursor: 0, keys: "3fo", expected: Some(16) },
        Case { name: "2Tl counted till back", text: "hello world hello", cursor: 16, keys: "2Tl", expected: Some(15) },
        Case { name: "3Tl counted till back", text: "hello world hello", cursor: 16, keys: "3Tl", expected: Some(10) },
        Case { name: "f does not cross lines", text: "abc\ndef", cursor: 0, keys: "fd", expected: None },
        Case { name: "F newline at line start fails", text: "ab\ncd", cursor: 3, keys: "F\n", expected: None },
        Case { name: "f newline never found in line", text: "ab\ncd", cursor: 0, keys: "f\n", expected: None },
        Case { name: "f space", text: "hello world", cursor: 0, keys: "f ", expected: Some(5) },
        Case { name: "; with no remembered find fails", text: "hello", cursor: 0, keys: ";", expected: None },
        Case { name: ", with no remembered find fails", text: "hello", cursor: 0, keys: ",", expected: None },
        // %
        Case { name: "% open to close", text: "fn(a, b(c, d), e)", cursor: 2, keys: "%", expected: Some(16) },
        Case { name: "% close to open", text: "fn(a, b(c, d), e)", cursor: 16, keys: "%", expected: Some(2) },
        Case { name: "% inner from inside", text: "fn(a, b(c, d), e)", cursor: 8, keys: "%", expected: Some(7) },
        Case { name: "% forward search", text: "hello (world)", cursor: 0, keys: "%", expected: Some(12) },
        Case { name: "% forward finds closer", text: "hello (world)", cursor: 7, keys: "%", expected: Some(6) },
        Case { name: "% after close fails", text: "(a) b", cursor: 3, keys: "%", expected: None },
        Case { name: "% later pair", text: "(a) (b)", cursor: 3, keys: "%", expected: Some(6) },
        Case { name: "% unmatched open fails", text: "(a b", cursor: 0, keys: "%", expected: None },
        Case { name: "% unmatched close fails", text: "a b)", cursor: 3, keys: "%", expected: None },
        Case { name: "% nested", text: "((x))", cursor: 0, keys: "%", expected: Some(4) },
        Case { name: "% from inside nested", text: "((x))", cursor: 2, keys: "%", expected: Some(1) },
        Case { name: "% mixed types paren", text: "([)]", cursor: 0, keys: "%", expected: Some(2) },
        Case { name: "% mixed types bracket", text: "([)]", cursor: 1, keys: "%", expected: Some(3) },
        Case { name: "% square", text: "x = [1, 2]", cursor: 4, keys: "%", expected: Some(9) },
        Case { name: "% multiline curly", text: "{\n  x\n}", cursor: 0, keys: "%", expected: Some(6) },
        Case { name: "% multiline back", text: "{\n  x\n}", cursor: 6, keys: "%", expected: Some(0) },
        Case { name: "% match on later line", text: "(a\nb)", cursor: 0, keys: "%", expected: Some(4) },
        Case { name: "% no bracket on line fails", text: "abc\n(x)", cursor: 0, keys: "%", expected: None },
        Case { name: "50% line formula", text: "line1xxxxx\nline2xxxxx\nline3xxxxx\nline4xxxxx\nline5xxxxx\nline6xxxxx\nline7xxxxx\nline8xxxxx\nline9xxxxx\nline10xxxx", cursor: 2, keys: "50%", expected: Some(44) },
        Case { name: "99% last line", text: "line1xxxxx\nline2xxxxx\nline3xxxxx\nline4xxxxx\nline5xxxxx\nline6xxxxx\nline7xxxxx\nline8xxxxx\nline9xxxxx\nline10xxxx", cursor: 2, keys: "99%", expected: Some(99) },
        Case { name: "101% fails", text: "a\nb\nc", cursor: 0, keys: "101%", expected: None },
        Case { name: "50% first non-blank", text: "x\n  abcdefghij\nx\nx", cursor: 0, keys: "50%", expected: Some(4) },
        // paragraphs
        Case { name: "} to empty line", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 0, keys: "}", expected: Some(8) },
        Case { name: "2} to second empty line", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 0, keys: "2}", expected: Some(20) },
        Case { name: "} from empty line", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 8, keys: "}", expected: Some(20) },
        Case { name: "} from paragraph", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 9, keys: "}", expected: Some(20) },
        Case { name: "} at end falls to last char", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 22, keys: "}", expected: Some(25) },
        Case { name: "} at last char fails", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 25, keys: "}", expected: None },
        Case { name: "{ to empty line", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 9, keys: "{", expected: Some(8) },
        Case { name: "2{ back", text: "one\ntwo\n\nthree\nfour\n\n\nfive", cursor: 22, keys: "2{", expected: Some(8) },
        Case { name: "{ at start fails", text: "one\ntwo", cursor: 0, keys: "{", expected: None },
        Case { name: "} no blank falls to last char", text: "one\ntwo\nthree", cursor: 1, keys: "}", expected: Some(12) },
        Case { name: "2} beyond virtual end fails", text: "one\ntwo\nthree", cursor: 1, keys: "2}", expected: None },
        Case { name: "2} one blank then virtual end", text: "one\n\nthree", cursor: 0, keys: "2}", expected: Some(9) },
        Case { name: "3} beyond virtual end fails", text: "one\n\nthree", cursor: 0, keys: "3}", expected: None },
        Case { name: "{ no blank falls to first char", text: "one\ntwo\nthree", cursor: 12, keys: "{", expected: Some(0) },
        Case { name: "2{ beyond virtual start fails", text: "one\ntwo\nthree", cursor: 12, keys: "2{", expected: None },
        Case { name: "spaces-only line is not a paragraph break", text: "one\n   \ntwo", cursor: 0, keys: "}", expected: Some(10) },
        Case { name: "tab-only line is not a paragraph break", text: "one\n\t\ntwo", cursor: 0, keys: "}", expected: Some(8) },
        // unicode (char offsets, not bytes)
        Case { name: "w unicode keyword", text: "héllo world", cursor: 0, keys: "w", expected: Some(6) },
        Case { name: "e unicode keyword", text: "héllo world", cursor: 0, keys: "e", expected: Some(4) },
        Case { name: "l steps one scalar", text: "héllo", cursor: 0, keys: "l", expected: Some(1) },
        Case { name: "2l steps two scalars", text: "héllo", cursor: 0, keys: "2l", expected: Some(2) },
        Case { name: "w CJK keyword", text: "你好 world", cursor: 0, keys: "w", expected: Some(3) },
        Case { name: "e CJK keyword", text: "你好 world", cursor: 0, keys: "e", expected: Some(1) },
        Case { name: "f unicode char", text: "héllo", cursor: 0, keys: "fé", expected: Some(1) },
        Case { name: "b unicode", text: "héllo world", cursor: 6, keys: "b", expected: Some(0) },
        Case { name: "w emoji is punctuation run", text: "a😀b c", cursor: 0, keys: "w", expected: Some(1) },
        Case { name: "2w emoji run then word", text: "a😀b c", cursor: 0, keys: "2w", expected: Some(2) },
        Case { name: "e emoji run end", text: "a😀b c", cursor: 0, keys: "e", expected: Some(1) },
        Case { name: "w combining mark stays in word", text: "e\u{301}x y", cursor: 0, keys: "w", expected: Some(4) },
        Case { name: "e combining mark word end", text: "e\u{301}x y", cursor: 0, keys: "e", expected: Some(2) },
        // empty buffer
        Case { name: "empty buffer w fails", text: "", cursor: 0, keys: "w", expected: None },
        Case { name: "empty buffer $ succeeds at 0", text: "", cursor: 0, keys: "$", expected: Some(0) },
        Case { name: "empty buffer gg succeeds at 0", text: "", cursor: 0, keys: "gg", expected: Some(0) },
        Case { name: "empty buffer % fails", text: "", cursor: 0, keys: "%", expected: None },
    ];

    #[test]
    fn table_driven_motions_match_vim() {
        for case in CASES {
            assert_eq!(
                apply_keys(case.text, case.cursor, case.keys),
                case.expected,
                "{}: text={:?} cursor={} keys={:?}",
                case.name,
                case.text,
                case.cursor,
                case.keys
            );
        }
    }

    #[test]
    fn goal_column_sticks_through_short_and_empty_lines() {
        // j onto a short line, then j again: the original column returns.
        let text = "abcdefghij\nxy\nabcdefghij";
        let mut ctx = MotionContext::new(GoalColumn::Column(8));
        let j = parse_motion("j").unwrap();
        let first = apply_motion(text, 8, j, &mut ctx).unwrap();
        assert_eq!(first, 12);
        assert_eq!(ctx.goal_column, GoalColumn::Column(8));
        let second = apply_motion(text, first, j, &mut ctx).unwrap();
        assert_eq!(second, 22);

        // Same across an empty line.
        let text = "abcdef\n\nabcdef";
        let mut ctx = MotionContext::new(GoalColumn::Column(3));
        let first = apply_motion(text, 3, j, &mut ctx).unwrap();
        assert_eq!(first, 7);
        assert_eq!(apply_motion(text, first, j, &mut ctx), Some(11));
    }

    #[test]
    fn dollar_sets_end_of_line_goal() {
        let text = "abcdefghij\nxy\nabcdefghij";
        let results = apply_seq(text, 0, &["$", "j", "j"]);
        assert_eq!(results, vec![Some(9), Some(12), Some(23)]);
    }

    #[test]
    fn g_underscore_sets_concrete_goal_column() {
        // Unlike `$`, `g_` leaves a concrete column goal: the `j`
        // after it keeps the landing column, not end-of-line.
        let text = "ab  \nlonger\nx";
        assert_eq!(apply_seq(text, 0, &["g_", "j"]), vec![Some(1), Some(6)]);
    }

    #[test]
    fn caret_and_zero_reset_goal_column() {
        let text = "  abcdef\nx\n  abcdef";
        assert_eq!(
            apply_seq(text, 5, &["^", "j", "j"]),
            vec![Some(2), Some(9), Some(13)]
        );
        assert_eq!(
            apply_seq(text, 5, &["0", "j", "j"]),
            vec![Some(0), Some(9), Some(11)]
        );
    }

    #[test]
    fn gg_and_g_reset_goal_to_first_nonblank() {
        let text = "  abcdefgh\nabcdefgh\n  abcdefgh";
        // Cursor at line 3, col 7 (char 27): gg then j keeps col 2.
        assert_eq!(apply_seq(text, 27, &["gg", "j"]), vec![Some(2), Some(13)]);
        // G then k likewise.
        assert_eq!(apply_seq(text, 7, &["G", "k"]), vec![Some(22), Some(13)]);
    }

    #[test]
    fn failed_vertical_motion_keeps_goal() {
        let text = "ab\ncd";
        let mut ctx = MotionContext::new(GoalColumn::Column(1));
        assert_eq!(
            apply_motion(text, 0, parse_motion("k").unwrap(), &mut ctx),
            None
        );
        assert_eq!(ctx.goal_column, GoalColumn::Column(1));
    }

    #[test]
    fn repeat_find_semicolons_and_commas() {
        let text = "hello world hello";
        // f repeats strictly forward.
        assert_eq!(
            apply_seq(text, 0, &["fo", ";", ";"]),
            vec![Some(4), Some(7), Some(16)]
        );
        // , goes back, ; resumes the original direction (stored direction
        // is not overwritten by ,).
        assert_eq!(
            apply_seq(text, 0, &["fo", ";", ",", ";"]),
            vec![Some(4), Some(7), Some(4), Some(7)]
        );
        // t repeats skip the character t landed beside.
        assert_eq!(
            apply_seq(text, 0, &["to", ";", ";"]),
            vec![Some(3), Some(6), Some(15)]
        );
        // Backwards T: each ; adjusts past the found char.
        assert_eq!(
            apply_seq(text, 16, &["Tl", ";", ";", ";", ";"]),
            vec![Some(16), Some(15), Some(10), Some(4), Some(3)]
        );
        // Manual cursor movement changes the search origin (to0; etc.).
        assert_eq!(
            apply_seq(text, 0, &["to", "0", ";"]),
            vec![Some(3), Some(0), Some(3)]
        );
    }

    #[test]
    fn screen_motions() {
        // 30 uniform lines ("xx"), line i starts at byte 3i.
        // Default context: viewport top 0, height 10.
        let text = vec!["xx"; 30].join("\n");
        assert_eq!(apply_keys(&text, 45, "H"), Some(0));
        assert_eq!(apply_keys(&text, 45, "M"), Some(15));
        assert_eq!(apply_keys(&text, 45, "L"), Some(27));
        // Counts offset from the edges.
        assert_eq!(apply_keys(&text, 45, "2H"), Some(3));
        assert_eq!(apply_keys(&text, 45, "2L"), Some(24));
        // A scrolled viewport shifts all three targets.
        let spec = parse_motion("H").unwrap();
        let mut ctx = MotionContext {
            viewport_top: 10,
            page_lines: 10,
            ..MotionContext::default()
        };
        assert_eq!(apply_motion(&text, 45, spec, &mut ctx), Some(30));
        let spec = parse_motion("M").unwrap();
        assert_eq!(apply_motion(&text, 45, spec, &mut ctx), Some(45));
        let spec = parse_motion("L").unwrap();
        assert_eq!(apply_motion(&text, 45, spec, &mut ctx), Some(57));
        // Targets clamp at the buffer end.
        let mut ctx = MotionContext {
            viewport_top: 28,
            page_lines: 10,
            ..MotionContext::default()
        };
        let spec = parse_motion("L").unwrap();
        assert_eq!(apply_motion(&text, 0, spec, &mut ctx), Some(87));
        let spec = parse_motion("M").unwrap();
        assert_eq!(apply_motion(&text, 0, spec, &mut ctx), Some(87));
    }

    #[test]
    fn block_motions() {
        // Lines: `{`@0, `  a;`@2, `  if {`@7 (brace @12),
        // `    b;`@14, `  }`@21 (brace @23), `}`@25, `{`@27,
        // `  c;`@29, `}`@34.
        let text = "{\n  a;\n  if {\n    b;\n  }\n}\n{\n  c;\n}";
        assert_eq!(text.len(), 35);
        // `[[`/`]]`: lines starting with `{` in column 1 only
        // (the indented `if {` never counts).
        assert_eq!(apply_keys(text, 0, "]]"), Some(27));
        assert_eq!(apply_keys(text, 27, "]]"), None);
        assert_eq!(apply_keys(text, 27, "[["), Some(0));
        assert_eq!(apply_keys(text, 0, "[["), None);
        assert_eq!(apply_keys(text, 14, "[["), Some(0));
        assert_eq!(apply_keys(text, 14, "]]"), Some(27));
        // `][`/`[]`: lines starting with `}` in column 1.
        assert_eq!(apply_keys(text, 0, "]["), Some(25));
        assert_eq!(apply_keys(text, 25, "]["), Some(34));
        assert_eq!(apply_keys(text, 34, "]["), None);
        assert_eq!(apply_keys(text, 34, "[]"), Some(25));
        assert_eq!(apply_keys(text, 25, "[]"), None);
        // `[{`: previous unmatched `{`.
        assert_eq!(apply_keys(text, 16, "[{"), Some(12));
        assert_eq!(apply_keys(text, 12, "[{"), Some(0));
        assert_eq!(apply_keys(text, 32, "[{"), Some(27));
        assert_eq!(
            apply_keys(text, 35, "[{"),
            None,
            "every opener is matched before EOF"
        );
        // `]}`: next unmatched `}`.
        assert_eq!(apply_keys(text, 16, "]}"), Some(23));
        assert_eq!(apply_keys(text, 23, "]}"), Some(25));
        assert_eq!(apply_keys(text, 25, "]}"), None);
        assert_eq!(apply_keys(text, 0, "]}"), Some(25));
        // Counts repeat; overshoot fails atomically.
        assert_eq!(apply_keys(text, 16, "2[{"), Some(0));
        assert_eq!(apply_keys(text, 0, "2]]"), None);
    }

    #[test]
    fn sentence_motions() {
        // Starts: One@0, Three@9, Five@21, Seven@31 (unterminated tail).
        let text = "One two. Three four! Five six? Seven eight";
        assert_eq!(apply_keys(text, 0, ")"), Some(9));
        assert_eq!(apply_keys(text, 9, ")"), Some(21));
        assert_eq!(apply_keys(text, 31, ")"), None, "no next sentence");
        assert_eq!(apply_keys(text, 22, ")"), Some(31));
        assert_eq!(apply_keys(text, 21, "("), Some(9));
        assert_eq!(apply_keys(text, 22, "("), Some(21), "own sentence start");
        assert_eq!(apply_keys(text, 9, "("), Some(0));
        assert_eq!(apply_keys(text, 0, "("), None);
        // Counts step repeatedly; overshoot fails atomically.
        assert_eq!(apply_keys(text, 0, "2)"), Some(21));
        assert_eq!(apply_keys(text, 31, "2("), Some(9));
        assert_eq!(apply_keys(text, 0, "9)"), None);
        // Cursor in the gap after a terminator.
        assert_eq!(apply_keys(text, 8, ")"), Some(9));
        assert_eq!(apply_keys(text, 8, "("), Some(0));
        // Unterminated trailing sentence is a valid target.
        assert_eq!(apply_keys("One. Two three", 0, ")"), Some(5));
        assert_eq!(apply_keys("One. Two three", 5, ")"), None);
        // No terminator at all: the whole buffer is one sentence.
        assert_eq!(apply_keys("hello world", 3, "("), Some(0));
        assert_eq!(apply_keys("hello world", 0, ")"), None);
        // A terminator not followed by a blank does not split.
        assert_eq!(apply_keys("a.b c", 0, ")"), None);
        assert_eq!(apply_keys("a.b c", 2, "("), Some(0));
    }

    #[test]
    fn counted_repeat_find_nth_occurrence() {
        let text = "hello world hello";
        // fo2; — second occurrence of o from the landing spot.
        assert_eq!(apply_seq(text, 0, &["fo", "2;"]), vec![Some(4), Some(16)]);
        // fo3; — only two occurrences remain: atomic failure, and the
        // failed ; clears the remembered find.
        assert_eq!(
            apply_seq(text, 0, &["fo", "3;", ","]),
            vec![Some(4), None, None]
        );
        // to2; — the adjacent o counts as the first of the two.
        assert_eq!(apply_seq(text, 0, &["to", "2;"]), vec![Some(3), Some(6)]);
        assert_eq!(apply_seq(text, 0, &["to", "3;"]), vec![Some(3), Some(15)]);
        // to1; behaves like ; (Vim cannot distinguish them).
        assert_eq!(apply_seq(text, 0, &["to", "1;"]), vec![Some(3), Some(6)]);
        // Backward counted repeat.
        assert_eq!(apply_seq(text, 16, &["Fl", "2;"]), vec![Some(15), Some(9)]);
    }

    #[test]
    fn failed_find_clears_remembered_find() {
        let text = "hello world hello";
        // fo registers; a failing fz clears it, so ; can no longer repeat o.
        assert_eq!(
            apply_seq(text, 0, &["fo", "fz", ";"]),
            vec![Some(4), None, None]
        );
        // A failing ; clears it too: fo;;; fails on the third ;, and the
        // following , has nothing to repeat.
        assert_eq!(
            apply_seq(text, 0, &["fo", ";", ";", ";", ","]),
            vec![Some(4), Some(7), Some(16), None, None]
        );
        // Failed direct f with a target behind: , must not revive it.
        assert_eq!(apply_seq("zao", 2, &["fz", ","]), vec![None, None]);
    }

    #[test]
    fn cursor_past_end_is_clamped_not_panicked() {
        assert_eq!(apply_keys("abc", 999, "0"), Some(0));
        assert_eq!(apply_keys("ab\ncd", 999, "k"), Some(0));
        assert_eq!(apply_keys("", 5, "w"), None);
    }

    #[test]
    fn parser_table() {
        type Expected = Option<(Motion, Option<usize>)>;
        let cases: &[(&str, Expected)] = &[
            ("h", Some((Motion::Left, None))),
            ("10l", Some((Motion::Right, Some(10)))),
            ("0", Some((Motion::LineStart, None))),
            ("1G", Some((Motion::LastLine, Some(1)))),
            ("G", Some((Motion::LastLine, None))),
            ("gg", Some((Motion::FirstLine, None))),
            ("3gg", Some((Motion::FirstLine, Some(3)))),
            ("10gg", Some((Motion::FirstLine, Some(10)))),
            ("ge", Some((Motion::WordEndBackward, None))),
            ("2gE", Some((Motion::WordEndBackwardBig, Some(2)))),
            ("f.", Some((Motion::FindChar('.'), None))),
            ("2F ", Some((Motion::FindCharBackward(' '), Some(2)))),
            ("té", Some((Motion::TillChar('é'), None))),
            ("Tg", Some((Motion::TillCharBackward('g'), None))),
            (";", Some((Motion::RepeatFind, None))),
            ("3,", Some((Motion::RepeatFindReverse, Some(3)))),
            ("%", Some((Motion::Percent, None))),
            ("50%", Some((Motion::Percent, Some(50)))),
            ("{", Some((Motion::ParagraphBackward, None))),
            ("$", Some((Motion::LineEnd, None))),
            ("g_", Some((Motion::LastNonBlank, None))),
            ("2g_", Some((Motion::LastNonBlank, Some(2)))),
            ("2^", Some((Motion::FirstNonBlank, Some(2)))),
            ("", None),
            ("3", None),
            ("x", None),
            ("f", None),
            ("g", None),
            ("ggx", None),
            ("0G", None),
            ("gj", None),
            ("w ", None),
            ("ffx", None),
        ];
        for (keys, expected) in cases {
            let parsed = parse_motion(keys).map(|s| (s.motion, s.count.map(NonZeroUsize::get)));
            assert_eq!(parsed, *expected, "keys={keys:?}");
        }
        // Saturating count: no overflow panic on absurd input.
        let spec = parse_motion("999999999999999999999999999w").unwrap();
        assert_eq!(spec.count, NonZeroUsize::new(usize::MAX));
    }

    #[test]
    fn effect_table() {
        let no_ctx = MotionContext::default();
        let spec = |keys: &str| parse_motion(keys).unwrap();
        assert_eq!(spec("w").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("e").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("ge").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("b").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("$").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("g_").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("2g_").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("0").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("j").effect(&no_ctx), MotionEffect::Linewise);
        assert_eq!(spec("gg").effect(&no_ctx), MotionEffect::Linewise);
        assert_eq!(spec("G").effect(&no_ctx), MotionEffect::Linewise);
        assert_eq!(spec("}").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("fo").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("Fo").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("to").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("To").effect(&no_ctx), MotionEffect::Exclusive);
        assert_eq!(spec("%").effect(&no_ctx), MotionEffect::Inclusive);
        assert_eq!(spec("50%").effect(&no_ctx), MotionEffect::Linewise);
        // ; and , follow the remembered find.
        let mut ctx = MotionContext::default();
        apply_motion("hello", 0, spec("fo"), &mut ctx).unwrap();
        assert_eq!(spec(";").effect(&ctx), MotionEffect::Inclusive);
        assert_eq!(spec(",").effect(&ctx), MotionEffect::Exclusive);
        apply_motion("hello", 4, spec("Tl"), &mut ctx).unwrap();
        assert_eq!(spec(";").effect(&ctx), MotionEffect::Exclusive);
        assert_eq!(spec(",").effect(&ctx), MotionEffect::Inclusive);
        // No remembered find defaults to exclusive (and will fail).
        assert_eq!(spec(";").effect(&no_ctx), MotionEffect::Exclusive);
    }

    #[test]
    fn spec_apply_matches_free_function() {
        let mut ctx = MotionContext::default();
        let spec = parse_motion("2w").unwrap();
        assert_eq!(spec.apply("hello world foo", 0, &mut ctx), Some(12));
    }

    // -- property tests -----------------------------------------------------

    use tear_pbt::prelude::*;

    fn text_strategy() -> Gen<String> {
        gens::vec(
            gens::constant_from(vec![
                'a', 'b', ' ', '\t', '\n', '.', '(', ')', '_', 'é', '你', '😀', '\u{301}',
            ]),
            0..48,
        )
        .map(|v| v.into_iter().collect())
    }

    fn motion_strategy() -> Gen<Motion> {
        gens::one_of(vec![
            gens::constant(Motion::Left),
            gens::constant(Motion::Down),
            gens::constant(Motion::Up),
            gens::constant(Motion::Right),
            gens::constant(Motion::WordForward),
            gens::constant(Motion::WordForwardBig),
            gens::constant(Motion::WordBackward),
            gens::constant(Motion::WordBackwardBig),
            gens::constant(Motion::WordEndForward),
            gens::constant(Motion::WordEndForwardBig),
            gens::constant(Motion::WordEndBackward),
            gens::constant(Motion::WordEndBackwardBig),
            gens::constant(Motion::LineStart),
            gens::constant(Motion::FirstNonBlank),
            gens::constant(Motion::LineEnd),
            gens::constant(Motion::LastNonBlank),
            gens::constant(Motion::FirstLine),
            gens::constant(Motion::LastLine),
            gens::constant(Motion::RepeatFind),
            gens::constant(Motion::RepeatFindReverse),
            gens::constant(Motion::Percent),
            gens::constant(Motion::ParagraphForward),
            gens::constant(Motion::ParagraphBackward),
            gens::constant(Motion::MarkToLine('a')),
            gens::constant(Motion::MarkToExact('b')),
            gens::char().map(Motion::FindChar),
            gens::char().map(Motion::FindCharBackward),
            gens::char().map(Motion::TillChar),
            gens::char().map(Motion::TillCharBackward),
        ])
    }

    #[test]
    fn mark_motions_parse_and_apply() {
        // `'a` → first non-blank of the mark line (linewise);
        // `` `a `` → the exact mark column (exclusive).
        assert_eq!(parse_motion("'a").unwrap().motion, Motion::MarkToLine('a'));
        assert_eq!(parse_motion("`a").unwrap().motion, Motion::MarkToExact('a'));
        assert_eq!(parse_motion("''").unwrap().motion, Motion::MarkToLine('\''));
        let text = "l1\n  l2\nl3";
        let mut ctx = MotionContext::default();
        ctx.marks.insert('a', (1, 0));
        let to_line = parse_motion("'a").unwrap();
        assert_eq!(to_line.effect(&ctx), MotionEffect::Linewise);
        assert_eq!(apply_motion(text, 0, to_line, &mut ctx), Some(5));
        let exact = parse_motion("`a").unwrap();
        assert_eq!(exact.effect(&ctx), MotionEffect::Exclusive);
        assert_eq!(apply_motion(text, 0, exact, &mut ctx), Some(3));
        // Unset mark fails without moving (Vim beeps silently).
        assert_eq!(
            apply_motion(text, 0, parse_motion("'z").unwrap(), &mut ctx),
            None
        );
        // Stale mark lines clamp into the buffer instead of failing.
        ctx.marks.insert('b', (99, 3));
        assert_eq!(
            apply_motion(text, 0, parse_motion("`b").unwrap(), &mut ctx),
            Some(9)
        );
    }

    fn line_of(text: &str, char_pos: usize) -> usize {
        text.chars().take(char_pos).filter(|&c| c == '\n').count()
    }

    fn folded_apply(
        text: &str,
        cursor: usize,
        keys: &str,
        hidden: &[std::ops::Range<usize>],
    ) -> Option<usize> {
        let mut ctx = MotionContext {
            hidden_lines: hidden.to_vec(),
            ..MotionContext::default()
        };
        let spec = parse_motion(keys).unwrap();
        apply_motion(text, cursor, spec, &mut ctx)
    }

    #[test]
    fn fold_motion_class_table_and_opens_folds_on_land() {
        assert!(opens_folds_on_land(Motion::MarkToLine('a')));
        assert!(opens_folds_on_land(Motion::MarkToExact('a')));
        assert!(opens_folds_on_land(Motion::Percent));
        for motion in [
            Motion::Down,
            Motion::Up,
            Motion::WordForward,
            Motion::WordBackward,
            Motion::FirstLine,
            Motion::LastLine,
            Motion::ParagraphForward,
            Motion::LineEnd,
        ] {
            assert!(!opens_folds_on_land(motion), "{motion:?}");
        }
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_visible_line_stepping_and_counts() {
        // 10 lines "l0".."l9" (line i starts at offset 3*i).
        // Closed folds: header 1 hides 2..3, header 4 hides 5..6.
        let text = (0..10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.len(), 29);
        let hidden = [2usize..4, 5usize..7];
        // j/k step visible lines; a closed fold is one step.
        assert_eq!(folded_apply(&text, 0, "j", &hidden), Some(3)); // line 1 header
        assert_eq!(folded_apply(&text, 3, "j", &hidden), Some(12)); // line 4 header
        assert_eq!(folded_apply(&text, 12, "j", &hidden), Some(21)); // line 7
        assert_eq!(folded_apply(&text, 21, "k", &hidden), Some(12));
        assert_eq!(folded_apply(&text, 12, "k", &hidden), Some(3));
        // 3j counts visible steps: 0 -> 1 -> 4 -> 7.
        assert_eq!(folded_apply(&text, 0, "3j", &hidden), Some(21));
        // Counted class-A descent ($/g_/+/-/_).
        assert_eq!(folded_apply(&text, 0, "2$", &hidden), Some(4));
        assert_eq!(folded_apply(&text, 0, "3+", &hidden), Some(21));
        assert_eq!(folded_apply(&text, 21, "2-", &hidden), Some(3));
        assert_eq!(folded_apply(&text, 0, "3_", &hidden), Some(12));
        // Last line hidden: uncounted G lands on its header.
        let eof_fold = "a\nb\nc\nd\ne\nf";
        let hidden_eof = [3usize..6]; // header 2 hides 3..5
        assert_eq!(folded_apply(eof_fold, 0, "G", &hidden_eof), Some(4));
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_screen_motions_walk_visible_lines() {
        // 10 one-char lines; visible: 0,1,4,5,6,7,8,9 (fold header 1
        // hides 2..3).
        let text = (0..10)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hidden = [2usize..4];
        let mut ctx = MotionContext {
            viewport_top: 0,
            page_lines: 5,
            hidden_lines: hidden.to_vec(),
            ..MotionContext::default()
        };
        let top = parse_motion("H").unwrap();
        let mid = parse_motion("M").unwrap();
        let bottom = parse_motion("L").unwrap();
        assert_eq!(apply_motion(&text, 0, top, &mut ctx), Some(0));
        assert_eq!(apply_motion(&text, 0, mid, &mut ctx), Some(12)); // line 4
        assert_eq!(apply_motion(&text, 0, bottom, &mut ctx), Some(18)); // line 6
        let top2 = parse_motion("2H").unwrap();
        let bottom2 = parse_motion("2L").unwrap();
        assert_eq!(apply_motion(&text, 0, top2, &mut ctx), Some(3)); // line 1
        assert_eq!(apply_motion(&text, 0, bottom2, &mut ctx), Some(15)); // line 5
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_gg_and_counted_g_snap_class_c() {
        let text = (0..10)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hidden = [2usize..4]; // header 1 hides 2..3
                                  // Counted gg/G is a logical target; hidden target snaps to header.
        assert_eq!(folded_apply(&text, 27, "3gg", &hidden), Some(3)); // line 2 -> header 1
        assert_eq!(folded_apply(&text, 0, "3G", &hidden), Some(3));
        assert_eq!(folded_apply(&text, 0, "7G", &hidden), Some(18)); // line 6 visible
        assert_eq!(folded_apply(&text, 27, "gg", &hidden), Some(0));
        assert_eq!(folded_apply(&text, 0, "G", &hidden), Some(27));
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_word_motions_cross_closed_headers() {
        // line offsets: 0 above one / 10 HEADER alpha / 23 hidden one /
        // 34 hidden two / 45 below beta / 56 tail.
        let text = "above one\nHEADER alpha\nhidden one\nhidden two\nbelow beta\ntail";
        let hidden = [2usize..4]; // header line 1 hides lines 2..3
                                  // From the header: w/W land on the first word after the fold,
                                  // e/E on its first word end.
        assert_eq!(folded_apply(text, 10, "w", &hidden), Some(45));
        assert_eq!(folded_apply(text, 10, "W", &hidden), Some(45));
        assert_eq!(folded_apply(text, 10, "e", &hidden), Some(49));
        assert_eq!(folded_apply(text, 10, "E", &hidden), Some(49));
        // b/B from the header go to the previous word before it.
        assert_eq!(folded_apply(text, 10, "b", &hidden), Some(6));
        assert_eq!(folded_apply(text, 10, "B", &hidden), Some(6));
        // ge/gE from the header use the same origin-on-header rule.
        assert_eq!(folded_apply(text, 10, "ge", &hidden), Some(8));
        assert_eq!(folded_apply(text, 10, "gE", &hidden), Some(8));
        // From above: w may land on the header's visible words.
        assert_eq!(folded_apply(text, 6, "w", &hidden), Some(10));
        assert_eq!(folded_apply(text, 0, "e", &hidden), Some(4));
        assert_eq!(folded_apply(text, 4, "e", &hidden), Some(8));
        // From below: b/B whose logical landing is hidden snap to the
        // header line start instead of resting hidden.
        assert_eq!(folded_apply(text, 45, "b", &hidden), Some(10));
        assert_eq!(folded_apply(text, 45, "B", &hidden), Some(10));
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_class_b_motions_return_logical_hidden_target() {
        let text = "x(a\nHEADER\nhidden )\ny";
        let hidden = [2usize..3]; // header 1 hides line 2
        let mut ctx = MotionContext {
            hidden_lines: hidden.to_vec(),
            ..MotionContext::default()
        };
        // `%` bracket matching scans hidden text and returns the logical
        // target; state.rs reveals it (class B), so the motion layer
        // must not snap it to the header.
        let pct = parse_motion("%").unwrap();
        assert_eq!(apply_motion(text, 1, pct, &mut ctx), Some(18));
        // Counted percent is logical and likewise not snapped.
        let pct60 = parse_motion("60%").unwrap();
        assert_eq!(apply_motion(text, 0, pct60, &mut ctx), Some(11));
        // Marks are class B too: the mark's hidden line is returned.
        ctx.marks.insert('a', (2, 7));
        let mark = parse_motion("`a").unwrap();
        assert_eq!(apply_motion(text, 0, mark, &mut ctx), Some(18));
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn fold_class_c_paragraph_snaps_to_header() {
        let text = "alpha\nHEADER\n\ntail";
        let hidden = [2usize..3]; // header 1 hides empty line 2
        let mut ctx = MotionContext {
            hidden_lines: hidden.to_vec(),
            ..MotionContext::default()
        };
        let para = parse_motion("}").unwrap();
        // `}` targets the hidden empty line; class C snaps to the
        // header's first non-blank.
        assert_eq!(apply_motion(text, 0, para, &mut ctx), Some(6));
        // The same motion with no hidden lines keeps the logical target.
        let mut plain = MotionContext::default();
        assert_eq!(apply_motion(text, 0, para, &mut plain), Some(13));
    }

    #[test]
    fn empty_hidden_lines_equals_existing_motion_results() {
        for case in CASES {
            let mut ctx = MotionContext {
                hidden_lines: Vec::new(),
                ..MotionContext::default()
            };
            let spec = parse_motion(case.keys)
                .unwrap_or_else(|| panic!("test keys {:?} should parse", case.keys));
            assert_eq!(
                apply_motion(case.text, case.cursor, spec, &mut ctx),
                case.expected,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn apply_never_panics_and_stays_in_bounds() {
        property(
            gens::tuple((
                text_strategy(),
                gens::usize_range(0..=63),
                motion_strategy(),
                gens::usize_range(0..=5),
                gens::usize_range(0..=7),
            )),
            |_cx, (text, raw_cursor, motion, count, goal): (String, usize, Motion, usize, usize)| {
                let len_chars = text.chars().count();
                let cursor = raw_cursor.min(len_chars);
                let mut ctx = MotionContext::new(GoalColumn::Column(goal));
                if count % 3 == 0 {
                    ctx.last_find = Some(LastFind {
                        ch: 'a',
                        kind: FindKind::Till,
                        backward: count % 2 == 0,
                    });
                }
                let spec = MotionSpec::new(motion, NonZeroUsize::new(count));
                if let Some(next) = apply_motion(&text, cursor, spec, &mut ctx) {
                    prop_assert!(next <= len_chars, "result {} out of bounds (len {})", next, len_chars);
                    match motion {
                        Motion::Left | Motion::Right | Motion::LineStart
                        | Motion::FirstNonBlank => {
                            prop_assert_eq!(line_of(&text, next), line_of(&text, cursor));
                        }
                        Motion::LineEnd | Motion::LastNonBlank => {
                            // $ / g_ land on the cursor's line, or count-1 below it.
                            let extra = NonZeroUsize::new(count).map_or(0, |n| n.get() - 1);
                            prop_assert!(line_of(&text, next) >= line_of(&text, cursor));
                            prop_assert!(line_of(&text, next) <= line_of(&text, cursor) + extra);
                        }
                        Motion::Down => {
                            prop_assert!(line_of(&text, next) >= line_of(&text, cursor));
                        }
                        Motion::Up => {
                            prop_assert!(line_of(&text, next) <= line_of(&text, cursor));
                        }
                        _ => {}
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
