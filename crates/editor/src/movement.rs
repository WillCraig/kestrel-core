//! Pure cursor-movement functions shared by the standard keymap and Vim mode.
//!
//! Everything here is a pure function of `(text, position)`: no buffer
//! mutation, no allocation, and no panics on any input. Positions are
//! **char offsets** (Unicode scalar values), matching [`crate::Selection`]
//! and `kestrel_buffer::Buffer::len_chars`. Every function clamps an
//! out-of-range position to the end of the text instead of panicking, so
//! stale offsets arriving from the UI layer are safe.
//!
//! # Unicode rules
//!
//! - Left/right movement steps over **extended grapheme clusters**
//!   (UAX #29 via `unicode-segmentation`): a combining sequence such as
//!   `e` + U+0301, a flag (two regional indicators), a skin-tone emoji, or
//!   a ZWJ sequence such as the family emoji is a single cursor step.
//! - A line break is CR (`\r`), LF (`\n`), or CRLF (`\r\n`); CRLF is one
//!   grapheme and one break, matching the rope's line splitting. A
//!   position between the `\r` and `\n` of a CRLF pair (mid-grapheme)
//!   snaps to the start of that pair for line/word purposes.
//! - Columns for vertical movement are counted in grapheme clusters from
//!   the line start. Display width belongs to `kestrel-text`; movement
//!   only needs a stable, grapheme-aligned landing spot.
//!
//! Positions are expected to sit on grapheme boundaries (every function
//! here returns one). For robustness, line and word functions snap a
//! mid-grapheme position down to the start of its grapheme first, while
//! grapheme left/right move to the next boundary in their direction.
//!
//! # Complexity
//!
//! Converting a char offset to a byte offset in a `&str` costs
//! `O(position)`; each function pays that once, plus `O(distance moved)`
//! for the scan itself. Callers on the hot path pass the current line (or
//! a window of lines) as the `&str`, which bounds the conversion by the
//! window size rather than the document size. For ASCII text none of
//! this applies: char and byte offsets coincide (guarded by a fast
//! SIMD `is_ascii` scan) and grapheme steps are single bytes except
//! CRLF pairs, so whole-document motions on ASCII stay near O(1) per
//! keystroke plus their scan distance.
//!
//! # Example
//!
//! ```
//! use kestrel_editor::movement::{next_grapheme, next_word_start, WordKind};
//!
//! let text = "hello world";
//! assert_eq!(next_grapheme(text, 0), 1);
//! assert_eq!(next_word_start(text, 0, WordKind::Word), 6);
//! ```

use std::ops::Range;

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

/// How word movement treats identifiers: Vim-style words, or subwords
/// split at camelCase humps, letter/digit transitions, and `_`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WordKind {
    /// A word is a run of letters/digits/`_`, or a run of punctuation.
    /// Whitespace separates words.
    #[default]
    Word,
    /// Like [`WordKind::Word`], but identifier runs are split into
    /// subwords at `camelCase` and acronym boundaries
    /// (`parseXMLParser` → `parse` | `XML` | `Parser`), at letter/digit
    /// transitions (`value42x` → `value` | `42` | `x`), and `_` acts as
    /// a separator (`snake_case` → `snake` | `case`). Punctuation runs
    /// still count as words.
    Subword,
}

/// A single cursor motion, for dispatch by the keymap and Vim mode.
///
/// Apply with [`apply_motion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    /// One grapheme cluster left.
    GraphemeLeft,
    /// One grapheme cluster right.
    GraphemeRight,
    /// To the start of the next word/subword.
    WordForward(WordKind),
    /// To the start of the previous (or current) word/subword.
    WordBackward(WordKind),
    /// To just past the end of the next (or current) word/subword.
    WordEnd(WordKind),
    /// To column 0 of the current line.
    LineStart,
    /// Smart home: first non-whitespace of the line, toggling to column 0.
    SmartLineStart,
    /// To the end of the line content (before the line break).
    LineEnd,
    /// To the start of the next paragraph.
    ParagraphForward,
    /// To the start of the previous (or current) paragraph.
    ParagraphBackward,
    /// To the start of the document.
    DocumentStart,
    /// To the end of the document.
    DocumentEnd,
    /// One line up, preserving the goal column.
    Up,
    /// One line down, preserving the goal column.
    Down,
}

/// Applies a [`Motion`] to `pos`.
///
/// Non-vertical motions reset the goal column to `None`; [`Motion::Up`]
/// and [`Motion::Down`] thread it through (see [`move_up`]).
///
/// ```
/// use kestrel_editor::movement::{apply_motion, Motion, WordKind};
///
/// let text = "one two\nthree";
/// let (pos, goal) = apply_motion(text, 0, Motion::WordForward(WordKind::Word), None);
/// assert_eq!(pos, 4);
/// assert_eq!(goal, None);
/// ```
pub fn apply_motion(
    text: &str,
    pos: usize,
    motion: Motion,
    goal_column: Option<usize>,
) -> (usize, Option<usize>) {
    match motion {
        Motion::GraphemeLeft => (prev_grapheme(text, pos), None),
        Motion::GraphemeRight => (next_grapheme(text, pos), None),
        Motion::WordForward(kind) => (next_word_start(text, pos, kind), None),
        Motion::WordBackward(kind) => (prev_word_start(text, pos, kind), None),
        Motion::WordEnd(kind) => (next_word_end(text, pos, kind), None),
        Motion::LineStart => (line_start(text, pos), None),
        Motion::SmartLineStart => (smart_line_start(text, pos), None),
        Motion::LineEnd => (line_end(text, pos), None),
        Motion::ParagraphForward => (next_paragraph_start(text, pos), None),
        Motion::ParagraphBackward => (prev_paragraph_start(text, pos), None),
        Motion::DocumentStart => (document_start(text, pos), None),
        Motion::DocumentEnd => (document_end(text, pos), None),
        Motion::Up => move_up(text, pos, goal_column),
        Motion::Down => move_down(text, pos, goal_column),
    }
}

/// Applies a [`Motion`] with editor-owned folds closed (`hidden_lines`).
///
/// `hidden` is the sorted, disjoint list of hidden logical-line ranges
/// from [`FoldState::hidden_lines`](crate::fold::FoldState::hidden_lines)
/// (`docs/vim-folds.md` §4). With an empty slice this is exactly
/// [`apply_motion`] (bit-for-bit, no extra work).
///
/// - [`Motion::Up`] / [`Motion::Down`] are class A *visible-line*
///   stepping: a closed fold counts as one step, jumped over as a single
///   hidden-range skip (never line-by-line), with the goal column
///   threaded exactly like [`move_up`]/[`move_down`]. On the first/last
///   visible line they keep today's edge behaviour (document start /
///   current line end) and preserve the goal.
/// - Every other motion is class C: it computes its logical target with
///   [`apply_motion`], then snaps a landing on a hidden line to the
///   enclosing closed fold's header line start (§3.4/§4.1), leaving the
///   fold closed.
///
/// A starting position on a hidden line (unreachable through the
/// `Editor` cursor invariant but possible for a direct caller) snaps to
/// its enclosing header before the motion runs.
///
/// ```
/// use kestrel_editor::movement::{apply_motion_folded, Motion};
///
/// // Lines 1 and 2 are hidden by a closed fold headed at line 0.
/// let text = "header\nhidden a\nhidden b\ntail";
/// let hidden = [1usize..3];
/// let (down, goal) = apply_motion_folded(text, 0, Motion::Down, None, &hidden);
/// assert_eq!(down, 25); // line 3 "tail"
/// let (up, _) = apply_motion_folded(text, down, Motion::Up, goal, &hidden);
/// assert_eq!(up, 0); // back to the fold header
/// ```
pub fn apply_motion_folded(
    text: &str,
    pos: usize,
    motion: Motion,
    goal_column: Option<usize>,
    hidden: &[Range<usize>],
) -> (usize, Option<usize>) {
    if hidden.is_empty() {
        return apply_motion(text, pos, motion, goal_column);
    }
    // Normalise a hidden origin to its enclosing header before any motion
    // runs (class A and class C alike); visible origins are unchanged.
    let pos = snap_hidden_landing(text, pos, hidden);
    match motion {
        Motion::Up => move_up_folded(text, pos, goal_column, hidden),
        Motion::Down => move_down_folded(text, pos, goal_column, hidden),
        _ => {
            let (landed, goal) = apply_motion(text, pos, motion, goal_column);
            (snap_hidden_landing(text, landed, hidden), goal)
        }
    }
}

/// Moves one visible line up, skipping closed folds in one range jump.
fn move_up_folded(
    text: &str,
    pos: usize,
    goal_column: Option<usize>,
    hidden: &[Range<usize>],
) -> (usize, Option<usize>) {
    let (byte, ls, line) = visible_start(text, pos, hidden);
    let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
    let Some(mut target) = line.checked_sub(1) else {
        // First visible line: today's move_up goes to document start.
        return (0, Some(goal));
    };
    while let Some(range) = hidden_range_containing(hidden, target) {
        if range.start == 0 {
            return (0, Some(goal));
        }
        let prev = range.start - 1;
        if prev >= line {
            return (0, Some(goal));
        }
        target = prev;
    }
    let tls = if target == 0 {
        0
    } else {
        match retreat_lines(text, ls, line, target) {
            Some(start) => start,
            None => return (0, Some(goal)),
        }
    };
    let landed = byte_at_grapheme_column(text, tls, line_end_byte(text, tls), goal);
    (byte_to_char(text, landed), Some(goal))
}

