//! Vim operators (`d c y > < = g~ gu gU`) applied to motions and text
//! objects, as pure functions over a text slice and a char offset.
//!
//! This is the layer issue #51 names (operators and text objects); the
//! visual and search/ex work in #52 builds on it, so it lands here with
//! them rather than waiting for a separate operator-only change.
//! Semantics follow Vim 9.1 (`motion.txt`, `operator` docs) as probed
//! against a real Vim binary:
//!
//! * Operator counts and motion counts multiply (`2d2w` deletes four
//!   words; `d2w` and `2dw` delete two).
//! * Motion inclusivity comes from [`MotionSpec::effect`]: inclusive
//!   motions include the target character, exclusive motions stop before
//!   it (in the direction of travel), linewise motions operate on whole
//!   lines. The one refinement: an exclusive forward motion that lands
//!   on the first character of the next line (`dw` at the last word of a
//!   line) deletes only to the end of the current line, never the
//!   newline — `dw` does not join lines, `dj` does.
//! * Doubling an operator (`dd`, `cc`, `yy`, `>>`, `<<`, `gUU`…) is
//!   linewise over `count` lines.
//! * `>`/`<<` shift by `shiftwidth` columns (spaces; a leading tab
//!   counts as `shiftwidth` columns). `=` (`==`, Visual `=`) does
//!   not reindent in the engine at all: like `gq` (#529) the state
//!   layer emits the `lsp.format` command and the shell/IDEA
//!   reformats the range (#631) — IdeaVim's `=` runs the IDE
//!   formatter, it never copies the line above's indent. It
//!   therefore does not count as a text modification (no undo, no
//!   dot record).
//!
//! # Example
//!
//! ```
//! use kestrel_vim::motion::parse_motion;
//! use kestrel_vim::operator::{apply_operator_motion, Operator};
//!
//! let (text, cursor, content) = {
//!     let mut ctx = kestrel_vim::motion::MotionContext::default();
//!     let spec = parse_motion("w").unwrap();
//!     let out = apply_operator_motion("hello world", 0, Operator::Delete, spec, &mut ctx, 4).unwrap();
//!     (out.text, out.cursor, out.content.unwrap())
//! };
//! assert_eq!(text, "world");
//! assert_eq!(cursor, 0);
//! assert_eq!(content.text, "hello ");
//! ```

use crate::motion::{apply_motion, Motion, MotionContext, MotionEffect, MotionSpec};
use crate::register::{splice, RegisterContent};
use crate::text::*;
use std::ops::Range;

/// A Vim operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    /// `d` — delete.
    Delete,
    /// `c` — change (delete, then enter Insert).
    Change,
    /// `y` — yank.
    Yank,
    /// `>` — indent right.
    IndentRight,
    /// `<` — indent left.
    IndentLeft,
    /// `=` — format/reindent. Like `gq` below, the engine changes
    /// nothing itself and the state layer emits the `lsp.format`
    /// command (#631); it therefore does not count as a text
    /// modification (no undo, no dot record).
    Equal,
    /// `g~` — toggle case.
    ToggleCase,
    /// `gu` — lowercase.
    Lowercase,
    /// `gU` — uppercase.
    Uppercase,
    /// `gq` — format/reflow. IdeaVim maps it to IDEA's reformat;
    /// here the engine changes nothing itself and the state layer
    /// emits the `lsp.format` command (#529). It therefore does
    /// not count as a text modification (no undo, no dot record).
    Format,
}

impl Operator {
    /// The single-character operator key, for `d c y > < =`.
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            'd' => Operator::Delete,
            'c' => Operator::Change,
            'y' => Operator::Yank,
            '>' => Operator::IndentRight,
            '<' => Operator::IndentLeft,
            '=' => Operator::Equal,
            _ => return None,
        })
    }

    /// Parses an operator at the start of `keys`: one char (`d`, `>`, …)
    /// or a `g`-prefixed pair (`g~`, `gu`, `gU`). Returns the operator and
    /// the number of chars consumed.
    pub fn parse(keys: &str) -> Option<(Self, usize)> {
        let mut it = keys.chars();
        match it.next()? {
            'g' => match it.next()? {
                '~' => Some((Operator::ToggleCase, 2)),
                'u' => Some((Operator::Lowercase, 2)),
                'U' => Some((Operator::Uppercase, 2)),
                'q' => Some((Operator::Format, 2)),
                _ => None,
            },
            c => Operator::from_char(c).map(|op| (op, 1)),
        }
    }

    /// Whether this operator modifies the text (for dot-repeat records,
    /// `y` does not count as a change).
    pub fn modifies_text(&self) -> bool {
        !matches!(self, Operator::Yank | Operator::Format | Operator::Equal)
    }

    /// Whether this operator enters Insert mode after applying.
    pub fn enters_insert(&self) -> bool {
        matches!(self, Operator::Change)
    }
}

/// What a text object selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextObjectKind {
    /// `iw`/`aw` — a word (see [`TextObjectSpec::outer`]).
    Word,
    /// `iW`/`aW` — a WORD (whitespace-delimited).
    BigWord,
    /// `i"`/`a"`, `i'`/`a'`, ``i` ``/`a``` — quoted text on the line.
    Quote(char),
    /// `i(`/`a(`, `i[`/`a[`, `i{`/`a{`, `i<`/`a<` (and the closing forms
    /// `i)`…): bracketed text of one bracket type, nesting-aware.
    Bracket(char),
    /// `iq`/`aq` (mini.ai, #98) — the nearest quote pair of any quote
    /// character (`'`, `"`, `` ` ``) on the cursor's line.
    AnyQuote,
    /// `ib`/`ab` (mini.ai, #98) — the nearest bracket pair of any
    /// bracket type (`()`, `[]`, `{}`). This replaces Vim's classic
    /// `ib` = parentheses alias: with mini.ai enabled (Will's config)
    /// `ib` means any bracket, and `i(`/`a(` remain available for the
    /// paren-specific object.
    AnyBracket,
    /// `ia`/`aa` (argtextobj, #98) — the current argument inside the
    /// innermost enclosing `()`/`[]`/`{}` pair. The inner form is the
    /// argument trimmed of surrounding blanks; the outer form also
    /// takes one separator (see [`argument_range`]).
    Argument,
    /// `ip`/`ap` — a paragraph (run of non-blank lines).
    Paragraph,
    /// `is`/`as` — a sentence (up to `.`/`!`/`?` plus following blanks
    /// for the outer form).
    Sentence,
    /// `it`/`at` — the innermost enclosing tag pair's contents (or
    /// the pair including tags). Built into Vim (and supplied by
    /// mini.ai-style configs); tags are recognised lexically —
    /// see [`tag_range`] (#524).
    Tag,
}

/// A text object with its inner/outer form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextObjectSpec {
    /// Which object.
    pub kind: TextObjectKind,
    /// `true` for the `a` form (includes delimiters/trailing blanks),
    /// `false` for the `i` form.
    pub outer: bool,
}

impl TextObjectSpec {
    /// Parses `iw`, `aw`, `i"`, `a(`, `i)`, `ib`, … at the start of
    /// `keys`; returns the spec, chars consumed, and the remaining keys.
    pub fn parse(keys: &str) -> Option<(Self, usize)> {
        let mut it = keys.chars();
        let which = it.next()?;
        let outer = match which {
            'i' => false,
            'a' => true,
            _ => return None,
        };
        let c = it.next()?;
        let kind = match c {
            'w' => TextObjectKind::Word,
            'W' => TextObjectKind::BigWord,
            'p' => TextObjectKind::Paragraph,
            's' => TextObjectKind::Sentence,
            '"' | '\'' | '`' => TextObjectKind::Quote(c),
            '(' | ')' => TextObjectKind::Bracket('('),
            '[' | ']' => TextObjectKind::Bracket('['),
            '{' | '}' => TextObjectKind::Bracket('{'),
            '<' | '>' => TextObjectKind::Bracket('<'),
            'b' => TextObjectKind::AnyBracket,
            'B' => TextObjectKind::Bracket('{'),
            'q' => TextObjectKind::AnyQuote,
            'a' => TextObjectKind::Argument,
            't' => TextObjectKind::Tag,
            _ => return None,
        };
        Some((TextObjectSpec { kind, outer }, 2))
    }
}

/// Whether an operated range covers whole lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    /// Characters from `start` to `end - 1`.
    Charwise,
    /// Whole lines; `start` is a line start and `end` is one past the
    /// last char of the last line (excluding its newline, unless the
    /// range reaches EOF through [`range_for_motion`]'s fixup).
    Linewise,
}

/// A range an operator acts on (char offsets, `end` exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpRange {
    /// First operated char offset.
    pub start: usize,
    /// One past the last operated char offset. For linewise ranges that
    /// end at a newline, the newline is *not* included here; deletion
    /// expands to whole lines (see [`apply_operator`]).
    pub end: usize,
    /// Charwise or linewise.
    pub kind: RangeKind,
}

impl OpRange {
    /// The same range with `start <= end`.
    ///
    /// Ranges are built from a cursor and a motion/search target, and
    /// a wrapping target (a backward search that wraps past the top
    /// of the buffer, or a forward search that wraps past the bottom)
    /// lands on the opposite side of the cursor from the direction
    /// travelled — so a range assembled as `(target, cursor)` for a
    /// backward motion, or `(cursor, target)` for a forward one, can
    /// come out reversed (#229). Normalizing at the consumption sites
    /// keeps a reversed range from slicing backwards anywhere.
    pub fn normalized(self) -> Self {
        if self.start <= self.end {
            self
        } else {
            OpRange {
                start: self.end,
                end: self.start,
                kind: self.kind,
            }
        }
    }

    /// Ordered `(start, end)` bounds clamped to `len` chars, for
    /// slicing a buffer of that length.
    fn clamped_bounds(&self, len: usize) -> (usize, usize) {
        let range = self.normalized();
        let start = range.start.min(len);
        let end = range.end.min(len).max(start);
        (start, end)
    }

    /// The operated text as a register payload for delete/change/yank.
    pub fn content(&self, chars: &[char]) -> RegisterContent {
        let (start, end) = self.clamped_bounds(chars.len());
        let slice = slice_to_string(chars, start..end);
        match self.kind {
            RangeKind::Linewise => RegisterContent::linewise(slice),
            RangeKind::Charwise => RegisterContent::charwise(slice),
        }
    }