/// Moves one visible line down, skipping closed folds in one range jump.
fn move_down_folded(
    text: &str,
    pos: usize,
    goal_column: Option<usize>,
    hidden: &[Range<usize>],
) -> (usize, Option<usize>) {
    let (byte, ls, line) = visible_start(text, pos, hidden);
    let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
    let target_line = next_visible_line(hidden, line);
    if target_line > line {
        if let Some(tls) = advance_lines(text, ls, target_line - line) {
            let landed = byte_at_grapheme_column(text, tls, line_end_byte(text, tls), goal);
            return (byte_to_char(text, landed), Some(goal));
        }
    }
    // On the last visible line (including a fold header whose hidden
    // lines run to the end of the buffer): today's move_down edge
    // behaviour returns the current line end with the goal preserved.
    (byte_to_char(text, line_end_byte(text, ls)), Some(goal))
}

/// Snapped `(byte, line_start_byte, line_index)` for a vertical motion
/// origin; a hidden origin snaps to its enclosing header first.
fn visible_start(text: &str, pos: usize, hidden: &[Range<usize>]) -> (usize, usize, usize) {
    let mut byte = snap_down_byte(text, char_to_byte(text, pos));
    let mut ls = line_start_byte(text, byte);
    let mut line = line_index_at_line_start(text, ls);
    if hidden_range_containing(hidden, line).is_some() {
        let header = header_line_for_hidden(hidden, line);
        if header != line {
            let hls = line_start_for_header(text, ls, line, header);
            byte = hls;
            ls = hls;
            line = header;
        }
    }
    (byte, ls, line)
}

/// Class-C landing snap: a hidden line snaps to its enclosing header's
/// line start; a visible landing is returned unchanged.
fn snap_hidden_landing(text: &str, pos: usize, hidden: &[Range<usize>]) -> usize {
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    let ls = line_start_byte(text, byte);
    let line = line_index_at_line_start(text, ls);
    if hidden_range_containing(hidden, line).is_none() {
        return pos;
    }
    let header = header_line_for_hidden(hidden, line);
    let hls = line_start_for_header(text, ls, line, header);
    byte_to_char(text, hls)
}

/// Byte offset of a visible header line's start, retreating from `ls`
/// (the hidden target line's start) in one byte scan.
fn line_start_for_header(text: &str, ls: usize, line: usize, header: usize) -> usize {
    if header == 0 {
        0
    } else if header < line {
        retreat_lines(text, ls, line, header).unwrap_or(0)
    } else {
        ls
    }
}

fn hidden_range_containing(hidden: &[Range<usize>], line: usize) -> Option<&Range<usize>> {
    let index = hidden.partition_point(|range| range.end <= line);
    hidden
        .get(index)
        .filter(|range| range.start <= line && line < range.end)
}

/// Header line (the visible line immediately before the outermost
/// hidden range; loops for adjacent/nested caller-supplied ranges).
fn header_line_for_hidden(hidden: &[Range<usize>], mut line: usize) -> usize {
    loop {
        match hidden_range_containing(hidden, line) {
            Some(range) => {
                if range.start == 0 {
                    return 0;
                }
                let next = range.start - 1;
                if next == line {
                    return line;
                }
                line = next;
            }
            None => return line,
        }
    }
}

/// Next visible line after `line` (the line after any hidden range).
fn next_visible_line(hidden: &[Range<usize>], line: usize) -> usize {
    let mut next = line.saturating_add(1);
    loop {
        match hidden_range_containing(hidden, next) {
            Some(range) if range.end > next => next = range.end,
            _ => return next,
        }
    }
}

/// Number of logical lines before the line starting at `ls`: counts
/// CRLF, CR and LF line breaks as one each.
fn line_index_at_line_start(text: &str, ls: usize) -> usize {
    let bytes = text.as_bytes();
    let end = ls.min(bytes.len());
    let mut lines = 0usize;
    let mut i = 0usize;
    while i < end {
        match bytes[i] {
            b'\r' => {
                lines += 1;
                if i + 1 < end && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                lines += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    lines
}

/// Start byte of the line `delta` lines below the line starting at
/// `start_ls`, in one forward byte scan. `None` when fewer lines exist.
fn advance_lines(text: &str, start_ls: usize, delta: usize) -> Option<usize> {
    if delta == 0 {
        return Some(start_ls);
    }
    let bytes = text.as_bytes();
    let mut i = start_ls.min(bytes.len());
    let mut crossed = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                crossed += 1;
            }
            b'\n' => {
                i += 1;
                crossed += 1;
            }
            _ => i += 1,
        }
        if crossed == delta {
            return Some(i);
        }
    }
    None
}

/// Start byte of `target_line` (which must be `<= current_line`) given
/// the start byte `current_ls` of `current_line`, in one backward scan.
fn retreat_lines(
    text: &str,
    current_ls: usize,
    current_line: usize,
    target_line: usize,
) -> Option<usize> {
    if target_line > current_line {
        return None;
    }
    if target_line == current_line {
        return Some(current_ls);
    }
    if target_line == 0 {
        return Some(0);
    }
    let bytes = text.as_bytes();
    let needed = current_line - target_line + 1;
    let mut seen = 0usize;
    let mut i = current_ls.min(bytes.len());
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'\n' => {
                let after = i + 1;
                if i > 0 && bytes[i - 1] == b'\r' {
                    i -= 1;
                }
                seen += 1;
                if seen == needed {
                    return Some(after);
                }
            }
            b'\r' => {
                seen += 1;
                if seen == needed {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Returns `true` if the char offset `pos` lies on a grapheme boundary
/// (offset 0 and the end of the text always do).
pub fn is_grapheme_boundary(text: &str, pos: usize) -> bool {
    let len = len_chars(text);
    let pos = pos.min(len);
    if pos == 0 || pos == len {
        return true;
    }
    let byte = char_to_byte(text, pos);
    snap_down_byte(text, byte) == byte
}

/// Moves one grapheme cluster to the right (`pos + 1` step in cluster
/// terms), clamped at the end of the text.
///
/// A CRLF pair is one step, as is a ZWJ emoji sequence or a base +
/// combining-mark sequence.
///
/// ```
/// use kestrel_editor::movement::next_grapheme;
///
/// let text = "a\r\nb";
/// assert_eq!(next_grapheme(text, 1), 3); // over the CRLF pair
/// assert_eq!(next_grapheme(text, 3), 4);
/// assert_eq!(next_grapheme(text, 4), 4); // clamped at end
/// ```
pub fn next_grapheme(text: &str, pos: usize) -> usize {
    // ASCII fast path (single `is_ascii` scan for the whole call):
    // char offset == byte offset, and the next grapheme is one byte
    // except for a CRLF pair.
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let pos = pos.min(bytes.len());
        if pos == bytes.len() {
            return pos;
        }
        return if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
            pos + 2
        } else {
            pos + 1
        };
    }
    let len = len_chars(text);
    let pos = pos.min(len);
    if pos == len {
        return len;
    }
    let byte = char_to_byte(text, pos);
    byte_to_char(text, next_boundary_byte(text, byte))
}

/// Moves one grapheme cluster to the left, clamped at the start.
///
/// ```
/// use kestrel_editor::movement::prev_grapheme;
///
/// let text = "e\u{301}x"; // e + combining acute + x
/// assert_eq!(prev_grapheme(text, 3), 2);
/// assert_eq!(prev_grapheme(text, 2), 0); // over the combining sequence
/// assert_eq!(prev_grapheme(text, 0), 0); // clamped at start
/// ```
pub fn prev_grapheme(text: &str, pos: usize) -> usize {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let pos = pos.min(bytes.len());
        if pos == 0 {
            return 0;
        }
        return if bytes[pos - 1] == b'\n' && pos >= 2 && bytes[pos - 2] == b'\r' {
            pos - 2
        } else {
            pos - 1
        };
    }
    let pos = pos.min(len_chars(text));
    if pos == 0 {
        return 0;
    }
    let byte = char_to_byte(text, pos);
    byte_to_char(text, prev_boundary_byte(text, byte))
}

/// Moves to the start of the next word (or subword) after `pos`, skipping
/// whitespace and separators. Returns the end of the text if there is no
/// further word.
///
/// ```
/// use kestrel_editor::movement::{next_word_start, WordKind};
///
/// assert_eq!(next_word_start("hello  world", 0, WordKind::Word), 7);
/// assert_eq!(next_word_start("parseXMLParser", 0, WordKind::Subword), 5);
/// ```
pub fn next_word_start(text: &str, pos: usize, kind: WordKind) -> usize {
    let len = len_chars(text);
    let pos = pos.min(len);
    if pos == len {
        return len;
    }
    let start = snap_down_byte(text, char_to_byte(text, pos));
    let mut prev_class = grapheme_before(text, start).map(|g| class_of(g.2));
    let mut cur_byte = start;
    let mut first = true;
    while let Some((g_start, g_end, g)) = grapheme_after(text, cur_byte) {
        let curr = class_of(g);
        if first {
            // The grapheme containing `pos` is never the target.
            first = false;
        } else {
            let next_class = grapheme_after(text, g_end).map(|n| class_of(n.2));
            if is_word_start(prev_class, curr, next_class, kind) {
                return byte_to_char(text, g_start);
            }
        }
        prev_class = Some(curr);
        cur_byte = g_end;
    }
    len
}

/// Moves to the start of the word (or subword) at or before `pos`: from
/// the middle of a word it goes to that word's start; from a word start
/// it goes to the previous word's start. Returns 0 if there is none.
pub fn prev_word_start(text: &str, pos: usize, kind: WordKind) -> usize {
    let pos = pos.min(len_chars(text));
    if pos == 0 {
        return 0;
    }
    let byte = char_to_byte(text, pos);
    // Walk backwards over separators to the last grapheme of a word.
    let (mut g_start, mut g_end, mut g) = match grapheme_before(text, byte) {
        Some(g) => g,
        None => return 0,
    };
    loop {
        let curr = class_of(g);
        if group_of(curr, kind) != Group::Separator {
            break;
        }
        match grapheme_before(text, g_start) {
            Some(prev) => {
                g_start = prev.0;
                g_end = prev.1;
                g = prev.2;
            }
            None => return 0,
        }
    }
    // Walk backwards to the start of that word.
    let mut next_class = grapheme_after(text, g_end).map(|n| class_of(n.2));
    let mut curr = class_of(g);
    let mut start = g_start;
    loop {
        match grapheme_before(text, start) {
            Some((p_start, _p_end, p)) => {
                let prev = class_of(p);
                if is_word_start(Some(prev), curr, next_class, kind) {
                    return byte_to_char(text, start);
                }
                next_class = Some(curr);
                curr = prev;
                start = p_start;
            }
            None => return byte_to_char(text, start),
        }
    }
}

/// Moves to just past the end of the word (or subword) at or after `pos`:
/// from inside a word, its end; from whitespace, the next word's end.
/// Returns the end of the text if there is no further word.
pub fn next_word_end(text: &str, pos: usize, kind: WordKind) -> usize {
    let len = len_chars(text);
    let pos = pos.min(len);
    if pos == len {
        return len;
    }
    let start = snap_down_byte(text, char_to_byte(text, pos));
    // Skip separators to the first word grapheme.
    let mut cur_byte = start;
    let first = loop {
        match grapheme_after(text, cur_byte) {
            Some((_, g_end, g)) => {
                if group_of(class_of(g), kind) == Group::Separator {
                    cur_byte = g_end;
                } else {
                    break (g_end, class_of(g));
                }
            }
            None => return len,
        }
    };
    let mut prev_class = first.1;
    let mut prev_end = first.0;
    let mut cur_byte = first.0;
    while let Some((g_start, g_end, g)) = grapheme_after(text, cur_byte) {
        let curr = class_of(g);
        if group_of(curr, kind) == Group::Separator {
            return byte_to_char(text, prev_end);
        }
        let next_class = grapheme_after(text, g_end).map(|n| class_of(n.2));
        if is_word_start(Some(prev_class), curr, next_class, kind) {
            return byte_to_char(text, g_start);
        }
        prev_class = curr;
        prev_end = g_end;
        cur_byte = g_end;
    }
    len
}

/// Returns the char offset of the start of the line containing `pos`
/// (column 0, just after the preceding line break).
pub fn line_start(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    byte_to_char(text, line_start_byte(text, char_to_byte(text, pos)))
}

/// Returns the char offset just past the last grapheme of the line
/// containing `pos` (before its line break, if any).
pub fn line_end(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    byte_to_char(text, line_end_byte(text, byte))
}

/// Smart home: moves to the first non-whitespace grapheme of the line,
/// or to column 0 if already there (toggling on repeated presses).
/// From anywhere else on the line it goes to the first non-whitespace.
/// On an unindented line it stays at column 0; on a whitespace-only
/// line it toggles between column 0 and the line end.
///
/// Indentation means spaces and tabs.
///
/// ```
/// use kestrel_editor::movement::smart_line_start;
///
/// let text = "    fn main()";
/// assert_eq!(smart_line_start(text, 12), 4);
/// assert_eq!(smart_line_start(text, 4), 0);
/// assert_eq!(smart_line_start(text, 0), 4);
/// ```
pub fn smart_line_start(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    let ls = line_start_byte(text, byte);
    let le = line_end_byte(text, ls);
    let first_non_ws = if text.is_ascii() {
        text.as_bytes()[ls..le]
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .map(|off| ls + off)
            .unwrap_or(le)
    } else {
        text[ls..le]
            .grapheme_indices(true)
            .map(|(i, g)| (ls + i, g))
            .find(|(_, g)| !matches!(g.chars().next(), Some(' ' | '\t')))
            .map(|(b, _)| b)
            .unwrap_or(le)
    };
    let target = if byte == ls {
        first_non_ws
    } else if byte == first_non_ws {
        ls
    } else {
        first_non_ws
    };
    byte_to_char(text, target)
}

/// Moves to the start of the next paragraph after `pos`.
///
/// A paragraph is a maximal run of non-blank lines; a blank line is
/// empty or whitespace-only. This goes to the first line of the next
/// paragraph (skipping the rest of the current paragraph and any blank
/// separator lines), or to the end of the text if there is none.
pub fn next_paragraph_start(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    byte_to_char(text, paragraph_forward_byte(text, byte))
}

/// Moves to the start of the paragraph containing `pos` if `pos` is past
/// its first line start, otherwise to the start of the previous
/// paragraph. Returns 0 if there is none.
pub fn prev_paragraph_start(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    byte_to_char(text, paragraph_backward_byte(text, byte))
}

/// Moves to the start of the document (always 0; `pos` is accepted for a
/// uniform signature with the other movements).
pub fn document_start(_text: &str, _pos: usize) -> usize {
    0
}

/// Moves to the end of the document.
pub fn document_end(text: &str, _pos: usize) -> usize {
    len_chars(text)
}

/// Returns the grapheme column of `pos`: the number of grapheme clusters
/// between the start of its line and `pos`.
pub fn grapheme_column(text: &str, pos: usize) -> usize {
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    let ls = line_start_byte(text, byte);
    grapheme_count(&text[ls..byte])
}

/// Moves one line up, preserving the goal column.
///
/// `goal_column` is the sticky grapheme column from earlier vertical
/// moves: pass the value returned by the previous vertical move, or
/// `None` to start a new goal at `pos`'s current column. The returned
/// goal is the input goal (or `pos`'s column when it was `None`), even
/// when the target line is shorter and the cursor lands before it — so
/// moving down again onto a longer line restores the column.
///
/// On the first line this moves to the start of the document.
///
/// ```
/// use kestrel_editor::movement::move_down;
///
/// let text = "long line here\nx\nanother line";
/// let (pos, goal) = move_down(text, 4, None);
/// assert_eq!(pos, 16); // clamped to the short line "x"
/// let (pos, goal) = move_down(text, pos, goal);
/// assert_eq!(pos, 21); // goal column 4 restored on the long line
/// ```
pub fn move_up(text: &str, pos: usize, goal_column: Option<usize>) -> (usize, Option<usize>) {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let byte = snap_down_ascii_byte(bytes, pos.min(bytes.len()));
        let ls = line_start_byte(text, byte);
        let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
        if ls == 0 {
            return (0, Some(goal));
        }
        let pls = prev_line_start_byte(text, ls);
        let target = byte_at_grapheme_column(text, pls, line_end_byte(text, pls), goal);
        return (target, Some(goal));
    }
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    let ls = line_start_byte(text, byte);
    let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
    if ls == 0 {
        return (0, Some(goal));
    }
    let pls = prev_line_start_byte(text, ls);
    let target = byte_at_grapheme_column(text, pls, line_end_byte(text, pls), goal);
    (byte_to_char(text, target), Some(goal))
}

/// Moves one line down, preserving the goal column. See [`move_up`].
///
/// On the last line this moves to that line's end.
pub fn move_down(text: &str, pos: usize, goal_column: Option<usize>) -> (usize, Option<usize>) {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let byte = snap_down_ascii_byte(bytes, pos.min(bytes.len()));
        let ls = line_start_byte(text, byte);
        let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
        return match next_line_start_byte(text, ls) {
            None => (line_end_byte(text, ls), Some(goal)),
            Some(nls) => {
                let target = byte_at_grapheme_column(text, nls, line_end_byte(text, nls), goal);
                (target, Some(goal))
            }
        };
    }
    let pos = pos.min(len_chars(text));
    let byte = snap_down_byte(text, char_to_byte(text, pos));
    let ls = line_start_byte(text, byte);
    let goal = goal_column.unwrap_or_else(|| grapheme_count(&text[ls..byte]));
    match next_line_start_byte(text, ls) {
        None => (byte_to_char(text, line_end_byte(text, ls)), Some(goal)),
        Some(nls) => {
            let target = byte_at_grapheme_column(text, nls, line_end_byte(text, nls), goal);
            (byte_to_char(text, target), Some(goal))
        }
    }
}