    /// Whether the range is a "large" delete (linewise or multi-line),
    /// for numbered-register routing.
    pub fn is_large(&self, chars: &[char]) -> bool {
        if self.kind == RangeKind::Linewise {
            return true;
        }
        let (start, end) = self.clamped_bounds(chars.len());
        chars[start..end].contains(&'\n')
    }

    /// [`Self::content`] computed directly on the string (#339):
    /// byte-slices the operated range instead of going through a
    /// whole-document `Vec<char>`.
    pub fn content_str(&self, text: &str) -> RegisterContent {
        let (start, end) = self.clamped_bounds(char_len(text));
        let slice = slice_char_range(text, start..end);
        match self.kind {
            RangeKind::Linewise => RegisterContent::linewise(slice),
            RangeKind::Charwise => RegisterContent::charwise(slice),
        }
    }

    /// [`Self::is_large`] computed directly on the string (#339).
    pub fn is_large_str(&self, text: &str) -> bool {
        if self.kind == RangeKind::Linewise {
            return true;
        }
        let (start, end) = self.clamped_bounds(char_len(text));
        let bs = byte_of_char(text, start);
        let be = byte_of_char(text, end);
        text[bs..be].contains('\n')
    }

    /// [`Self::lines`] computed directly on the string (#339).
    pub fn lines_str(&self, text: &str) -> (usize, usize) {
        let (start, end) = self.clamped_bounds(char_len(text));
        let last_pos = if end > start { end - 1 } else { start };
        (line_of_char(text, start), line_of_char(text, last_pos))
    }

    /// The 0-based line indices spanned by this range.
    pub fn lines(&self, chars: &[char]) -> (usize, usize) {
        let (start, end) = self.clamped_bounds(chars.len());
        // An empty span sits on its start line; `end - 1` would step
        // it onto the previous line when it starts a line.
        let last_pos = if end > start { end - 1 } else { start };
        (line_of(chars, start), line_of(chars, last_pos))
    }
}

/// Expands an operator range over every closed fold it touches
/// (`docs/vim-folds.md` §4.5): a closed fold included in an operator
/// range grows to the fold's whole logical line span and the range
/// becomes linewise. With empty `hidden` the range is returned unchanged.
pub(crate) fn expand_range_over_folds(
    text: &str,
    range: OpRange,
    hidden: &[Range<usize>],
) -> OpRange {
    if hidden.is_empty() {
        return range;
    }
    let range = range.normalized();
    let len = char_len(text);
    let start = range.start.min(len);
    let end = range.end.min(len);
    let last_pos = if end > start { end - 1 } else { start };
    let mut first_line = line_of_char(text, start);
    let mut last_line = line_of_char(text, last_pos);
    let mut touched = false;
    for hidden_range in hidden {
        // Hidden range r covers hidden lines r.start..r.end; its closed
        // fold's full logical span is header (r.start - 1) through the
        // last hidden line (r.end - 1).
        let fold_first = hidden_range.start.saturating_sub(1);
        let fold_last = hidden_range.end.saturating_sub(1);
        if last_line >= fold_first && first_line <= fold_last {
            first_line = first_line.min(fold_first);
            last_line = last_line.max(fold_last);
            touched = true;
        }
    }
    if !touched {
        return range;
    }
    let (start_line, _) = line_range_by_index_char(text, first_line);
    let (_, end_line) = line_range_by_index_char(text, last_line);
    OpRange {
        start: start_line,
        end: end_line,
        kind: RangeKind::Linewise,
    }
}

/// Computes the range a motion selects for an operator at `cursor`.
/// Returns `None` when the motion fails (finds nothing, `h` at line
/// start, …), in which case no operator action happens — Vim likewise
/// aborts the operator on a failed motion.
pub fn range_for_motion(
    text: &str,
    cursor: usize,
    spec: MotionSpec,
    ctx: &mut MotionContext,
) -> Option<OpRange> {
    range_for_motion_raw(text, cursor, spec, ctx)
        .map(|range| expand_range_over_folds(text, range, &ctx.hidden_lines))
}

fn range_for_motion_raw(
    text: &str,
    cursor: usize,
    spec: MotionSpec,
    ctx: &mut MotionContext,
) -> Option<OpRange> {
    // Byte-based (#339): the motion engine already works on `&str`
    // without allocating; the range fixups below only scan around
    // the cursor/target lines instead of materializing `Vec<char>`.
    let cursor = clamp_normal_cursor_str(text, cursor);
    let effect = spec.effect(ctx);
    let target = match apply_motion(text, cursor, spec, ctx) {
        Some(t) => t,
        None => {
            // Vim operator special case: `dw`/`dW` when the word
            // motion runs out of words deletes to end-of-line instead
            // of aborting the operator (probed: `dw` on the last word,
            // and on a one-char buffer, deletes to EOL).
            if matches!(spec.motion, Motion::WordForward | Motion::WordForwardBig) {
                let le = line_end_char_content(text, cursor);
                if cursor < le {
                    return Some(OpRange {
                        start: cursor,
                        end: le,
                        kind: RangeKind::Charwise,
                    });
                }
            }
            // `l` on the last char of a line cannot move, so
            // `apply_motion` returns None — but Vim still operates
            // on that char (`yl` yanks it, `dl` deletes it; #693).
            if spec.motion == Motion::Right {
                let le = line_end_char_content(text, cursor);
                if cursor < le {
                    return Some(OpRange {
                        start: cursor,
                        end: le,
                        kind: RangeKind::Charwise,
                    });
                }
            }
            return None;
        }
    };
    Some(match effect {
        MotionEffect::Linewise => {
            let (lo, hi) = (cursor.min(target), cursor.max(target));
            OpRange {
                start: line_start_char(text, lo),
                end: line_end_char(text, hi),
                kind: RangeKind::Linewise,
            }
        }
        MotionEffect::Inclusive => {
            let (lo, hi) = (cursor.min(target), cursor.max(target));
            OpRange {
                start: lo,
                end: hi + 1,
                kind: RangeKind::Charwise,
            }
        }
        MotionEffect::Exclusive => {
            if target > cursor {
                // dw-style: never eat the newline into the next line.
                // On a CRLF line the exclusive end stops before the
                // `'\r'` too, so the terminator survives intact.
                let mut end = if target > 0 && char_at(text, target - 1) == Some('\n') {
                    if target >= 2 && char_at(text, target - 2) == Some('\r') {
                        target - 2
                    } else {
                        target - 1
                    }
                } else {
                    target
                };
                // A word-forward motion clamped at the very last char
                // of the buffer includes that char for operators
                // (Vim: `dw` on the last word deletes the whole word).
                if matches!(spec.motion, Motion::WordForward | Motion::WordForwardBig)
                    && !text.is_empty()
                    && target == char_len(text) - 1
                {
                    end = target + 1;
                }
                // `l` clamped at the last char of the line includes
                // that char (`y2l` on a 2-char line yanks both chars;
                // #693). An exact landing on the last char keeps the
                // exclusive end, so distinguish via the requested
                // count overshooting the line end.
                if spec.motion == Motion::Right {
                    let le = line_end_char_content(text, cursor);
                    let last = le.saturating_sub(1);
                    if cursor < le && target == last && cursor + spec.repeat_count() > last {
                        end = target + 1;
                    }
                }
                OpRange {
                    start: cursor,
                    end,
                    kind: RangeKind::Charwise,
                }
            } else {
                // Backward exclusive motions stop before the cursor
                // character: db/d0 delete [target, cursor).
                OpRange {
                    start: target,
                    end: cursor,
                    kind: RangeKind::Charwise,
                }
            }
        }
    })
}

/// Computes the range for a doubled operator (`dd` × `count` lines).
pub fn linewise_range(text: &str, cursor: usize, count: usize) -> OpRange {
    // Byte-based (#339): walk newlines from the cursor's line start
    // instead of building the whole line table.
    let cursor_byte = byte_of_char(text, cursor);
    let start_byte = text[..cursor_byte].rfind('\n').map_or(0, |i| i + 1);
    let mut last_byte = start_byte;
    for _ in 1..count {
        match text[last_byte..].find('\n') {
            Some(i) => last_byte += i + 1,
            // Past the last line: stay on it, as the clamped table
            // indexing did.
            None => break,
        }
    }
    let end_byte = text[last_byte..]
        .find('\n')
        .map_or(text.len(), |i| last_byte + i);
    OpRange {
        start: char_of_byte(text, start_byte),
        end: char_of_byte(text, end_byte),
        kind: RangeKind::Linewise,
    }
}