// --- internal helpers (byte offsets unless noted) ---

fn len_chars(text: &str) -> usize {
    // ASCII: char count == byte count. `is_ascii` is a fast SIMD scan,
    // far cheaper than decoding every char (and it short-circuits on
    // the first non-ASCII byte for mixed text).
    if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    }
}

fn char_to_byte(text: &str, char_pos: usize) -> usize {
    if text.is_ascii() {
        return char_pos.min(text.len());
    }
    text.char_indices()
        .nth(char_pos)
        .map_or(text.len(), |(b, _)| b)
}

fn byte_to_char(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    if text.is_ascii() {
        return byte;
    }
    text[..byte].chars().count()
}

fn next_boundary_byte(text: &str, byte: usize) -> usize {
    // ASCII grapheme clusters are single bytes, except CRLF pairs
    // which are one cluster. From a mid-cluster byte (between CR and
    // LF) the next boundary is just past the LF, which the generic
    // single-byte step also yields.
    if text.is_ascii() {
        let bytes = text.as_bytes();
        if byte >= bytes.len() {
            return bytes.len();
        }
        return if bytes[byte] == b'\r' && bytes.get(byte + 1) == Some(&b'\n') {
            byte + 2
        } else {
            byte + 1
        };
    }
    let mut cursor = GraphemeCursor::new(byte, text.len(), true);
    match cursor.next_boundary(text, 0) {
        Ok(Some(end)) => end,
        _ => text.len(),
    }
}

fn prev_boundary_byte(text: &str, byte: usize) -> usize {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let byte = byte.min(bytes.len());
        if byte == 0 {
            return 0;
        }
        return if bytes[byte - 1] == b'\n' && byte >= 2 && bytes[byte - 2] == b'\r' {
            // Just past a CRLF pair: the cluster starts at the CR.
            byte - 2
        } else {
            byte - 1
        };
    }
    let mut cursor = GraphemeCursor::new(byte, text.len(), true);
    match cursor.prev_boundary(text, 0) {
        Ok(Some(start)) => start,
        _ => 0,
    }
}

/// Snaps a byte offset down to a grapheme boundary in ASCII text:
/// the only non-boundary offset is between the CR and LF of a pair.
fn snap_down_ascii_byte(bytes: &[u8], byte: usize) -> usize {
    let byte = byte.min(bytes.len());
    if byte > 0 && byte < bytes.len() && bytes[byte - 1] == b'\r' && bytes[byte] == b'\n' {
        byte - 1
    } else {
        byte
    }
}

/// Number of extended grapheme clusters in `s`.
fn grapheme_count(s: &str) -> usize {
    if s.is_ascii() {
        // One cluster per byte, minus one per CRLF pair.
        let bytes = s.as_bytes();
        let crlf_pairs = bytes
            .windows(2)
            .filter(|w| w[0] == b'\r' && w[1] == b'\n')
            .count();
        return bytes.len() - crlf_pairs;
    }
    s.graphemes(true).count()
}

fn snap_down_byte(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    if byte == 0 || byte == text.len() {
        return byte;
    }
    if text.is_ascii() {
        let bytes = text.as_bytes();
        // The only non-boundary byte offset in ASCII text is between
        // the CR and LF of a CRLF pair.
        return if bytes[byte - 1] == b'\r' && bytes[byte] == b'\n' {
            byte - 1
        } else {
            byte
        };
    }
    let mut cursor = GraphemeCursor::new(byte, text.len(), true);
    if matches!(cursor.is_boundary(text, 0), Ok(true)) {
        return byte;
    }
    let start = prev_boundary_byte(text, byte);
    if start < byte {
        start
    } else {
        byte
    }
}

/// The grapheme starting at `start` (which must be a grapheme boundary),
/// as `(start, end, grapheme)`.
fn grapheme_after(text: &str, start: usize) -> Option<(usize, usize, &str)> {
    if start >= text.len() {
        return None;
    }
    let end = next_boundary_byte(text, start);
    if end <= start {
        return None;
    }
    Some((start, end, &text[start..end]))
}

/// The grapheme ending at `end`, as `(start, end, grapheme)`. `end` may
/// be mid-grapheme, in which case the grapheme containing it is returned
/// sliced at `end` (classification only needs its first scalar).
fn grapheme_before(text: &str, end: usize) -> Option<(usize, usize, &str)> {
    if end == 0 {
        return None;
    }
    let start = prev_boundary_byte(text, end);
    if start >= end {
        return None;
    }
    Some((start, end, &text[start..end]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// `\r`, `\n`, or `\r\n`.
    Break,
    /// Other whitespace (space, tab, …).
    Space,
    /// `_`.
    Underscore,
    /// Uppercase letter.
    Upper,
    /// Lowercase or caseless letter.
    Lower,
    /// Numeric digit (not alphabetic, e.g. `½` counts as a digit here).
    Digit,
    /// Punctuation, symbols, emoji, orphan combining marks.
    Punct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Word,
    Punct,
    Separator,
}

fn class_of(grapheme: &str) -> Class {
    let Some(c) = grapheme.chars().next() else {
        return Class::Punct;
    };
    if c == '\r' || c == '\n' {
        Class::Break
    } else if c == '_' {
        Class::Underscore
    } else if c.is_whitespace() {
        Class::Space
    } else if c.is_numeric() && !c.is_alphabetic() {
        Class::Digit
    } else if c.is_alphabetic() {
        if c.is_uppercase() {
            Class::Upper
        } else {
            Class::Lower
        }
    } else {
        Class::Punct
    }
}

fn group_of(class: Class, kind: WordKind) -> Group {
    match class {
        Class::Break | Class::Space => Group::Separator,
        Class::Underscore => match kind {
            WordKind::Word => Group::Word,
            WordKind::Subword => Group::Separator,
        },
        Class::Upper | Class::Lower | Class::Digit => Group::Word,
        Class::Punct => Group::Punct,
    }
}

/// Whether the grapheme `curr` starts a word/subword, given its
/// neighbours. See the module docs for the definition.
fn is_word_start(prev: Option<Class>, curr: Class, next: Option<Class>, kind: WordKind) -> bool {
    if group_of(curr, kind) == Group::Separator {
        return false;
    }
    let Some(prev) = prev else {
        return true;
    };
    if group_of(prev, kind) == Group::Separator {
        return true;
    }
    if group_of(prev, kind) != group_of(curr, kind) {
        return true;
    }
    if kind == WordKind::Subword {
        let letter_or_digit = |c: Class| matches!(c, Class::Upper | Class::Lower | Class::Digit);
        if letter_or_digit(prev) && letter_or_digit(curr) {
            if (prev == Class::Digit) != (curr == Class::Digit) {
                return true;
            }
            if curr == Class::Upper {
                match prev {
                    Class::Lower => return true,
                    Class::Upper => return next == Some(Class::Lower),
                    _ => {}
                }
            }
        }
    }
    false
}

fn line_start_byte(text: &str, byte: usize) -> usize {
    let bytes = text.as_bytes();
    let byte = byte.min(bytes.len());
    let mut i = byte;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'\n' => return i + 1,
            b'\r' => {
                // A `\r` immediately before `byte` whose `\n` sits at or
                // after `byte` is a CRLF straddling the position: it
                // terminates the current line, so keep scanning.
                if i + 1 == byte && byte < bytes.len() && bytes[byte] == b'\n' {
                    continue;
                }
                return i + 1;
            }
            _ => {}
        }
    }
    0
}