/// Computes the range a text object selects at `cursor`. `count`
/// expands the object outward (more words, outer bracket pairs, …) as
/// in Vim (`d2i(` selects two bracket levels).
pub fn range_for_text_object(
    text: &str,
    cursor: usize,
    spec: TextObjectSpec,
    count: usize,
) -> Option<OpRange> {
    let chars: Vec<char> = text.chars().collect();
    let cursor = clamp_normal_cursor(&chars, cursor);
    let count = count.max(1);
    let (start, end) = match spec.kind {
        TextObjectKind::Word => word_range(&chars, cursor, false, spec.outer, count)?,
        TextObjectKind::BigWord => word_range(&chars, cursor, true, spec.outer, count)?,
        TextObjectKind::Quote(q) => quote_range(&chars, cursor, q, spec.outer, count)?,
        TextObjectKind::Bracket(open) => bracket_range(&chars, cursor, open, spec.outer, count)?,
        TextObjectKind::AnyQuote => any_quote_range(&chars, cursor, spec.outer, count)?,
        TextObjectKind::AnyBracket => any_bracket_range(&chars, cursor, spec.outer, count)?,
        TextObjectKind::Argument => argument_range(&chars, cursor, spec.outer, count)?,
        TextObjectKind::Paragraph => paragraph_range(&chars, cursor, spec.outer, count)?,
        TextObjectKind::Sentence => sentence_range(&chars, cursor, spec.outer, count)?,
        TextObjectKind::Tag => tag_range(&chars, cursor, spec.outer, count)?,
    };
    Some(OpRange {
        start,
        end,
        kind: match spec.kind {
            TextObjectKind::Paragraph => RangeKind::Linewise,
            _ => RangeKind::Charwise,
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Blank,
    Word,
    Punct,
}

fn class_of(c: char, big: bool) -> CharClass {
    if is_blank(c) || c == '\n' {
        CharClass::Blank
    } else if big || is_word_char(c) {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn word_range(
    chars: &[char],
    cursor: usize,
    big: bool,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    if chars.is_empty() {
        return None;
    }
    // A cursor at/past EOF (the virtual trailing line) refers to the
    // last char (Vim's normal-mode cursor never leaves the text).
    let cursor = cursor.min(chars.len() - 1);
    // CRLF (#639): the '\r' of a CRLF pair is a line break for
    // word-object purposes, never a punctuation word of its own.
    // A lone '\r' (not before '\n') stays ordinary content.
    let is_break =
        |i: usize| chars[i] == '\n' || (chars[i] == '\r' && chars.get(i + 1) == Some(&'\n'));
    if is_break(cursor) {
        // On an empty line's break the word object is empty (Vim).
        return Some((cursor, cursor));
    }
    let cls = class_of(chars[cursor], big);
    let mut start = cursor;
    let mut end = cursor + 1;
    // Inner: the maximal run of the cursor's class (blanks stop at EOL).
    while start > 0 && !is_break(start - 1) && class_of(chars[start - 1], big) == cls {
        start -= 1;
    }
    while end < chars.len() && !is_break(end) && class_of(chars[end], big) == cls {
        end += 1;
    }
    if !outer {
        // Each extra count extends the end over one more run (blank
        // or word), never across a line break: d2iw is the word plus
        // its trailing space, d3iw two words (Vim, probed).
        for _ in 1..count.min(100_000) {
            if end >= chars.len() || is_break(end) {
                break;
            }
            let next_cls = class_of(chars[end], big);
            let mut e = end;
            while e < chars.len() && !is_break(e) && class_of(chars[e], big) == next_cls {
                e += 1;
            }
            if e == end {
                break;
            }
            end = e;
        }
        return Some((start, end));
    }
    // Outer: word plus trailing blanks on the line; with none, the
    // leading blanks instead. On blanks: the blank run plus the
    // following word (or the preceding word at end of line).
    // Content end: a CRLF `'\r'` is terminator, never word/blanks.
    let le = line_end_content(chars, end);
    if cls == CharClass::Blank {
        let mut e = end;
        while e < le && class_of(chars[e], big) != CharClass::Blank {
            e += 1;
        }
        if e == end {
            let mut s = start;
            while s > 0 && chars[s - 1] != '\n' && class_of(chars[s - 1], big) != CharClass::Blank {
                s -= 1;
            }
            start = s;
        }
        end = e;
    } else {
        let mut e = end;
        while e < le && is_blank(chars[e]) {
            e += 1;
        }
        if e == end {
            while start > 0 && is_blank(chars[start - 1]) {
                start -= 1;
            }
        }
        end = e;
    }
    // Extra counts extend by word+blank pairs.
    for _ in 1..count.min(100_000) {
        let le = line_end_content(chars, end);
        let mut e = end;
        while e < le && class_of(chars[e], big) != CharClass::Blank {
            e += 1;
        }
        while e < le && is_blank(chars[e]) {
            e += 1;
        }
        if e == end {
            break;
        }
        end = e;
    }
    Some((start, end))
}

/// Positions of `quote` in `chars[ls..le]` that are not
/// backslash-escaped (an odd run of `\` immediately before the quote
/// escapes it, as in a Java string `"a\"b"`), in line order.
pub(crate) fn unescaped_quote_positions(
    chars: &[char],
    ls: usize,
    le: usize,
    quote: char,
) -> Vec<usize> {
    (ls..le)
        .filter(|&i| {
            if chars[i] != quote {
                return false;
            }
            let mut slashes = 0;
            let mut j = i;
            while j > ls && chars[j - 1] == '\\' {
                slashes += 1;
                j -= 1;
            }
            slashes % 2 == 0
        })
        .collect()
}

fn quote_range(
    chars: &[char],
    cursor: usize,
    quote: char,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let ls = line_start(chars, cursor);
    let le = line_end(chars, cursor);
    // Collect quote positions on the line and pair them left to right.
    let positions = unescaped_quote_positions(chars, ls, le, quote);
    if positions.len() < 2 {
        return None;
    }
    let pairs: Vec<(usize, usize)> = positions
        .chunks(2)
        .filter(|pair| pair.len() == 2)
        .map(|pair| (pair[0], pair[1]))
        .collect();
    // The pair containing the cursor, else the next pair to the right.
    let idx = pairs
        .iter()
        .position(|&(a, b)| cursor >= a && cursor <= b)
        .or_else(|| pairs.iter().position(|&(a, _)| a > cursor))?;
    let first = idx.saturating_sub(count.saturating_sub(1)).min(idx);
    let last = idx
        .saturating_add(count.saturating_sub(1))
        .min(pairs.len() - 1);
    let (start, mut end) = if outer {
        (pairs[first].0, pairs[last].1 + 1)
    } else {
        (pairs[first].0 + 1, pairs[last].1)
    };
    if outer {
        // a" includes trailing blanks on the line (Vim, probed).
        while end < le && is_blank(chars[end]) {
            end += 1;
        }
    }
    Some((start, end))
}

fn bracket_pair(open: char) -> (char, char) {
    match open {
        '(' => ('(', ')'),
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        '<' => ('<', '>'),
        _ => ('(', ')'),
    }
}

fn bracket_range(
    chars: &[char],
    cursor: usize,
    open: char,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let (open, close) = bracket_pair(open);
    // Find the enclosing pair (or the pair at the cursor), expanding
    // outward `count` levels.
    let mut from = cursor;
    let mut found = None;
    for _ in 0..count.min(100_000) {
        // Scan backward for an unmatched open, skipping nested pairs.
        // A count beyond the nesting depth clamps to the outermost
        // pair found (as the other text objects do); it must not
        // discard `found` and cancel the operator.
        let Some(lo) = find_bracket_open(chars, from, open, close) else {
            break;
        };
        let Some(hi) = find_bracket_close(chars, lo, open, close) else {
            break;
        };
        found = Some((lo, hi));
        if lo == 0 {
            break;
        }
        // Continue outward from just before this open.
        from = lo - 1;
    }
    let (lo, hi) = found?;
    if outer {
        Some((lo, hi + 1))
    } else {
        Some((lo + 1, hi))
    }
}

/// All matched `(open, close)` pairs of one bracket type in `chars`,
/// using a per-type stack scan (unmatched closers are ignored), like
/// the corpus generator's reference pairing.
pub(crate) fn bracket_pairs_for(chars: &[char], open: char, close: char) -> Vec<(usize, usize)> {
    let mut stack: Vec<usize> = Vec::new();
    let mut pairs = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == open {
            stack.push(i);
        } else if c == close {
            if let Some(o) = stack.pop() {
                pairs.push((o, i));
            }
        }
    }
    pairs
}

/// mini.ai `iq`/`aq` (#98): the nearest quote pair (any of `'`, `"`,
/// `` ` ``) on the cursor's line. A pair *contains* the cursor when
/// `open < cursor <= close`; the smallest containing pair wins. When
/// no pair contains the cursor (it sits between pairs), the nearest
/// following pair wins (mini.ai searches forward first). `count`
/// expands through successively larger containing pairs, or the
/// following pairs when none contains. The outer form is exactly the
/// pair including its quotes — unlike Vim's `a"`, it does not absorb
/// trailing blanks. Returns `None` when the line holds no quote pair
/// at or after the cursor (mini.ai then does nothing).
fn any_quote_range(
    chars: &[char],
    cursor: usize,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let ls = line_start(chars, cursor);
    let le = line_end(chars, cursor);
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for q in ['"', '\'', '`'] {
        let positions = unescaped_quote_positions(chars, ls, le, q);
        for pair in positions.chunks(2) {
            if pair.len() == 2 {
                pairs.push((pair[0], pair[1]));
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    let mut containing: Vec<(usize, usize)> = pairs
        .iter()
        .copied()
        .filter(|&(o, c)| o < cursor && cursor <= c)
        .collect();
    let (o, c) = if !containing.is_empty() {
        containing.sort_by_key(|&(o, c)| (c - o, o));
        containing[(count.max(1) - 1).min(containing.len() - 1)]
    } else {
        let mut forward: Vec<(usize, usize)> = pairs
            .iter()
            .copied()
            .filter(|&(o, _)| o >= cursor)
            .collect();
        if forward.is_empty() {
            return None;
        }
        forward.sort_by_key(|&(o, c)| (o, c));
        forward[(count.max(1) - 1).min(forward.len() - 1)]
    };
    Some(if outer { (o, c + 1) } else { (o + 1, c) })
}

/// mini.ai `ib`/`ab` (#98): the innermost bracket pair of any bracket
/// type (`()`, `[]`, `{}` — angle brackets excluded) containing the
/// cursor, matched with per-type stack scans over the whole buffer.
/// `count` expands to successively outer pairs. Returns `None` when
/// no pair contains the cursor (mini.ai then does nothing).
fn any_bracket_range(
    chars: &[char],
    cursor: usize,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let mut containing: Vec<(usize, usize)> = Vec::new();
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        for pair in bracket_pairs_for(chars, open, close) {
            if pair.0 <= cursor && cursor <= pair.1 {
                containing.push(pair);
            }
        }
    }
    if containing.is_empty() {
        return None;
    }
    containing.sort_by_key(|&(o, c)| (c - o, o));
    let (o, c) = containing[(count.max(1) - 1).min(containing.len() - 1)];
    Some(if outer { (o, c + 1) } else { (o + 1, c) })
}

fn find_bracket_open(chars: &[char], cursor: usize, open: char, close: char) -> Option<usize> {
    if cursor >= chars.len() {
        return None;
    }
    // If the cursor is on a closing bracket, its pair ends there.
    if chars[cursor] == close {
        if let Some(lo) = match_pair_backward(chars, cursor, open, close) {
            return Some(lo);
        }
    }
    let mut depth = 0usize;
    let mut i = cursor;
    loop {
        let c = chars[i];
        if c == close {
            depth += 1;
        } else if c == open {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn find_bracket_close(chars: &[char], open_pos: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, &c) in chars[open_pos..].iter().enumerate() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(open_pos + offset);
            }
        }
    }
    None
}

fn match_pair_backward(chars: &[char], close_pos: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = close_pos;
    loop {
        let c = chars[i];
        if c == close {
            depth += 1;
        } else if c == open {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn argument_range(
    chars: &[char],
    cursor: usize,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    // Container: innermost bracket pair holding the cursor, else the
    // cursor's line.
    let (content_start, content_end) = {
        let mut containing: Vec<(usize, usize)> = Vec::new();
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')] {
            containing.extend(bracket_pairs_for(chars, open, close));
        }
        containing.retain(|&(lo, hi)| cursor >= lo && cursor <= hi);
        containing.sort_by_key(|&(lo, hi)| hi - lo);
        match containing.first() {
            Some(&(lo, hi)) => (lo + 1, hi),
            // Outside every pair there is no argument (plugin does nothing).
            None => return None,
        }
    };
    // Top-level commas inside the container (quote- and nest-aware).
    let mut commas: Vec<usize> = Vec::new();
    let mut depth = 0i64;
    let mut quote: Option<char> = None;
    let mut i = content_start;
    while i < content_end {
        let c = chars[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else {
            match c {
                '"' | '\'' | '`' => quote = Some(c),
                '(' | '[' | '{' | '<' => depth += 1,
                ')' | ']' | '}' | '>' => depth -= 1,
                ',' if depth == 0 => commas.push(i),
                _ => {}
            }
        }
        i += 1;
    }
    // Raw segment bounds between commas.
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut start = content_start;
    for &comma in &commas {
        raw.push((start, comma));
        start = comma + 1;
    }
    raw.push((start, content_end));
    if raw.is_empty() {
        return None;
    }
    let mut idx = raw.len() - 1;
    for (k, &(_, end)) in raw.iter().enumerate() {
        if cursor < commas.get(k).copied().unwrap_or(end) || k == raw.len() - 1 {
            idx = k;
            break;
        }
        if cursor <= end {
            idx = k;
            break;
        }
    }
    if cursor >= content_start && cursor < content_end {
        // The loop above already settled on the segment at/after the
        // cursor; a cursor exactly on a comma moves to the next arg.
        if let Some(k) = commas.iter().position(|&c| c == cursor) {
            // A cursor on a comma selects the preceding argument
            // (corpus/plugin rule).
            idx = k;
        }
    }
    let last_idx = idx.saturating_add(count.max(1) - 1).min(raw.len() - 1);
    let trim = |mut s: usize, mut e: usize| {
        while s < e && matches!(chars[s], ' ' | '\t' | '\n' | '\r') {
            s += 1;
        }
        while e > s && matches!(chars[e - 1], ' ' | '\t' | '\n' | '\r') {
            e -= 1;
        }
        (s, e)
    };
    let (inner_start, inner_end) = trim(raw[idx].0, raw[last_idx].1);
    if !outer {
        return Some((inner_start, inner_end));
    }
    if let Some(&comma) = commas.get(last_idx) {
        let mut end = comma + 1;
        while end < content_end && matches!(chars[end], ' ' | '\t') {
            end += 1;
        }
        return Some((inner_start, end));
    }
    if idx > 0 {
        // Start after the preceding comma: the outer form of the last
        // argument keeps that comma (plugin rule pinned by the corpus).
        let comma = commas[idx - 1];
        return Some((comma + 1, inner_end));
    }
    Some((inner_start, inner_end))
}

fn paragraph_range(
    chars: &[char],
    cursor: usize,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let ranges = line_ranges(chars);
    let cur = line_of(chars, cursor).min(ranges.len() - 1);
    let is_blank_line = |li: usize| {
        let (s, e) = ranges[li];
        chars[s..e].iter().all(|&c| is_blank(c))
    };
    if is_blank_line(cur) {
        // On a blank line, ip is that line; ap adds neighbouring blanks.
        if !outer {
            return Some((ranges[cur].0, ranges[cur].1));
        }
        let mut first = cur;
        let mut last = cur;
        while first > 0 && is_blank_line(first - 1) {
            first -= 1;
        }
        while last + 1 < ranges.len() && is_blank_line(last + 1) {
            last += 1;
        }
        return Some((ranges[first].0, ranges[last].1));
    }
    let mut first = cur;
    let mut last = cur;
    while first > 0 && !is_blank_line(first - 1) {
        first -= 1;
    }
    while last + 1 < ranges.len() && !is_blank_line(last + 1) {
        last += 1;
    }
    // Extra counts span the intervening blank lines to the next
    // paragraph.
    for _ in 1..count.min(100_000) {
        let mut next_first = last + 1;
        while next_first < ranges.len() && is_blank_line(next_first) {
            next_first += 1;
        }
        if next_first >= ranges.len() {
            break;
        }
        let mut l = next_first;
        while l + 1 < ranges.len() && !is_blank_line(l + 1) {
            l += 1;
        }
        last = l;
    }
    if outer {
        // ap includes the blank lines following the paragraph; when
        // the paragraph reaches EOF (no following blanks), Vim takes
        // the preceding blank lines instead (probed).
        let mut end_line = last;
        while end_line + 1 < ranges.len() && is_blank_line(end_line + 1) {
            end_line += 1;
        }
        let mut first_line = first;
        if end_line == last {
            while first_line > 0 && is_blank_line(first_line - 1) {
                first_line -= 1;
            }
        }
        return Some((ranges[first_line].0, ranges[end_line].1));
    }
    Some((ranges[first].0, ranges[last].1))
}

/// One lexical tag token found by [`scan_tags`].
struct TagToken {
    /// Char offset of `<`.
    start: usize,
    /// Char offset just past `>`.
    end: usize,
    /// Tag name (also on closing tokens).
    name: String,
    /// Open, close, or self-closing (`<br/>`).
    kind: TagTokenKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagTokenKind {
    Open,
    Close,
    SelfClose,
}

/// Scans `<name ...>` / `</name>` / `<name/>` tokens lexically:
/// a `<` must be followed by an ASCII letter or `_` (or `/` then
/// one) to start a tag, attributes are skipped to the closing
/// `>` with quoted values honoured (`>` inside quotes does not
/// end the tag), HTML comments are skipped whole, and a `/`
/// just before `>` (modulo blanks) marks a self-closing tag.
fn scan_tags(chars: &[char]) -> Vec<TagToken> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        // `<!-- ... -->` comments are never tags.
        if chars[i..].starts_with(&['<', '!', '-', '-']) {
            let mut j = i + 4;
            while j + 2 < chars.len() && !chars[j..].starts_with(&['-', '-', '>']) {
                j += 1;
            }
            i = (j + 3).min(chars.len());
            continue;
        }
        let mut j = i + 1;
        let closing = j < chars.len() && chars[j] == '/';
        if closing {
            j += 1;
        }
        if j >= chars.len() || !(chars[j].is_ascii_alphabetic() || chars[j] == '_') {
            i += 1;
            continue;
        }
        let name_start = j;
        while j < chars.len()
            && (chars[j].is_ascii_alphanumeric() || matches!(chars[j], '_' | '-' | ':' | '.'))
        {
            j += 1;
        }
        let name: String = chars[name_start..j].iter().collect();
        // Find the closing `>`, honouring quoted attribute values.
        let mut quote: Option<char> = None;
        let mut k = j;
        while k < chars.len() {
            let c = chars[k];
            match quote {
                Some(q) => {
                    if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '"' | '\'' => quote = Some(c),
                    '>' => break,
                    _ => {}
                },
            }
            k += 1;
        }
        if k >= chars.len() {
            break; // unterminated `<` — no more tags
        }
        let kind = if closing {
            TagTokenKind::Close
        } else {
            // Self-closing when the last non-blank before `>` is `/`.
            let mut m = k;
            while m > name_start && matches!(chars[m - 1], ' ' | '\t') {
                m -= 1;
            }
            if m > name_start && chars[m - 1] == '/' {
                TagTokenKind::SelfClose
            } else {
                TagTokenKind::Open
            }
        };
        tokens.push(TagToken {
            start: i,
            end: k + 1,
            name,
            kind,
        });
        i = k + 1;
    }
    tokens
}

/// `it`/`at` range (#524): pair open/close tokens of the same name
/// with a stack (self-closing tags never pair; a close token pairs
/// with the nearest unmatched open of the same name, discarding
/// anything opened above it), take the pairs enclosing the cursor
/// innermost-first, and expand by `count`. The cursor anywhere in
/// the open or close tag itself counts as inside the pair.
fn tag_range(chars: &[char], cursor: usize, outer: bool, count: usize) -> Option<(usize, usize)> {
    let tokens = scan_tags(chars);
    let mut stack: Vec<usize> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (ti, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TagTokenKind::Open => stack.push(ti),
            TagTokenKind::SelfClose => {}
            TagTokenKind::Close => {
                if let Some(pos) = stack.iter().rposition(|&oi| tokens[oi].name == tok.name) {
                    let oi = stack[pos];
                    stack.truncate(pos);
                    pairs.push((oi, ti));
                }
            }
        }
    }
    let mut enclosing: Vec<(usize, usize)> = pairs
        .into_iter()
        .filter(|&(oi, ci)| tokens[oi].start <= cursor && cursor < tokens[ci].end)
        .collect();
    if enclosing.is_empty() {
        return None;
    }
    enclosing.sort_by_key(|&(oi, ci)| tokens[ci].end - tokens[oi].start);
    let idx = (count - 1).min(enclosing.len() - 1);
    let (oi, ci) = enclosing[idx];
    Some(if outer {
        (tokens[oi].start, tokens[ci].end)
    } else {
        (tokens[oi].end, tokens[ci].start)
    })
}

/// Sentence spans: (start at first non-blank after the previous
/// terminator, end just past the terminator `.`/`!`/`?`).
fn sentence_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    while start < chars.len() && matches!(chars[start], ' ' | '\t' | '\n') {
        start += 1;
    }
    let mut i = start;
    while i < chars.len() {
        if matches!(chars[i], '.' | '!' | '?')
            && (i + 1 >= chars.len() || matches!(chars[i + 1], ' ' | '\t' | '\n'))
        {
            let term_end = i + 1;
            spans.push((start, term_end));
            let mut next = term_end;
            while next < chars.len() && matches!(chars[next], ' ' | '\t' | '\n') {
                next += 1;
            }
            start = next;
            i = next;
        } else {
            i += 1;
        }
    }
    spans
}

fn sentence_range(
    chars: &[char],
    cursor: usize,
    outer: bool,
    count: usize,
) -> Option<(usize, usize)> {
    let sentences = sentence_spans(chars);
    if sentences.is_empty() {
        return None;
    }
    let mut idx = sentences
        .iter()
        .position(|&(_, end)| cursor < end)
        .unwrap_or(sentences.len() - 1);
    if count > 1 {
        idx = idx.saturating_add(count - 1).min(sentences.len() - 1);
    }
    let (start, term_end) = sentences[idx];
    let span_end = if idx + 1 < sentences.len() {
        sentences[idx + 1].0
    } else {
        let mut e = term_end;
        while e < chars.len() && matches!(chars[e], ' ' | '\t') {
            e += 1;
        }
        e
    };
    Some((start, if outer { span_end } else { term_end }))
}

/// The result of applying an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpOutcome {
    /// The new buffer text.
    pub text: String,
    /// The new cursor (char offset).
    pub cursor: usize,
    /// Register payload for delete/change/yank; `None` for indent/case.
    pub content: Option<RegisterContent>,
    /// Whether Vim enters Insert mode next (`c` operators).
    pub enter_insert: bool,
    /// Whether the text changed.
    pub changed: bool,
}

/// The result of applying an operator in place (see
/// [`apply_operator_in_place`]): everything about [`OpOutcome`] except
/// the text, which the caller already holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpApply {
    /// The new cursor (char offset).
    pub cursor: usize,
    /// Register payload for delete/change/yank; `None` for indent/case.
    pub content: Option<RegisterContent>,
    /// Whether Vim enters Insert mode next (`c` operators).
    pub enter_insert: bool,
    /// Whether the text changed.
    pub changed: bool,
}

/// Applies `op` over `range` in `text`, mutating it in place by
/// splicing byte ranges (#339): one `String` clone in
/// [`apply_operator`], then `drain`/`replace_range` memmoves — never a
/// whole-document `Vec<char>` decode/encode round-trip. `cursor` is a
/// char offset on entry and on return, like the char-offset API
/// everywhere in this crate; conversions go through
/// [`byte_of_char`] (ASCII fast path).
pub(crate) fn apply_operator_in_place(
    text: &mut String,
    cursor: usize,
    op: Operator,
    range: OpRange,
    shiftwidth: usize,
) -> OpApply {
    let len_chars = char_len(text);
    let cursor = clamp_normal_cursor_str(text, cursor);
    // A reversed or out-of-bounds range (see [`OpRange::normalized`])
    // operates on its ordered, clamped bounds instead of slicing
    // backwards through the helpers below.
    let range = range.normalized();
    let range = OpRange {
        start: range.start.min(len_chars),
        end: range.end.min(len_chars),
        kind: range.kind,
    };
    match op {
        Operator::Yank => OpApply {
            // Vim puts the cursor on the first yanked char — even when
            // the range starts ahead of it (`yi"` with the cursor on
            // the opening quote lands on the first inner char) — but a
            // linewise yank (`yy`, `yj`, …) leaves the cursor where it
            // is. Text-object yanks override the linewise case to the
            // object start (see `apply_operator_text_object`).
            cursor: if range.kind == RangeKind::Linewise {
                cursor
            } else {
                range.start
            },
            content: Some(range.content_str(text)),
            enter_insert: false,
            changed: false,
        },
        Operator::Delete | Operator::Change => {
            let content = Some(range.content_str(text));
            // A linewise change (`cc`, `V`+`c`, `cip`) replaces the lines
            // with a single empty line to type into; a linewise delete
            // removes them outright.
            let new_cursor = if op == Operator::Change && range.kind == RangeKind::Linewise {
                change_linewise_str(text, range)
            } else if range.kind == RangeKind::Linewise {
                delete_linewise_str(text, range)
            } else {
                let bs = byte_of_char(text, range.start);
                let be = byte_of_char(text, range.end);
                text.drain(bs..be);
                // A charwise change enters Insert at the deletion point,
                // which may be one past the last char (EOF) — Normal-mode
                // clamping to the last char would offset typing by one.
                if op == Operator::Change {
                    range.start.min(char_len(text))
                } else {
                    clamp_normal_cursor_str(text, range.start)
                }
            };
            OpApply {
                cursor: new_cursor,
                content,
                enter_insert: op == Operator::Change,
                changed: true,
            }
        }
        Operator::IndentRight | Operator::IndentLeft => {
            let (first, last) = range.lines_str(text);
            let changed = shift_lines_str(text, first, last, op, shiftwidth);
            let line = line_range_by_index_char(text, line_of_char(text, cursor));
            let new_cursor = first_nonblank_char(text, line);
            OpApply {
                cursor: new_cursor,
                content: None,
                enter_insert: false,
                changed,
            }
        }
        Operator::Format | Operator::Equal => {
            // No engine-side change (#529, #631): `gq` and `=` alike
            // emit `lsp.format` at the state layer for the
            // shell/IDEA to reformat. The cursor still parks like
            // the case operators (range start charwise, first
            // non-blank when linewise).
            let format_cursor = if range.kind == RangeKind::Linewise {
                let (first, _) = range.lines_str(text);
                first_nonblank_char(text, line_range_by_index_char(text, first))
            } else {
                range.start
            };
            OpApply {
                cursor: format_cursor,
                content: None,
                enter_insert: false,
                changed: false,
            }
        }
        Operator::Lowercase | Operator::Uppercase | Operator::ToggleCase => {
            let bs = byte_of_char(text, range.start);
            let be = byte_of_char(text, range.end);
            let (mapped, changed) = {
                let src = &text[bs..be];
                let mut mapped = String::with_capacity(src.len());
                let mut changed = false;
                for c in src.chars() {
                    // Case mapping takes the first char of the mapped
                    // char, exactly as the `Vec<char>` version did.
                    let m = match op {
                        Operator::Lowercase => c.to_lowercase().next().unwrap_or(c),
                        Operator::Uppercase => c.to_uppercase().next().unwrap_or(c),
                        _ => {
                            if c.is_lowercase() {
                                c.to_uppercase().next().unwrap_or(c)
                            } else if c.is_uppercase() {
                                c.to_lowercase().next().unwrap_or(c)
                            } else {
                                c
                            }
                        }
                    };
                    if m != c {
                        changed = true;
                    }
                    mapped.push(m);
                }
                (mapped, changed)
            };
            text.replace_range(bs..be, &mapped);
            // Vim lands on the first operated char: the range start
            // charwise (even ahead of the cursor, `gUi"` on the quote),
            // the first non-blank of the first line when linewise
            // (`gUU` on an indented line).
            let case_cursor = if range.kind == RangeKind::Linewise {
                let (first, _) = range.lines_str(text);
                first_nonblank_char(text, line_range_by_index_char(text, first))
            } else {
                range.start
            };
            OpApply {
                cursor: case_cursor,
                content: None,
                enter_insert: false,
                changed,
            }
        }
    }
}

/// Applies `op` over `range` in `text`. `shiftwidth` is the indent step
/// for `>`/`<`. Linewise deletes remove whole lines including one
/// trailing newline per line (see module docs).
pub fn apply_operator(
    text: &str,
    cursor: usize,
    op: Operator,
    range: OpRange,
    shiftwidth: usize,
) -> OpOutcome {
    let mut owned = text.to_string();
    let out = apply_operator_in_place(&mut owned, cursor, op, range, shiftwidth);
    OpOutcome {
        text: owned,
        cursor: out.cursor,
        content: out.content,
        enter_insert: out.enter_insert,
        changed: out.changed,
    }
}

/// Deletes `range` from `chars`, returning the new cursor. Linewise
/// ranges delete whole lines; if the deletion reaches EOF and a
/// preceding newline would be left dangling at the new EOF, it goes too
/// (so `dd` on the last line of `"a\nb"` yields `"a"`, as Vim's buffer
/// does). `cc`-style linewise changes keep one empty line via the
/// caller's insert entry — handled by [`apply_operator`] returning the
/// line start; a change of whole lines leaves that empty line because
/// the deleted range's trailing newline is retained by the fixup below
/// when the range is not at EOF... to keep it simple and predictable:
/// linewise changes collapse to a single empty line explicitly.
fn delete_linewise_str(text: &mut String, range: OpRange) -> usize {
    let len_chars = char_len(text);
    // The line table search this replaces found the first line whose
    // start equals `range.start` (defaulting to line 0): line starts
    // are offset 0 and the offsets just past each `'\n'`.
    let first_line = if range.start == 0 || char_at(text, range.start - 1) == Some('\n') {
        line_of_char(text, range.start)
    } else {
        0
    };
    let del_end = if range.end < len_chars && char_at(text, range.end) == Some('\n') {
        range.end + 1
    } else {
        range.end.min(len_chars)
    };
    let reaches_eof = del_end >= len_chars;
    let bs = byte_of_char(text, range.start);
    let be = byte_of_char(text, del_end);
    text.drain(bs..be);
    if reaches_eof
        && range.start > 0
        && char_at(text, range.start - 1) == Some('\n')
        && !text.is_empty()
    {
        // `dd` on the last line: drop the now-dangling break so the
        // previous line is the last line, unless everything was deleted.
        // A CRLF break drops as a pair (#639, from #766) — dropping
        // only `'\n'` would strand a `'\r'` at EOF. `'\n'` is one byte
        // and `range.start - 1` is its char offset.
        let at = byte_of_char(text, range.start - 1);
        let from = if at > 0 && text.as_bytes()[at - 1] == b'\r' {
            at - 1
        } else {
            at
        };
        text.drain(from..at + 1);
    }
    if text.is_empty() {
        return 0;
    }
    first_nonblank_char(text, line_range_by_index_char(text, first_line))
}

/// String form of [`change_linewise`] (#339): the same linewise-change
/// replacement spliced into `text` by byte range, returning the
/// insert-point cursor (char offset, after the retained indent).
pub(crate) fn change_linewise_str(text: &mut String, range: OpRange) -> usize {
    let range = range.normalized();
    let len_chars = char_len(text);
    let range = OpRange {
        start: range.start.min(len_chars),
        end: range.end.min(len_chars),
        kind: range.kind,
    };
    let had_trailing_newline = range.end < len_chars && char_at(text, range.end) == Some('\n');
    // The deleted lines' break was CRLF when the char before its
    // '\n' is '\r' (#639, from #766): the retained empty line keeps
    // the same terminator instead of converting the file to LF.
    let had_crlf =
        had_trailing_newline && range.end > 0 && char_at(text, range.end - 1) == Some('\r');
    let del_end = if had_trailing_newline {
        range.end + 1
    } else {
        range.end
    };
    let start = range.start;
    // Vim's linewise change keeps the first deleted line's indent on
    // the replacement line (`cc` on an indented line starts Insert
    // after that indent; probed against Vim 9.1 with autoindent).
    // Blanks are ASCII, so byte and char counts coincide here.
    let bs = byte_of_char(text, start);
    let range_end_byte = byte_of_char(text, range.end);
    let del_end_byte = byte_of_char(text, del_end);
    let indent_len = {
        let bytes = &text.as_bytes()[bs..range_end_byte];
        let mut n = 0usize;
        while n < bytes.len() && matches!(bytes[n], b' ' | b'\t') {
            n += 1;
        }
        n
    };
    let indent = text[bs..bs + indent_len].to_string();
    text.drain(bs..del_end_byte);
    // Vim's linewise change replaces the lines with ONE empty line to
    // type into. When the deleted lines carried their trailing
    // newline with them, put one newline back so the empty line
    // exists; at EOF the preceding newline (or empty buffer) already
    // provides it.
    if had_trailing_newline {
        text.insert_str(bs, if had_crlf { "\r\n" } else { "\n" });
    }
    text.insert_str(bs, &indent);
    // Insert point: after the retained indent (may be EOF).
    (start + indent_len).min(char_len(text))
}

/// Linewise change helper: replaces whole lines with one empty line
/// carrying the first deleted line's indent.
/// Used by the state layer for `cc`/`c` on a linewise range; exposed
/// because [`apply_operator`] with `Change` + linewise range deletes
/// the lines entirely, so the state calls this instead when it wants
/// Vim's `cc` empty-line behaviour. (Kept here so the rule lives next
/// to the other linewise rules.)
pub fn change_linewise(chars: &mut Vec<char>, range: OpRange) -> usize {
    let range = range.normalized();
    let range = OpRange {
        start: range.start.min(chars.len()),
        end: range.end.min(chars.len()),
        kind: range.kind,
    };
    let had_trailing_newline = range.end < chars.len() && chars[range.end] == '\n';
    let had_crlf = had_trailing_newline && range.end > 0 && chars[range.end - 1] == '\r';
    let del_end = if had_trailing_newline {
        range.end + 1
    } else {
        range.end.min(chars.len())
    };
    let start = range.start;
    // Vim's linewise change keeps the first deleted line's indent on
    // the replacement line (`cc` on an indented line starts Insert
    // after that indent; probed against Vim 9.1 with autoindent).
    let mut indent_end = start;
    while indent_end < range.end.min(chars.len()) && is_blank(chars[indent_end]) {
        indent_end += 1;
    }
    let indent: Vec<char> = chars[start..indent_end].to_vec();
    splice(chars, start..del_end, &[]);
    // Vim's linewise change replaces the lines with ONE empty line to
    // type into. When the deleted lines carried their trailing
    // newline with them, put one newline back so the empty line
    // exists; at EOF the preceding newline (or empty buffer) already
    // provides it.
    if had_trailing_newline {
        if had_crlf {
            chars.insert(start, '\r');
        }
        chars.insert(start + usize::from(had_crlf), '\n');
    }
    splice(chars, start..start, &indent);
    // Insert point: after the retained indent (may be EOF).
    (start + indent.len()).min(chars.len())
}

fn shift_lines_str(
    text: &mut String,
    first: usize,
    last: usize,
    op: Operator,
    shiftwidth: usize,
) -> bool {
    let sw = shiftwidth.max(1);
    let mut changed = false;
    // Work bottom-up so earlier splices don't move later line offsets.
    // Each line is located by scanning newline bytes to its index
    // instead of rebuilding the whole line table per line (#339);
    // the index clamps to the last line, matching the old
    // `li >= ranges.len()` skip for in-range indices.
    for li in (first..=last).rev() {
        let (ls, le) = line_range_by_index_char(text, li);
        match op {
            Operator::IndentRight => {
                if ls == le {
                    continue; // empty lines stay empty, as with indent programs
                }
                let at = byte_of_char(text, ls);
                let indent = " ".repeat(sw);
                text.insert_str(at, &indent);
                changed = true;
            }
            Operator::IndentLeft => {
                let mut cols = 0usize;
                let mut remove_end = ls;
                while remove_end < le && cols < sw {
                    match char_at(text, remove_end) {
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
                if remove_end > ls {
                    let bs = byte_of_char(text, ls);
                    let be = byte_of_char(text, remove_end);
                    text.drain(bs..be);
                    changed = true;
                }
            }
            // `=` never reaches here: it is a format no-op in
            // `apply_operator_in_place` (#631), like `gq`.
            _ => {}
        }
    }
    changed
}

/// Convenience: range from a motion, then apply. Returns `None` when
/// the motion fails.
pub fn apply_operator_motion(
    text: &str,
    cursor: usize,
    op: Operator,
    spec: MotionSpec,
    ctx: &mut MotionContext,
    shiftwidth: usize,
) -> Option<OpOutcome> {
    let range = range_for_motion(text, cursor, spec, ctx)?;
    Some(apply_operator(text, cursor, op, range, shiftwidth))
}

/// Convenience: range from a text object, then apply.
pub fn apply_operator_text_object(
    text: &str,
    cursor: usize,
    op: Operator,
    spec: TextObjectSpec,
    count: usize,
    shiftwidth: usize,
) -> Option<OpOutcome> {
    let range = range_for_text_object(text, cursor, spec, count)?;
    if op == Operator::Change && range.kind == RangeKind::Linewise {
        // `cip` changes the paragraph text but stays linewise-aware:
        // Vim replaces the lines with one empty line.
        let content = range.content_str(text);
        let mut owned = text.to_string();
        let cur = change_linewise_str(&mut owned, range);
        return Some(OpOutcome {
            text: owned,
            cursor: cur,
            content: Some(content),
            enter_insert: true,
            changed: true,
        });
    }
    let mut out = apply_operator(text, cursor, op, range, shiftwidth);
    if op == Operator::Yank && range.kind == RangeKind::Linewise {
        // A paragraph text-object yank lands on the object's first
        // line start, unlike a linewise motion yank (`yy`/`yj`), which
        // leaves the cursor put (probed against Vim 9.1: `yip`/`yap`
        // move, `yy`/`yj`/`yk`/`yG` do not).
        out.cursor = range.start;
    }
    Some(out)
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    use std::num::NonZeroUsize;

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn expand_range_over_folds_covers_touched_closed_folds() {
        // Closed fold header line 0 hides line 1; "tail" on line 2.
        let text = "HEADER\nhidden\ntail";
        let hidden = [1usize..2];
        // A charwise range on the header expands linewise over the fold.
        let range = OpRange {
            start: 0,
            end: 1,
            kind: RangeKind::Charwise,
        };
        let expanded = expand_range_over_folds(text, range, &hidden);
        assert_eq!(expanded.kind, RangeKind::Linewise);
        assert_eq!(expanded.start, 0);
        assert_eq!(expanded.end, "HEADER\nhidden".len());
        // Empty hidden_lines leaves the range untouched.
        assert_eq!(expand_range_over_folds(text, range, &[]), range);
        // A charwise range on a visible line away from the fold stays
        // charwise.
        let tail = OpRange {
            start: "HEADER\nhidden\n".len(),
            end: "HEADER\nhidden\nt".len(),
            kind: RangeKind::Charwise,
        };
        assert_eq!(expand_range_over_folds(text, tail, &hidden), tail);
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn motion_range_expands_over_folds_and_empty_matches_plain() {
        let text = "HEADER\nhidden\ntail";
        let hidden = [1usize..2];
        let spec = crate::motion::parse_motion("l").unwrap();
        let mut ctx = MotionContext {
            hidden_lines: hidden.to_vec(),
            ..MotionContext::default()
        };
        let range = range_for_motion(text, 0, spec, &mut ctx).unwrap();
        assert_eq!(range.kind, RangeKind::Linewise);
        let out = apply_operator_motion(
            text,
            0,
            Operator::Delete,
            spec,
            &mut MotionContext {
                hidden_lines: hidden.to_vec(),
                ..MotionContext::default()
            },
            4,
        )
        .unwrap();
        assert_eq!(out.text, "tail");
        // Empty hidden_lines equals the plain motion path.
        let mut plain = MotionContext::default();
        let mut empty = MotionContext {
            hidden_lines: Vec::new(),
            ..MotionContext::default()
        };
        let spec2 = MotionSpec::new(Motion::Down, NonZeroUsize::new(1));
        assert_eq!(
            range_for_motion(text, 0, spec2, &mut plain),
            range_for_motion(text, 0, spec2, &mut empty)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::parse_motion;
    use crate::register::RegisterKind;

    fn ctx() -> MotionContext {
        MotionContext::default()
    }

    #[test]
    fn word_range_clamps_cursor_at_eof() {
        // Regression (vim_state fuzz): cursor == len (EOF) indexed
        // chars[cursor] out of bounds.
        let chars = to_chars("abcd");
        assert_eq!(word_range(&chars, 4, false, false, 1), Some((0, 4)));
        assert_eq!(
            word_range(&chars, usize::MAX, false, false, 1),
            Some((0, 4))
        );
        assert_eq!(word_range(&[], 0, false, false, 1), None);
    }

    #[test]
    fn dw_deletes_word_and_space() {
        let out = apply_operator_motion(
            "hello world",
            0,
            Operator::Delete,
            parse_motion("w").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(out.text, "world");
        assert_eq!(out.content.unwrap().text, "hello ");
    }

    #[test]
    fn dw_at_last_word_stops_at_eol() {
        let out = apply_operator_motion(
            "hello world\nnext",
            6,
            Operator::Delete,
            parse_motion("w").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(out.text, "hello \nnext");
        // Cursor rests on the last char of the line, not on the break.
        assert_eq!(out.cursor, 5);
    }

    #[test]
    fn right_motion_clamped_at_line_end_includes_last_char() {
        // #693 (probed against Vim 9.1): `l` cannot move past the
        // last char, but operators still cover it.
        let yank_last = apply_operator_motion(
            "ab",
            1,
            Operator::Yank,
            parse_motion("l").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(yank_last.content.unwrap().text, "b");

        let del_last = apply_operator_motion(
            "ab",
            1,
            Operator::Delete,
            parse_motion("l").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(del_last.text, "a");
        assert_eq!(del_last.content.unwrap().text, "b");

        // A counted `l` that clamps at the last char includes it.
        let yank2 = apply_operator_motion(
            "ab",
            0,
            Operator::Yank,
            parse_motion("2l").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(yank2.content.unwrap().text, "ab");

        // An exact landing on the last char stays exclusive.
        let del2 = apply_operator_motion(
            "abx",
            0,
            Operator::Delete,
            parse_motion("2l").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(del2.text, "x");

        // Mid-line `l` is unchanged, and an empty line still fails.
        let yank_mid = apply_operator_motion(
            "ab",
            0,
            Operator::Yank,
            parse_motion("l").unwrap(),
            &mut ctx(),
            4,
        )
        .unwrap();
        assert_eq!(yank_mid.content.unwrap().text, "a");
        assert!(apply_operator_motion(
            "a\n\nb",
            2,
            Operator::Delete,
            parse_motion("l").unwrap(),
            &mut ctx(),
            4,
        )
        .is_none());
    }

    #[test]
    fn counted_motion_for_operator() {
        // A counted motion (`d2w` at the state layer; the motion count
        // arrives already multiplied there) deletes two words here.
        // Operator-count x motion-count multiplication is pinned by
        // replay tests in the state layer.
        let mut c = ctx();
        let out = apply_operator_motion(
            "a b c d e f",
            0,
            Operator::Delete,
            parse_motion("4w").unwrap(),
            &mut c,
            4,
        );
        assert_eq!(out.unwrap().text, "e f");
    }

    #[test]
    fn dd_and_linewise_motion() {
        let range = linewise_range("one\ntwo\nthree", 0, 2);
        let out = apply_operator("one\ntwo\nthree", 0, Operator::Delete, range, 4);
        assert_eq!(out.text, "three");
        assert_eq!(out.content.as_ref().unwrap().kind, RegisterKind::Linewise);
        assert_eq!(out.content.unwrap().text, "one\ntwo");
        let mut c = ctx();
        let out = apply_operator_motion(
            "one\ntwo\nthree",
            4,
            Operator::Delete,
            parse_motion("j").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "one");
    }

    #[test]
    fn dd_last_line_drops_dangling_newline() {
        let out = apply_operator("a\nb", 2, Operator::Delete, linewise_range("a\nb", 2, 1), 4);
        assert_eq!(out.text, "a");
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn inclusive_end_and_find() {
        let mut c = ctx();
        let out = apply_operator_motion(
            "hello world",
            0,
            Operator::Delete,
            parse_motion("e").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, " world");
        assert!(
            parse_motion("f").is_none(),
            "'f' alone is not a complete motion"
        );
        let mut c = ctx();
        let out = apply_operator_motion(
            "hello world",
            0,
            Operator::Delete,
            parse_motion("fo").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, " world");
    }

    #[test]
    fn text_objects_word() {
        let out = apply_operator_text_object(
            "hello world",
            1,
            Operator::Delete,
            TextObjectSpec {
                kind: TextObjectKind::Word,
                outer: false,
            },
            1,
            4,
        )
        .unwrap();
        assert_eq!(out.text, " world");
        let out = apply_operator_text_object(
            "hello world",
            1,
            Operator::Delete,
            TextObjectSpec {
                kind: TextObjectKind::Word,
                outer: true,
            },
            1,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "world");
        let out = apply_operator_text_object(
            "hello world",
            1,
            Operator::Delete,
            TextObjectSpec {
                kind: TextObjectKind::BigWord,
                outer: true,
            },
            1,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "world");
    }

    #[test]
    fn text_objects_quote_and_bracket() {
        let spec = TextObjectSpec {
            kind: TextObjectKind::Quote('"'),
            outer: false,
        };
        let out =
            apply_operator_text_object("say \"hi there\" ok", 6, Operator::Delete, spec, 1, 4)
                .unwrap();
        assert_eq!(out.text, "say \"\" ok");
        let inner = TextObjectSpec {
            kind: TextObjectKind::Bracket('('),
            outer: false,
        };
        let out =
            apply_operator_text_object("f(a, b) g", 3, Operator::Delete, inner, 1, 4).unwrap();
        assert_eq!(out.text, "f() g");
        let outer = TextObjectSpec {
            kind: TextObjectKind::Bracket('('),
            outer: true,
        };
        let out =
            apply_operator_text_object("f(a, b) g", 3, Operator::Delete, outer, 1, 4).unwrap();
        assert_eq!(out.text, "f g");
        // Nested: cursor in inner pair counts outward with count 2.
        let out = apply_operator_text_object("f(g(a))", 4, Operator::Delete, inner, 2, 4).unwrap();
        assert_eq!(out.text, "f()");
    }

    #[test]
    fn quote_text_objects_skip_escaped_quotes() {
        // Regression (#728): `\"` inside a Java-style string literal is
        // content, not a delimiter. Cursor offsets are char offsets in
        // `"a\"b" rest` (0 `"`, 1 `a`, 2 `\`, 3 `"`, 4 `b`, 5 `"`).
        let text = "\"a\\\"b\" rest";
        let inner = TextObjectSpec {
            kind: TextObjectKind::Quote('"'),
            outer: false,
        };
        // Cursor after the escaped quote (on `b`): whole content goes.
        let out = apply_operator_text_object(text, 4, Operator::Delete, inner, 1, 4).unwrap();
        assert_eq!(out.text, "\"\" rest");
        // Cursor before it (on `a`): same span, not `a\`.
        let out = apply_operator_text_object(text, 1, Operator::Delete, inner, 1, 4).unwrap();
        assert_eq!(out.text, "\"\" rest");
        // Cursor on the closing quote: still the content span.
        let out = apply_operator_text_object(text, 5, Operator::Delete, inner, 1, 4).unwrap();
        assert_eq!(out.text, "\"\" rest");
        // An even backslash run does not escape: `"a\\" b` closes at 4.
        let text2 = "\"a\\\\\" b";
        let inner = TextObjectSpec {
            kind: TextObjectKind::Quote('"'),
            outer: false,
        };
        let out = apply_operator_text_object(text2, 1, Operator::Delete, inner, 1, 4).unwrap();
        assert_eq!(out.text, "\"\" b");
    }

    #[test]
    fn bracket_text_object_count_clamps_to_outermost_pair() {
        // Regression (#251): a count beyond the nesting depth clamped
        // to the outermost pair instead of cancelling the operator.
        // `f(a, b) g`: the only pair is at 1..=6, so every count >= 1
        // selects it (the outermost pair is not at offset 0, which
        // previously masked the bug via the `lo == 0` break).
        for count in [1, 2, 5] {
            assert_eq!(
                obj_range("f(a, b) g", 3, "i(", count),
                Some((2, 6)),
                "i( count {count}"
            );
            assert_eq!(
                obj_range("f(a, b) g", 3, "a(", count),
                Some((1, 7)),
                "a( count {count}"
            );
        }
        let out = apply_operator_text_object(
            "f(a, b) g",
            3,
            Operator::Delete,
            TextObjectSpec {
                kind: TextObjectKind::Bracket('('),
                outer: false,
            },
            5,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "f() g");
        // Nested pairs clamp at the outermost pair, not the innermost.
        assert_eq!(obj_range("f(g(a))", 4, "i(", 5), Some((2, 6)));
        assert_eq!(obj_range("f(g(a))", 4, "a(", 5), Some((1, 7)));
        // Other bracket types clamp the same way.
        assert_eq!(obj_range("x = [1, 2];", 5, "i[", 4), Some((5, 9)));
        // A pair at offset 0 keeps working (the old masking case).
        assert_eq!(obj_range("(a) b", 1, "i(", 3), Some((1, 2)));
        // No pair at all is still no object (the operator no-ops).
        assert_eq!(obj_range("plain text", 2, "i(", 3), None);
    }

    #[test]
    fn text_object_paragraph() {
        let spec = TextObjectSpec {
            kind: TextObjectKind::Paragraph,
            outer: false,
        };
        let out = apply_operator_text_object("one\ntwo\n\nthree", 1, Operator::Delete, spec, 1, 4)
            .unwrap();
        assert_eq!(out.text, "\nthree");
    }

    #[test]
    fn indent_shift() {
        let out = apply_operator(
            "a\nb",
            0,
            Operator::IndentRight,
            linewise_range("a\nb", 0, 2),
            4,
        );
        assert_eq!(out.text, "    a\n    b");
        let out = apply_operator(
            "    a\n  b",
            0,
            Operator::IndentLeft,
            linewise_range("    a\n  b", 0, 2),
            4,
        );
        assert_eq!(out.text, "a\nb");
    }

    #[test]
    fn equal_operator_is_format_noop() {
        // Issue #631: `=` used to copy the line above's indent per
        // line. Like `gq` it now changes nothing in the engine (the
        // state layer emits `lsp.format`); the probe text from the
        // issue (`=ip` inside a function body) must survive intact.
        let text = "void f() {\n        x=1;\n        y=2;\n}";
        assert!(!Operator::Equal.modifies_text());
        let out = apply_operator(text, 19, Operator::Equal, linewise_range(text, 19, 2), 4);
        assert_eq!(out.text, text);
        assert!(!out.changed);
        assert!(out.content.is_none());
        assert!(!out.enter_insert);
        // Charwise ranges park on the range start, like `gq`.
        let mut c = ctx();
        let out = apply_operator_motion(
            "one two three",
            4,
            Operator::Equal,
            parse_motion("w").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "one two three");
        assert_eq!(out.cursor, 4);
        assert!(!out.changed);
        // Text-object form (`=ip`) is the same no-op.
        let spec = TextObjectSpec {
            kind: TextObjectKind::Paragraph,
            outer: false,
        };
        let out = apply_operator_text_object(text, 19, Operator::Equal, spec, 1, 4).unwrap();
        assert_eq!(out.text, text);
        assert!(!out.changed);
    }

    #[test]
    fn case_operators() {
        let mut c = ctx();
        let out = apply_operator_motion(
            "hello WORLD",
            0,
            Operator::Uppercase,
            parse_motion("w").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "HELLO WORLD");
        let spec = TextObjectSpec {
            kind: TextObjectKind::Word,
            outer: false,
        };
        let out =
            apply_operator_text_object("HELLO world", 1, Operator::Lowercase, spec, 1, 4).unwrap();
        assert_eq!(out.text, "hello world");
    }

    #[test]
    fn yank_cursor_rules() {
        // Charwise yank lands on the first yanked char, even ahead of
        // the cursor: `yi"` with the cursor on the opening quote.
        let spec = TextObjectSpec {
            kind: TextObjectKind::Quote('"'),
            outer: false,
        };
        let out =
            apply_operator_text_object("say \"hello world\" loudly", 4, Operator::Yank, spec, 1, 4)
                .unwrap();
        assert_eq!(out.cursor, 5);
        // Linewise motion yank (`yy` range) leaves the cursor put.
        let out = apply_operator(
            "one\ntwo\nthree",
            6,
            Operator::Yank,
            linewise_range("one\ntwo\nthree", 6, 1),
            4,
        );
        assert_eq!(out.cursor, 6);
        // Paragraph text-object yank lands on the object start.
        let spec = TextObjectSpec {
            kind: TextObjectKind::Paragraph,
            outer: false,
        };
        let out = apply_operator_text_object(
            "first para\nsecond\n\nnext para",
            14,
            Operator::Yank,
            spec,
            1,
            4,
        )
        .unwrap();
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn yank_does_not_change_text() {
        let mut c = ctx();
        let out = apply_operator_motion(
            "hello world",
            0,
            Operator::Yank,
            parse_motion("w").unwrap(),
            &mut c,
            4,
        )
        .unwrap();
        assert_eq!(out.text, "hello world");
        assert!(!out.changed);
        assert_eq!(out.content.unwrap().text, "hello ");
    }

    #[test]
    fn mini_ai_parse() {
        assert_eq!(
            TextObjectSpec::parse("iq").unwrap().0.kind,
            TextObjectKind::AnyQuote
        );
        assert_eq!(
            TextObjectSpec::parse("ab").unwrap().0.kind,
            TextObjectKind::AnyBracket
        );
        // The classic ib=parens alias is replaced by any-bracket.
        assert_eq!(
            TextObjectSpec::parse("ib").unwrap().0.kind,
            TextObjectKind::AnyBracket
        );
        assert_eq!(
            TextObjectSpec::parse("i(").unwrap().0.kind,
            TextObjectKind::Bracket('(')
        );
    }

    fn obj_range(text: &str, cursor: usize, keys: &str, count: usize) -> Option<(usize, usize)> {
        let spec = TextObjectSpec::parse(keys).unwrap().0;
        range_for_text_object(text, cursor, spec, count).map(|r| (r.start, r.end))
    }

    #[test]
    fn mini_ai_any_quote() {
        let t = "x = \"hello\" + 'world' end";
        // Inside the double-quote pair.
        assert_eq!(obj_range(t, 6, "iq", 1), Some((5, 10)));
        assert_eq!(obj_range(t, 6, "aq", 1), Some((4, 11)));
        // Inside the single-quote pair.
        assert_eq!(obj_range(t, 16, "aq", 1), Some((14, 21)));
        // Between pairs ('+' at 12): nearest forward pair wins.
        assert_eq!(obj_range(t, 12, "iq", 1), Some((15, 20)));
        // On the opening quote itself: forward rule picks that pair.
        assert_eq!(obj_range(t, 4, "iq", 1), Some((5, 10)));
        // Backtick pairs count as quotes.
        assert_eq!(obj_range("run `make build` now", 6, "iq", 1), Some((5, 15)));
        // No quote pair at/after the cursor: no object.
        assert_eq!(obj_range("plain text", 2, "iq", 1), None);
        assert_eq!(obj_range(t, 24, "iq", 1), None);
        // Count when between pairs expands forward, clamped at the
        // last following pair.
        assert_eq!(obj_range(t, 12, "iq", 2), Some((15, 20)));
    }

    #[test]
    fn mini_ai_any_bracket() {
        let t = "f(a, (b, c), d)";
        assert_eq!(obj_range(t, 6, "ib", 1), Some((6, 10)));
        assert_eq!(obj_range(t, 6, "ab", 1), Some((5, 11)));
        assert_eq!(obj_range(t, 6, "ib", 2), Some((2, 14)));
        // Cursor inside the outer pair only.
        assert_eq!(obj_range(t, 2, "ib", 1), Some((2, 14)));
        // Innermost of any type beats the enclosing {} pair.
        let d = "cfg = {key: [1, 2], other: 3}";
        assert_eq!(obj_range(d, 16, "ib", 1), Some((13, 17)));
        assert_eq!(obj_range(d, 8, "ab", 1), Some((6, 29)));
        // Outside every pair: no object.
        assert_eq!(obj_range(t, 0, "ib", 1), None);
    }

    #[test]
    fn argtextobj_ranges() {
        assert_eq!(
            TextObjectSpec::parse("ia").unwrap().0.kind,
            TextObjectKind::Argument
        );
        assert!(TextObjectSpec::parse("aa").unwrap().0.outer);
        let t = "result = compute(alpha, beta, gamma)";
        // Inner trims surrounding blanks; indexes per the corpus cases.
        assert_eq!(obj_range(t, 25, "ia", 1), Some((24, 28)));
        assert_eq!(obj_range(t, 18, "ia", 1), Some((17, 22)));
        // Outer on a middle arg takes the following separator.
        assert_eq!(obj_range(t, 25, "aa", 1), Some((24, 30)));
        assert_eq!(&t[24..30], "beta, ");
        // Outer on the first arg takes the following separator.
        assert_eq!(obj_range(t, 18, "aa", 1), Some((17, 24)));
        // Outer on the last arg takes the preceding blanks but not the
        // comma (plugin rule pinned by the corpus).
        assert_eq!(obj_range(t, 31, "aa", 1), Some((29, 35)));
        assert_eq!(&t[29..35], " gamma");
        // Cursor on a comma selects the preceding argument.
        assert_eq!(obj_range(t, 22, "ia", 1), Some((17, 22)));
        // Innermost call wins.
        assert_eq!(
            obj_range("outer(inner(x, y), z)", 15, "ia", 1),
            Some((15, 16))
        );
        // Commas inside quotes do not split.
        let q = "log(\"value, with comma\", other)";
        assert_eq!(obj_range(q, 26, "ia", 1), Some((25, 30)));
        assert_eq!(obj_range(q, 6, "ia", 1), Some((4, 23)));
        // Brace interiors split too.
        assert_eq!(
            obj_range("point = {x: 10, y: 20}", 11, "ia", 1),
            Some((9, 14))
        );
        // A sole argument's outer form is the argument itself.
        assert_eq!(obj_range("f(alpha)", 3, "aa", 1), Some((2, 7)));
        // Outside every pair: no object.
        assert_eq!(obj_range("alpha beta", 2, "ia", 1), None);
        assert_eq!(obj_range(t, 0, "ia", 1), None);
    }

    #[test]
    fn reversed_op_range_operates_on_ordered_bounds() {
        // #229: a wrapping search built the range (29, 17) and
        // register routing panicked slicing it. Every consumer now
        // sees the ordered span [17, 29).
        let text = "start Foo middle foo FOO end foo";
        let chars = to_chars(text);
        let range = OpRange {
            start: 29,
            end: 17,
            kind: RangeKind::Charwise,
        };
        assert_eq!(range.normalized().start, 17);
        assert_eq!(range.normalized().end, 29);
        assert_eq!(range.content(&chars).text, "foo FOO end ");
        assert!(!range.is_large(&chars));
        assert_eq!(range.lines(&chars), (0, 0));

        let out = apply_operator(text, 17, Operator::Delete, range, 4);
        assert_eq!(out.text, "start Foo middle foo");
        assert_eq!(out.cursor, 17);
        assert_eq!(out.content.unwrap().text, "foo FOO end ");

        let out = apply_operator("hello world", 0, Operator::Uppercase, range, 4);
        assert_eq!(out.text, "hello world");
    }

    // -- property tests -----------------------------------------------------

    use tear_pbt::prelude::*;

    /// Any `OpRange` — reversed, out of bounds, either kind —
    /// normalizes to ordered clamped bounds: `content`/`is_large`
    /// agree with the ordered slice, and applying any operator
    /// over it never panics and lands the cursor in bounds.
    #[test]
    fn op_range_arbitrary_bounds_normalize_without_panicking() {
        property(
            gens::tuple((
                gens::vec(gens::constant_from(vec!['a', 'b', 'F', ' ', '\n']), 0..32),
                gens::usize_range(0..=63),
                gens::usize_range(0..=63),
                gens::bool(),
                gens::usize_range(0..=3),
            )),
            |_cx, (text_chars, a, b, linewise, op_pick): (Vec<char>, usize, usize, bool, usize)| {
                let text: String = text_chars.iter().collect();
                let chars = &text_chars;
                let len = chars.len();
                let kind = if linewise {
                    RangeKind::Linewise
                } else {
                    RangeKind::Charwise
                };
                let range = OpRange {
                    start: a,
                    end: b,
                    kind,
                };
                let lo = a.min(b).min(len);
                let hi = a.max(b).min(len).max(lo);
                let slice: String = chars[lo..hi].iter().collect();

                let normalized = range.normalized();
                prop_assert!(normalized.start <= normalized.end);
                prop_assert_eq!(normalized.start, a.min(b));
                prop_assert_eq!(normalized.end, a.max(b));
                prop_assert_eq!(range.content(chars).text, slice.clone());
                prop_assert_eq!(range.is_large(chars), linewise || slice.contains('\n'));
                let (first, last) = range.lines(chars);
                prop_assert!(first <= last);
                prop_assert_eq!(first, line_of(chars, lo));
                let last_pos = if hi > lo { hi - 1 } else { lo };
                prop_assert_eq!(last, line_of(chars, last_pos));

                let op = match op_pick {
                    0 => Operator::Delete,
                    1 => Operator::Yank,
                    2 => Operator::Uppercase,
                    _ => Operator::ToggleCase,
                };
                let out = apply_operator(&text, a.min(len), op, range, 4);
                let out_len = out.text.chars().count();
                prop_assert!(out.cursor <= out_len);
                if op == Operator::Yank {
                    prop_assert_eq!(out.text.clone(), text);
                }
                if op == Operator::Delete && !linewise {
                    let mut expected: Vec<char> = chars[..lo].to_vec();
                    expected.extend_from_slice(&chars[hi..]);
                    prop_assert_eq!(out.text, expected.iter().collect::<String>());
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