fn line_end_byte(text: &str, byte: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = byte.min(bytes.len());
    while i < bytes.len() {
        if bytes[i] == b'\r' || bytes[i] == b'\n' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn next_line_start_byte(text: &str, line_start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let end = line_end_byte(text, line_start);
    if end >= bytes.len() {
        return None;
    }
    let after = if bytes[end] == b'\r' && end + 1 < bytes.len() && bytes[end + 1] == b'\n' {
        end + 2
    } else {
        end + 1
    };
    Some(after)
}

fn prev_line_start_byte(text: &str, line_start: usize) -> usize {
    if line_start == 0 {
        return 0;
    }
    line_start_byte(text, line_start - 1)
}

fn is_blank_line(text: &str, line_start: usize) -> bool {
    let end = line_end_byte(text, line_start);
    text[line_start..end].chars().all(char::is_whitespace)
}

/// Start byte of the paragraph block containing the non-blank line at
/// `line_start`.
fn paragraph_block_start(text: &str, mut line_start: usize) -> usize {
    while line_start > 0 {
        let prev = prev_line_start_byte(text, line_start);
        if is_blank_line(text, prev) {
            break;
        }
        line_start = prev;
    }
    line_start
}

fn paragraph_forward_byte(text: &str, byte: usize) -> usize {
    let mut ls = line_start_byte(text, byte);
    // Skip the rest of the current paragraph.
    while !is_blank_line(text, ls) {
        match next_line_start_byte(text, ls) {
            Some(next) => ls = next,
            None => return text.len(),
        }
    }
    // Skip blank separator lines.
    while is_blank_line(text, ls) {
        match next_line_start_byte(text, ls) {
            Some(next) => ls = next,
            None => return text.len(),
        }
    }
    ls
}

fn paragraph_backward_byte(text: &str, byte: usize) -> usize {
    let ls = line_start_byte(text, byte);
    if !is_blank_line(text, ls) {
        let block = paragraph_block_start(text, ls);
        if byte > block {
            return block;
        }
    }
    // Previous paragraph: walk up over blank lines, then to its block start.
    if ls == 0 {
        return 0;
    }
    let mut cur = prev_line_start_byte(text, ls);
    loop {
        if is_blank_line(text, cur) {
            if cur == 0 {
                return 0;
            }
            cur = prev_line_start_byte(text, cur);
        } else {
            return paragraph_block_start(text, cur);
        }
    }
}

fn byte_at_grapheme_column(
    text: &str,
    line_start: usize,
    content_end: usize,
    column: usize,
) -> usize {
    if column == 0 {
        return line_start;
    }
    let slice = &text[line_start..content_end];
    if slice.is_ascii() {
        // Grapheme starts are every byte except the LF of a CRLF pair.
        let bytes = slice.as_bytes();
        let mut seen = 0usize;
        for i in 0..bytes.len() {
            if i > 0 && bytes[i] == b'\n' && bytes[i - 1] == b'\r' {
                continue;
            }
            if seen == column {
                return line_start + i;
            }
            seen += 1;
        }
        return content_end;
    }
    for (i, (off, _)) in text[line_start..content_end]
        .grapheme_indices(true)
        .enumerate()
    {
        if i == column {
            return line_start + off;
        }
    }
    content_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Selection;

    fn hidden_range(start: usize, end: usize) -> Range<usize> {
        start..end
    }

    /// Family emoji: 👨 ZWJ 👩 ZWJ 👧 ZWJ 👦 — 7 scalars, 1 grapheme.
    const FAMILY: &str = "👨\u{200d}👩\u{200d}👧\u{200d}👦";

    #[test]
    fn grapheme_ascii_and_boundaries() {
        let t = "abc";
        assert_eq!(next_grapheme(t, 0), 1);
        assert_eq!(next_grapheme(t, 2), 3);
        assert_eq!(next_grapheme(t, 3), 3);
        assert_eq!(prev_grapheme(t, 3), 2);
        assert_eq!(prev_grapheme(t, 0), 0);
        assert_eq!(next_grapheme("", 0), 0);
        assert_eq!(prev_grapheme("", 0), 0);
        // Out-of-range positions clamp instead of panicking.
        assert_eq!(next_grapheme(t, 99), 3);
        assert_eq!(prev_grapheme(t, 99), 2);
    }

    #[test]
    fn grapheme_combining_and_emoji_variants() {
        // e + combining acute = 1 grapheme, 2 chars.
        let t = "e\u{301}x";
        assert_eq!(next_grapheme(t, 0), 2);
        assert_eq!(next_grapheme(t, 2), 3);
        assert_eq!(prev_grapheme(t, 2), 0);
        // Skin-tone modifier joins.
        let t = "👍🏽!";
        assert_eq!(next_grapheme(t, 0), 2);
        assert_eq!(prev_grapheme(t, 2), 0);
        // Flag: two regional indicators, one grapheme.
        let t = "🇺🇸x";
        assert_eq!(next_grapheme(t, 0), 2);
        assert_eq!(prev_grapheme(t, 3), 2);
        // Keycap: digit + VS16 + combining enclosing keycap.
        let t = "1\u{fe0f}\u{20e3}x";
        assert_eq!(next_grapheme(t, 0), 3);
        assert_eq!(prev_grapheme(t, 3), 0);
    }

    #[test]
    fn grapheme_zwj_family_is_one_step() {
        let t = format!("a{FAMILY}b");
        assert_eq!(t.chars().count(), 9);
        assert_eq!(next_grapheme(&t, 1), 8);
        assert_eq!(prev_grapheme(&t, 8), 1);
        // Mid-grapheme positions move to the boundary in their direction.
        assert_eq!(next_grapheme(&t, 4), 8);
        assert_eq!(prev_grapheme(&t, 4), 1);
        assert!(is_grapheme_boundary(&t, 1));
        assert!(is_grapheme_boundary(&t, 8));
        assert!(!is_grapheme_boundary(&t, 4));
    }

    #[test]
    fn grapheme_crlf_is_one_step() {
        let t = "a\r\nb";
        assert_eq!(next_grapheme(t, 1), 3);
        assert_eq!(next_grapheme(t, 2), 3); // mid-CRLF
        assert_eq!(prev_grapheme(t, 3), 1);
        assert_eq!(prev_grapheme(t, 2), 1); // mid-CRLF
        let t = "a\rb\nc";
        assert_eq!(next_grapheme(t, 1), 2);
        assert_eq!(next_grapheme(t, 2), 3);
        assert_eq!(next_grapheme(t, 3), 4);
    }

    #[test]
    fn grapheme_walk_reconstructs_text() {
        let t = format!("hi {FAMILY}\r\ne\u{301} 🇺🇸\nend");
        let mut pos = 0;
        let mut rebuilt = String::new();
        let chars: Vec<char> = t.chars().collect();
        while pos < chars.len() {
            let next = next_grapheme(&t, pos);
            assert!(next > pos && next <= chars.len());
            rebuilt.extend(&chars[pos..next]);
            pos = next;
        }
        assert_eq!(rebuilt, t);
        // And backwards.
        let mut rebuilt = String::new();
        while pos > 0 {
            let prev = prev_grapheme(&t, pos);
            assert!(prev < pos);
            rebuilt = chars[prev..pos].iter().collect::<String>() + &rebuilt;
            pos = prev;
        }
        assert_eq!(rebuilt, t);
    }

    #[test]
    fn word_kind_word_movement() {
        let t = "hello world";
        assert_eq!(next_word_start(t, 0, WordKind::Word), 6);
        assert_eq!(next_word_start(t, 3, WordKind::Word), 6);
        assert_eq!(next_word_start(t, 6, WordKind::Word), 11);
        assert_eq!(prev_word_start(t, 11, WordKind::Word), 6);
        assert_eq!(prev_word_start(t, 8, WordKind::Word), 6);
        assert_eq!(prev_word_start(t, 6, WordKind::Word), 0);
        assert_eq!(prev_word_start(t, 0, WordKind::Word), 0);
        assert_eq!(next_word_end(t, 0, WordKind::Word), 5);
        assert_eq!(next_word_end(t, 3, WordKind::Word), 5);
        assert_eq!(next_word_end(t, 5, WordKind::Word), 11);
        assert_eq!(next_word_end(t, 11, WordKind::Word), 11);
    }

    #[test]
    fn word_kind_word_underscore_and_punctuation() {
        // Underscore joins in Word kind.
        let t = "foo_bar baz";
        assert_eq!(next_word_start(t, 0, WordKind::Word), 8);
        assert_eq!(next_word_end(t, 0, WordKind::Word), 7);
        // Punctuation runs are words of their own.
        let t = "a++b";
        assert_eq!(next_word_start(t, 0, WordKind::Word), 1);
        assert_eq!(next_word_start(t, 1, WordKind::Word), 3);
        assert_eq!(next_word_end(t, 0, WordKind::Word), 1);
        assert_eq!(next_word_end(t, 1, WordKind::Word), 3);
        assert_eq!(prev_word_start(t, 4, WordKind::Word), 3);
        assert_eq!(prev_word_start(t, 3, WordKind::Word), 1);
        // Whitespace runs of mixed kinds are skipped, incl CRLF.
        let t = "a \t\r\n  b";
        assert_eq!(next_word_start(t, 0, WordKind::Word), 7);
        assert_eq!(prev_word_start(t, 8, WordKind::Word), 7);
        assert_eq!(prev_word_start(t, 7, WordKind::Word), 0);
        // No further word.
        assert_eq!(next_word_start("a ", 0, WordKind::Word), 2);
        assert_eq!(next_word_start("   ", 0, WordKind::Word), 3);
        assert_eq!(prev_word_start("   ", 3, WordKind::Word), 0);
        assert_eq!(next_word_start("", 0, WordKind::Word), 0);
    }

    #[test]
    fn subword_camel_and_acronym() {
        let t = "parseXMLParser";
        // parse(0) XML(5) Parser(8)
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 5);
        assert_eq!(next_word_start(t, 5, WordKind::Subword), 8);
        assert_eq!(next_word_start(t, 8, WordKind::Subword), 14);
        assert_eq!(prev_word_start(t, 14, WordKind::Subword), 8);
        assert_eq!(prev_word_start(t, 8, WordKind::Subword), 5);
        assert_eq!(prev_word_start(t, 6, WordKind::Subword), 5);
        assert_eq!(next_word_end(t, 0, WordKind::Subword), 5);
        assert_eq!(next_word_end(t, 5, WordKind::Subword), 8);
        assert_eq!(next_word_end(t, 8, WordKind::Subword), 14);
        // Trailing acronym: no boundary inside XML.
        let t = "parseXML";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 5);
        assert_eq!(next_word_start(t, 5, WordKind::Subword), 8);
        // Word kind sees one word.
        assert_eq!(next_word_start("parseXMLParser", 0, WordKind::Word), 14);
    }

    #[test]
    fn subword_snake_digits_and_leading_underscore() {
        let t = "snake_case_name";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 6);
        assert_eq!(next_word_start(t, 6, WordKind::Subword), 11);
        assert_eq!(next_word_start(t, 11, WordKind::Subword), 15);
        assert_eq!(prev_word_start(t, 15, WordKind::Subword), 11);
        assert_eq!(prev_word_start(t, 11, WordKind::Subword), 6);
        assert_eq!(next_word_end(t, 0, WordKind::Subword), 5);
        assert_eq!(next_word_end(t, 6, WordKind::Subword), 10);

        let t = "value42x";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 5);
        assert_eq!(next_word_start(t, 5, WordKind::Subword), 7);
        assert_eq!(next_word_start(t, 7, WordKind::Subword), 8);

        let t = "HTTP2Server";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 4);
        assert_eq!(next_word_start(t, 4, WordKind::Subword), 5);
        assert_eq!(prev_word_start(t, 11, WordKind::Subword), 5);

        let t = "_privateVar";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 1);
        assert_eq!(next_word_start(t, 1, WordKind::Subword), 8);
        assert_eq!(prev_word_start(t, 1, WordKind::Subword), 0);
        // Word kind keeps the leading underscore in the word.
        assert_eq!(next_word_start(t, 0, WordKind::Word), 11);
    }

    #[test]
    fn subword_unicode_case() {
        // ü (lower) -> C (upper) is a hump; ÄpfelKuchen splits before K.
        let t = "überClose";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 4);
        let t = "ÄpfelKuchen";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 5);
        // Caseless scripts count as lowercase: no hump into "test".
        let t = "你好世界test";
        assert_eq!(next_word_start(t, 0, WordKind::Subword), 8);
    }

    #[test]
    fn word_walk_visits_every_start_in_order() {
        let t = "parseHTTPResponse2xx_done";
        let mut starts = vec![0];
        let mut pos = 0;
        loop {
            pos = next_word_start(t, pos, WordKind::Subword);
            starts.push(pos);
            if pos >= t.chars().count() {
                break;
            }
        }
        assert_eq!(starts, vec![0, 5, 9, 17, 18, 21, 25]);
        // prev_word_start inverts the walk.
        let mut pos = 25;
        for &want in [21, 18, 17, 9, 5, 0].iter() {
            pos = prev_word_start(t, pos, WordKind::Subword);
            assert_eq!(pos, want);
        }
    }

    #[test]
    fn line_start_and_end_lf_crlf_cr() {
        let t = "ab\ncd\r\nef\rgh";
        //          012 345 678
        assert_eq!(line_start(t, 0), 0);
        assert_eq!(line_start(t, 1), 0);
        assert_eq!(line_end(t, 1), 2);
        assert_eq!(line_start(t, 3), 3);
        assert_eq!(line_end(t, 4), 5);
        assert_eq!(line_start(t, 6), 3); // mid-CRLF snaps to its line
        assert_eq!(line_end(t, 6), 5);
        assert_eq!(line_start(t, 7), 7);
        assert_eq!(line_end(t, 8), 9);
        assert_eq!(line_start(t, 10), 10); // lone-\r line "gh"
        assert_eq!(line_end(t, 10), 12);
        assert_eq!(line_end(t, 2), 2); // on the break itself
    }

    #[test]
    fn line_start_and_end_trailing_break_and_empty() {
        let t = "ab\n";
        assert_eq!(line_start(t, 3), 3); // empty last line
        assert_eq!(line_end(t, 3), 3);
        assert_eq!(line_start(t, 2), 0);
        assert_eq!(line_end(t, 2), 2);
        assert_eq!(line_start("", 0), 0);
        assert_eq!(line_end("", 0), 0);
        assert_eq!(smart_line_start("", 0), 0);
        assert_eq!(next_paragraph_start("", 0), 0);
        assert_eq!(prev_paragraph_start("", 0), 0);
    }

    #[test]
    fn smart_home_toggles() {
        let t = "    fn main()";
        assert_eq!(smart_line_start(t, 13), 4);
        assert_eq!(smart_line_start(t, 2), 4); // inside the indent
        assert_eq!(smart_line_start(t, 4), 0);
        assert_eq!(smart_line_start(t, 0), 4);
        // Unindented: stays at column 0.
        let t = "fn main()";
        assert_eq!(smart_line_start(t, 5), 0);
        assert_eq!(smart_line_start(t, 0), 0);
        // Tab indent.
        let t = "\t\tcode";
        assert_eq!(smart_line_start(t, 6), 2);
        assert_eq!(smart_line_start(t, 2), 0);
        // Whitespace-only line toggles column 0 <-> line end.
        let t = "ab\n   \ncd";
        assert_eq!(smart_line_start(t, 6), 3);
        assert_eq!(smart_line_start(t, 3), 6);
        // Emoji line: first non-whitespace is after the indent grapheme.
        let t = format!("  {FAMILY} x");
        assert_eq!(smart_line_start(&t, 10), 2);
    }

    #[test]
    fn paragraph_movement() {
        let t = "one\ntwo\n\nthree\nfour\n   \nfive";
        // Lines start at 0 ("one"), 4 ("two"), 8 (blank), 9 ("three"),
        // 15 ("four"), 20 ("   "), 24 ("five"); text length 28.
        assert_eq!(next_paragraph_start(t, 0), 9);
        assert_eq!(next_paragraph_start(t, 5), 9); // mid-paragraph
        assert_eq!(next_paragraph_start(t, 8), 9); // on the blank line
        assert_eq!(next_paragraph_start(t, 9), 24);
        assert_eq!(next_paragraph_start(t, 24), 28); // nothing after: end
        assert_eq!(prev_paragraph_start(t, 28), 24);
        assert_eq!(prev_paragraph_start(t, 26), 24);
        assert_eq!(prev_paragraph_start(t, 24), 9);
        assert_eq!(prev_paragraph_start(t, 12), 9);
        assert_eq!(prev_paragraph_start(t, 9), 0);
        assert_eq!(prev_paragraph_start(t, 0), 0);

        // CRLF document, leading blank lines.
        let t = "\r\n\r\nalpha\r\nbeta\r\n\r\ngamma";
        assert_eq!(next_paragraph_start(t, 0), 4);
        assert_eq!(next_paragraph_start(t, 4), 19);
        assert_eq!(prev_paragraph_start(t, 19), 4);
        assert_eq!(prev_paragraph_start(t, 20), 19);
        assert_eq!(prev_paragraph_start(t, 4), 0);

        // Single paragraph.
        let t = "only\nthis";
        assert_eq!(next_paragraph_start(t, 0), 9);
        assert_eq!(prev_paragraph_start(t, 9), 0);
    }

    #[test]
    fn document_start_and_end() {
        assert_eq!(document_start("abc", 2), 0);
        assert_eq!(document_end("abc", 0), 3);
        assert_eq!(document_end("", 0), 0);
    }

    #[test]
    fn vertical_moves_preserve_goal_column() {
        let t = "long line here\nx\nanother line";
        // chars: line0 0..14, \n14, "x"15, \n16, line2 17..
        let (pos, goal) = move_down(t, 4, None);
        assert_eq!((pos, goal), (16, Some(4)));
        let (pos, goal) = move_down(t, pos, goal);
        assert_eq!((pos, goal), (21, Some(4)));
        let (pos, goal) = move_up(t, pos, goal);
        assert_eq!((pos, goal), (16, Some(4)));
        let (pos, goal) = move_up(t, pos, goal);
        assert_eq!((pos, goal), (4, Some(4)));
        // An explicit goal wins over the current column.
        let (pos, goal) = move_down(t, 0, Some(3));
        assert_eq!((pos, goal), (16, Some(3)));
    }

    #[test]
    fn vertical_moves_at_document_edges() {
        let t = "ab\ncd";
        // Up on the first line goes to document start.
        assert_eq!(move_up(t, 2, None), (0, Some(2)));
        // Down on the last line goes to its end.
        assert_eq!(move_down(t, 4, None), (5, Some(1)));
        // Down onto / up from an empty final line after a trailing break.
        let t = "ab\n";
        assert_eq!(move_down(t, 1, None), (3, Some(1)));
        assert_eq!(move_up(t, 3, Some(1)), (1, Some(1)));
        // Empty text.
        assert_eq!(move_down("", 0, None), (0, Some(0)));
        assert_eq!(move_up("", 0, None), (0, Some(0)));
    }

    #[test]
    fn vertical_moves_count_grapheme_columns() {
        // Line 0: a(0) b(1) <family>(2..9) c(9) d(10) — grapheme
        // columns: char 9 ("c") is column 3; line 1 "xyz" starts at 12.
        let t = format!("ab{FAMILY}cd\nxyz");
        assert_eq!(grapheme_column(&t, 9), 3);
        let (pos, goal) = move_down(&t, 9, None);
        assert_eq!((pos, goal), (15, Some(3))); // clamped to "xyz" end
        let (pos, goal) = move_down(&t, 2, Some(3));
        assert_eq!(pos, 15); // "xyz" has only 3 graphemes: its end
        let (pos, _) = move_up(&t, pos, goal);
        assert_eq!(pos, 9); // column 3 on line 0 is after the family
                            // CRLF lines.
        let t = "abcd\r\nxy\r\nwxyz";
        let (pos, goal) = move_down(t, 3, None);
        assert_eq!((pos, goal), (8, Some(3)));
        let (pos, _) = move_down(t, pos, goal);
        assert_eq!(pos, 13);
    }

    #[test]
    fn vertical_walk_covers_document() {
        let t = "a\nbb\nccc\ndddd";
        let mut pos = 0;
        let mut goal = None;
        let mut visited = vec![pos];
        loop {
            let (next, g) = move_down(t, pos, goal);
            goal = g;
            if next == pos {
                break;
            }
            visited.push(next);
            pos = next;
        }
        assert_eq!(pos, 13);
        assert_eq!(visited, vec![0, 2, 5, 9, 13]);
    }

    #[test]
    fn apply_motion_dispatches_and_resets_goal() {
        let t = "one two\nthree four";
        let sel = Selection::cursor(0);
        let (pos, goal) = apply_motion(t, sel.head, Motion::WordForward(WordKind::Word), Some(9));
        assert_eq!((pos, goal), (4, None));
        let (pos, _) = apply_motion(t, pos, Motion::Down, None);
        assert_eq!(pos, 12); // column 4 on line 1 ("three four": col4 = 'e'+1)
        let (pos, goal) = apply_motion(t, pos, Motion::Up, Some(4));
        assert_eq!((pos, goal), (4, Some(4)));
        let (pos, goal) = apply_motion(t, pos, Motion::DocumentEnd, goal);
        assert_eq!((pos, goal), (18, None));
        // Every variant is exercised so dispatch cannot silently skip one.
        let motions = [
            Motion::GraphemeLeft,
            Motion::GraphemeRight,
            Motion::WordForward(WordKind::Subword),
            Motion::WordBackward(WordKind::Subword),
            Motion::WordEnd(WordKind::Word),
            Motion::LineStart,
            Motion::SmartLineStart,
            Motion::LineEnd,
            Motion::ParagraphForward,
            Motion::ParagraphBackward,
            Motion::DocumentStart,
            Motion::DocumentEnd,
            Motion::Up,
            Motion::Down,
        ];
        for m in motions {
            let (p, _) = apply_motion(t, 5, m, None);
            assert!(p <= t.chars().count(), "{m:?} out of range");
        }
    }

    // --- fold-aware movement (issue #741 slice 4) ----------------------

    #[test]
    fn apply_motion_folded_steps_visible_lines_with_goal_column() {
        // Lines 1..=3 are hidden by a closed fold headed at line 0.
        let t = "long line here\nhidden1\nhidden2\nhidden3\nx\nanother line";
        let hidden = [hidden_range(1, 4)];
        // Down skips the whole fold in one step, clamping the goal to "x".
        let (pos, goal) = apply_motion_folded(t, 4, Motion::Down, None, &hidden);
        assert_eq!((pos, goal), (40, Some(4))); // "x" line end
                                                // Goal column is restored on the longer line after the fold.
        let (pos, goal) = apply_motion_folded(t, pos, Motion::Down, goal, &hidden);
        assert_eq!((pos, goal), (45, Some(4))); // column 4 of "another line"
                                                // Up walks back through the same visible lines.
        let (pos, goal) = apply_motion_folded(t, pos, Motion::Up, goal, &hidden);
        assert_eq!((pos, goal), (40, Some(4)));
        let (pos, goal) = apply_motion_folded(t, pos, Motion::Up, goal, &hidden);
        assert_eq!((pos, goal), (4, Some(4)));
        // First visible line: today's move_up document-start edge.
        assert_eq!(
            apply_motion_folded(t, pos, Motion::Up, goal, &hidden),
            (0, Some(4))
        );
        // An explicit goal wins over the current column.
        assert_eq!(
            apply_motion_folded(t, 0, Motion::Down, Some(3), &hidden),
            (40, Some(3))
        );
        // Immediate neighbours (no fold between) step one line as today.
        let no_fold_here = [hidden_range(5, 6)];
        assert_eq!(
            apply_motion_folded(t, 0, Motion::Down, None, &no_fold_here),
            (15, Some(0))
        );
    }

    #[test]
    fn apply_motion_folded_edges_and_range_jumps() {
        let t = "a\nb\nc\nd";
        // Hidden lines 1 and 2: visible lines are 0 and 3.
        let hidden = [hidden_range(1, 3)];
        assert_eq!(
            apply_motion_folded(t, 0, Motion::Down, None, &hidden),
            (6, Some(0))
        );
        assert_eq!(
            apply_motion_folded(t, 6, Motion::Up, None, &hidden),
            (0, Some(0))
        );
        // A fold whose hidden lines run to the end of the buffer: the
        // header is the last visible line, so Down keeps today's
        // last-line edge (current line end) with the goal preserved.
        let t_end = "header\nh1\nh2";
        let hidden_end = [hidden_range(1, 3)];
        assert_eq!(
            apply_motion_folded(t_end, 3, Motion::Down, None, &hidden_end),
            (6, Some(3))
        );
        // Hidden starting position normalises to the header first.
        assert_eq!(
            apply_motion_folded(t, 2, Motion::Down, None, &hidden),
            (6, Some(0))
        );
        assert_eq!(
            apply_motion_folded(t, 2, Motion::Up, None, &hidden),
            (0, Some(0))
        );
        // CRLF lines count as one break per line.
        let crlf = "ab\r\ncd\r\nef\r\ngh";
        let hidden_crlf = [hidden_range(1, 3)];
        assert_eq!(
            apply_motion_folded(crlf, 1, Motion::Down, None, &hidden_crlf),
            (13, Some(1)) // line 3 "gh" starts at char 12
        );
        assert_eq!(
            apply_motion_folded(crlf, 13, Motion::Up, Some(1), &hidden_crlf),
            (1, Some(1))
        );
        // A hidden origin normalises to the header before a class-C
        // motion too: LineEnd from inside lines 1..=2 ends the header.
        let t_class_c = "header\nab\ncd\ntail";
        let hidden_class_c = [hidden_range(1, 3)];
        assert_eq!(
            apply_motion_folded(t_class_c, 9, Motion::LineEnd, None, &hidden_class_c),
            (6, None)
        );
    }

    #[test]
    fn apply_motion_folded_class_c_snaps_hidden_landings() {
        // Hidden lines 2 and 3 (including the final line): DocumentEnd
        // snaps to the enclosing fold's header line start.
        let t = "a\nb\nc\nd";
        let hidden = [hidden_range(2, 4)];
        assert_eq!(
            apply_motion_folded(t, 0, Motion::DocumentEnd, None, &hidden),
            (2, None)
        );
        // WordForward from a header whose next logical word lies in the
        // hidden line snaps back onto the header line start (fold stays
        // closed).
        let w = "ab\ncd\nef";
        let hidden_mid = [hidden_range(1, 2)];
        assert_eq!(
            apply_motion_folded(w, 0, Motion::WordForward(WordKind::Word), None, &hidden_mid),
            (0, None)
        );
        // A visible class-C landing is unchanged.
        assert_eq!(
            apply_motion_folded(w, 6, Motion::LineEnd, None, &hidden_mid),
            (8, None)
        );
        // Indented header: snap is the header line start (column 0).
        let indented = "  head\nhidden";
        let hidden_indent = [hidden_range(1, 2)];
        assert_eq!(
            apply_motion_folded(indented, 0, Motion::DocumentEnd, None, &hidden_indent),
            (0, None)
        );
    }

    // --- property tests -------------------------------------------------

    mod properties {
        use super::*;
        use tear_pbt::prelude::*;

        /// Pieces chosen to stress grapheme/word/line rules: ZWJ emoji,
        /// flags, combining marks, CRLF/CR/LF, camel humps, underscores.
        fn pieces() -> Gen<&'static str> {
            gens::constant_from(vec![
                "a",
                "B",
                "_",
                "1",
                " ",
                "  ",
                "\t",
                "\n",
                "\r\n",
                "\r",
                "é",
                "e\u{301}",
                "👨\u{200d}👩\u{200d}👧\u{200d}👦",
                "🇺🇸",
                "👍🏽",
                "XML",
                "case",
                "ß",
                "α",
                "Ω",
                "++",
                ".",
                "",
                "\u{2028}",
            ])
        }

        fn text_and_pos() -> Gen<(String, usize)> {
            gens::tuple((gens::vec(pieces(), 0..40), gens::usize_range(0..=63)))
                .map(|(ps, pos)| (ps.concat(), pos))
        }

        fn any_motion() -> Gen<Motion> {
            let word_kind = gens::constant_from(vec![WordKind::Word, WordKind::Subword]);
            gens::one_of(vec![
                gens::constant(Motion::GraphemeLeft),
                gens::constant(Motion::GraphemeRight),
                word_kind.clone().map(Motion::WordForward),
                word_kind.clone().map(Motion::WordBackward),
                word_kind.map(Motion::WordEnd),
                gens::constant(Motion::LineStart),
                gens::constant(Motion::SmartLineStart),
                gens::constant(Motion::LineEnd),
                gens::constant(Motion::ParagraphForward),
                gens::constant(Motion::ParagraphBackward),
                gens::constant(Motion::DocumentStart),
                gens::constant(Motion::DocumentEnd),
                gens::constant(Motion::Up),
                gens::constant(Motion::Down),
            ])
        }

        type HiddenCase = ((String, usize), Motion, Option<usize>, Vec<(usize, usize)>);

        fn clamp_pos(text: &str, pos: usize) -> usize {
            pos.min(text.chars().count())
        }

        /// Smallest grapheme boundary >= pos.
        fn snap_up(text: &str, pos: usize) -> usize {
            let p = clamp_pos(text, pos);
            if is_grapheme_boundary(text, p) {
                p
            } else {
                next_grapheme(text, p)
            }
        }

        #[test]
        fn apply_motion_folded_no_hidden_equals_apply_motion() {
            property(
                gens::tuple((
                    text_and_pos(),
                    any_motion(),
                    gens::option(gens::usize_range(0..=31)),
                )),
                |_cx, ((text, pos), motion, goal): ((String, usize), Motion, Option<usize>)| {
                    let expected = apply_motion(&text, pos, motion, goal);
                    let actual = apply_motion_folded(&text, pos, motion, goal, &[]);
                    prop_assert_eq!(actual, expected);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn apply_motion_folded_never_lands_on_hidden_lines() {
            property(
                gens::tuple((
                    text_and_pos(),
                    any_motion(),
                    gens::option(gens::usize_range(0..=31)),
                    gens::vec(
                        gens::tuple((
                            gens::usize_range(0..=63),
                            gens::usize_range(1..=15),
                        )),
                        0..4,
                    ),
                )),
                |_cx,
                 ((text, pos), motion, goal, raw_ranges): HiddenCase| {
                    let line_count = line_index_at_line_start(&text, text.len()) + 1;
                    let mut hidden: Vec<Range<usize>> = Vec::new();
                    for (raw_start, len) in raw_ranges {
                        // A valid hidden range never starts at line 0 (a fold
                        // header is always visible).
                        if line_count <= 1 {
                            continue;
                        }
                        let start = 1 + raw_start % (line_count - 1);
                        let end = (start + len).min(line_count);
                        if end > start {
                            hidden.push(start..end);
                        }
                    }
                    hidden.sort_by_key(|r| (r.start, r.end));
                    // Merge overlapping ranges so the sorted/disjoint contract holds.
                    let mut merged: Vec<Range<usize>> = Vec::new();
                    for range in hidden {
                        match merged.last_mut() {
                            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                            _ => merged.push(range),
                        }
                    }
                    let (landed, _) = apply_motion_folded(&text, pos, motion, goal, &merged);
                    let landed = landed.min(text.chars().count());
                    let byte = text.char_indices().nth(landed).map_or(text.len(), |(b, _)| b);
                    let line = line_index_at_line_start(&text, line_start_byte(&text, byte));
                    prop_assert!(
                        !merged.iter().any(|r| r.start <= line && line < r.end),
                        "landed on hidden line {line}: {landed} in {text:?} hidden {merged:?} motion {motion:?}"
                    );
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn grapheme_moves_are_bounded_boundaries_and_roundtrip() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                let len = text.chars().count();
                let pos = clamp_pos(&text, raw);
                let next = next_grapheme(&text, pos);
                let prev = prev_grapheme(&text, pos);
                prop_assert!(next >= pos && next <= len);
                prop_assert!(prev <= pos);
                prop_assert!(is_grapheme_boundary(&text, next));
                prop_assert!(is_grapheme_boundary(&text, prev));
                if pos < len {
                    prop_assert!(next > pos);
                }
                if pos > 0 {
                    prop_assert!(prev < pos);
                }
                if is_grapheme_boundary(&text, pos) && pos < len {
                    prop_assert_eq!(prev_grapheme(&text, next), pos);
                }
                if is_grapheme_boundary(&text, pos) && pos > 0 {
                    prop_assert_eq!(next_grapheme(&text, prev), pos);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn line_moves_bracket_the_position() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                let pos = snap_up(&text, raw);
                let ls = line_start(&text, pos);
                let le = line_end(&text, pos);
                prop_assert!(ls <= pos && pos <= le);
                prop_assert_eq!(line_start(&text, ls), ls);
                prop_assert_eq!(line_end(&text, le), le);
                // Smart home only ever lands within the line, and
                // toggling three times returns to the first landing
                // spot (it alternates column 0 <-> first non-whitespace).
                let home = smart_line_start(&text, pos);
                prop_assert!(home >= ls && home <= le);
                prop_assert_eq!(
                    smart_line_start(&text, smart_line_start(&text, smart_line_start(&text, pos))),
                    home
                );
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn word_forward_always_advances_and_terminates() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                let len = text.chars().count();
                for kind in [WordKind::Word, WordKind::Subword] {
                    let mut pos = clamp_pos(&text, raw);
                    let mut steps = 0;
                    while pos < len {
                        let next = next_word_start(&text, pos, kind);
                        prop_assert!(
                            next > pos && next <= len,
                            "kind {:?} pos {} next {}",
                            kind,
                            pos,
                            next
                        );
                        prop_assert!(is_grapheme_boundary(&text, next));
                        pos = next;
                        steps += 1;
                        prop_assert!(steps <= len + 1);
                    }
                    let mut pos = 0;
                    while pos < len {
                        let next = next_word_end(&text, pos, kind);
                        prop_assert!(next > pos && next <= len);
                        pos = next;
                        steps += 1;
                        prop_assert!(steps <= 2 * (len + 1));
                    }
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn word_backward_inverts_word_forward_on_starts() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                let len = text.chars().count();
                for kind in [WordKind::Word, WordKind::Subword] {
                    let pos = clamp_pos(&text, raw);
                    let start = next_word_start(&text, pos, kind);
                    if start < len {
                        // Stepping back from a word start that is not the
                        // first word lands on a strictly earlier start.
                        let back = prev_word_start(&text, start, kind);
                        prop_assert!(back < start || start == 0);
                        prop_assert!(back <= pos || back == 0);
                    }
                    let mut pos = len;
                    let mut guard = 0;
                    while pos > 0 {
                        let prev = prev_word_start(&text, pos, kind);
                        prop_assert!(prev < pos);
                        pos = prev;
                        guard += 1;
                        prop_assert!(guard <= len + 1);
                    }
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn vertical_moves_keep_goal_and_stay_bounded() {
            property(
                gens::tuple((text_and_pos(), gens::usize_range(0..=7))),
                |_cx, ((text, raw), goal_in): ((String, usize), usize)| {
                    let len = text.chars().count();
                    let pos = snap_up(&text, raw);
                    let (down, goal) = move_down(&text, pos, Some(goal_in));
                    prop_assert_eq!(goal, Some(goal_in));
                    prop_assert!(down <= len && is_grapheme_boundary(&text, down));
                    let (up, goal2) = move_up(&text, down, goal);
                    prop_assert_eq!(goal2, Some(goal_in));
                    prop_assert!(up <= len && is_grapheme_boundary(&text, up));
                    // If down actually changed lines, up returns to the
                    // original line (at the goal column).
                    if line_start(&text, down) > line_start(&text, pos) {
                        prop_assert_eq!(line_start(&text, up), line_start(&text, pos));
                    }
                    // Fresh goal is taken from the current column.
                    let (_, fresh) = move_down(&text, pos, None);
                    prop_assert_eq!(fresh, Some(grapheme_column(&text, pos)));
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn paragraph_moves_are_bounded_and_monotone() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                let len = text.chars().count();
                let pos = clamp_pos(&text, raw);
                let fwd = next_paragraph_start(&text, pos);
                let back = prev_paragraph_start(&text, pos);
                prop_assert!(fwd <= len && back <= len);
                prop_assert!(fwd >= pos || fwd == len);
                prop_assert!(back <= pos);
                prop_assert_eq!(document_start(&text, pos), 0);
                prop_assert_eq!(document_end(&text, pos), len);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn movement_never_panics_on_arbitrary_positions() {
            property(text_and_pos(), |_cx, (text, raw): (String, usize)| {
                // The core robustness promise: clamp, never panic.
                for p in [raw, usize::MAX, 0] {
                    let _ = next_grapheme(&text, p);
                    let _ = prev_grapheme(&text, p);
                    let _ = next_word_start(&text, p, WordKind::Word);
                    let _ = prev_word_start(&text, p, WordKind::Subword);
                    let _ = next_word_end(&text, p, WordKind::Subword);
                    let _ = line_start(&text, p);
                    let _ = line_end(&text, p);
                    let _ = smart_line_start(&text, p);
                    let _ = next_paragraph_start(&text, p);
                    let _ = prev_paragraph_start(&text, p);
                    let _ = move_up(&text, p, None);
                    let _ = move_down(&text, p, Some(3));
                    let _ = grapheme_column(&text, p);
                    let _ = is_grapheme_boundary(&text, p);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
