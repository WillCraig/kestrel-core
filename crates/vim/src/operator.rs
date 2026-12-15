//! Vim operators (`d c y > < = g~ gu gU`) as pure functions over a
//! text slice and char offsets, plus the text objects they act on
//! (`iw aw i" a( ip …`).
//!
//! Everything here is computed from `(text, cursor, …)` and returns
//! ranges/replacements in **char offsets**, matching
//! [`crate::motion`] and `kestrel-buffer`. Applying an operator never
//! mutates: [`apply_operator`] returns the replacement text and the
//! register value to store, leaving the buffer edit (and its undo
//! recording) to the caller ([`crate::state`]).
//!
//! Semantics follow Vim 9.1, probed against a real Vim binary (see
//! the table tests). Notable rules implemented here:
//!
//! * Motion ranges honour the inclusive/exclusive/linewise tags from
//!   `motion.txt` ([`crate::motion::MotionEffect`]), with the `dw`
//!   caps Vim applies: a forward `w`/`W` that would cross into the
//!   next line stops at the end of the cursor line, and a `w` that
//!   clamps to the buffer end behaves like `e`.
//! * `cw`/`cW` behave like `ce`/`cE` (no trailing whitespace).
//! * Counted word objects extend one run at a time for `iw`
//!   (`d2iw` = word + following space, `d3iw` = two words), while
//!   `aw` extends by word+space pairs — exactly as Vim counts them.
//! * Counted quote objects (`2i"`) include the quotes themselves;
//!   with the cursor strictly inside a pair a count ≥ 2 fails, as in
//!   Vim. Quote objects are line-local, like Vim's.
//! * `=` reindents with a bracket-level fallback (previous-line
//!   opener/closer accounting). It is not a replacement for the
//!   syntax-driven indent engine; it exists so `=` is never a no-op
//!   surprise while that lands.
//!
//! Lines are split on `'\n'` only, consistent with `motion.rs`;
//! a `'\r'` before it is ordinary line content for these ranges.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::motion::{parse_motion, MotionContext};
//! use kestrel_vim::operator::{apply_operator, motion_range, Operator, RangeSource};
//!
//! let text = "hello world";
//! let mut ctx = MotionContext::default();
//! let range = motion_range(text, 0, parse_motion("w").unwrap(), &mut ctx).unwrap();
//! let out = apply_operator(text, &range, Operator::Delete, 0, "    ", RangeSource::Motion);
//! assert_eq!(out.replacement, "");
//! assert_eq!(out.register.unwrap().text, "hello ");
//! ```

use crate::motion::{apply_motion, Motion, MotionContext, MotionEffect, MotionSpec};
use crate::register::RegisterValue;

/// A Vim operator awaiting (or applied to) a motion/text object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    /// `d` — delete.
    Delete,
    /// `c` — delete and enter Insert mode.
    Change,
    /// `y` — yank (copy only; the cursor moves to the range start).
    Yank,
    /// `>` — indent right by one `indent_unit` per line.
    IndentRight,
    /// `<` — indent left by up to one `indent_unit` per line.
    IndentLeft,
    /// `=` — reindent (bracket-level fallback, see module docs).
    Equal,
    /// `g~` — toggle case.
    ToggleCase,
    /// `gu` — lowercase.
    LowerCase,
    /// `gU` — uppercase.
    UpperCase,
}

impl Operator {
    /// Parses a single-character operator key (`d`, `c`, `y`, `>`,
    /// `<`, `=`). `g~`/`gu`/`gU` are two-key forms handled by the
    /// caller; `~` alone is the normal-mode case toggle, not an
    /// operator prefix.
    pub fn from_key(ch: char) -> Option<Self> {
        match ch {
            'd' => Some(Self::Delete),
            'c' => Some(Self::Change),
            'y' => Some(Self::Yank),
            '>' => Some(Self::IndentRight),
            '<' => Some(Self::IndentLeft),
            '=' => Some(Self::Equal),
            _ => None,
        }
    }

    /// Whether this operator removes text into a register
    /// (`d`/`c` only; indent/case/equal never touch registers).
    pub fn writes_register(&self) -> bool {
        matches!(self, Self::Delete | Self::Change | Self::Yank)
    }

    /// Whether applying this operator is a repeatable change for
    /// dot-repeat (everything except yank).
    pub fn is_change(&self) -> bool {
        !matches!(self, Self::Yank)
    }
}

/// Whether an operated range spans whole lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    /// Exactly the covered characters.
    Charwise,
    /// Whole lines touched by the range (register text is linewise).
    Linewise,
}

/// A character range to operate on, in char offsets (`end` exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextRange {
    /// First operated character.
    pub start: usize,
    /// One past the last operated character.
    pub end: usize,
    /// Whole-lines or exact-characters semantics.
    pub kind: RangeKind,
}

impl TextRange {
    /// An exact-character range.
    pub fn charwise(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            kind: RangeKind::Charwise,
        }
    }

    /// A whole-lines range.
    pub fn linewise(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            kind: RangeKind::Linewise,
        }
    }

    /// Whether the range covers no characters.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// Whether this is a within-one-line delete (Vim's small delete:
    /// uses `"-`, no numbered-register shift). Linewise ranges and
    /// ranges containing a line break are never small.
    pub fn is_small_delete(&self, text: &str) -> bool {
        if self.kind == RangeKind::Linewise || self.is_empty() {
            return false;
        }
        !slice_chars(text, self.start, self.end).contains(&'\n')
    }
}

/// Where an operated range came from; yank cursor placement differs
/// (text-object yanks land on the range start, motion/doubled
/// linewise yanks keep the column, as in Vim).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSource {
    /// An operator + motion (`yw`, `yj`, `dG`…).
    Motion,
    /// An operator + text object (`yiw`, `yip`…).
    TextObject,
    /// A doubled operator (`yy`, `dd`…).
    Doubled,
    /// A visual selection.
    Visual,
}

/// A text object with its inner/outer flavour and count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextObjectSpec {
    /// Which object.
    pub object: TextObject,
    /// `true` for the `i` form, `false` for `a`.
    pub inner: bool,
    /// Typed count (operator count × object count); 1 = none typed.
    pub count: usize,
}

/// The text objects this crate understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextObject {
    /// `iw`/`aw` (`big = false`) or `iW`/`aW` (`big = true`).
    Word { big: bool },
    /// `i"`, `a'`, `` i` `` — quotes pair up within the line.
    Quote(char),
    /// `i(`/`a(` etc.; the char is the opening bracket (`(`, `[`, `{`).
    Bracket(char),
    /// `ip`/`ap` — paragraph (blank-line separated, Vim-style).
    Paragraph,
    /// `is`/`as` — sentence (`.`/`!`/`?` terminated).
    Sentence,
}

/// Computes the range an operator acts on for `spec` applied at
/// `cursor`, or `None` when the motion fails (the operator then does
/// nothing, exactly as Vim beeps and keeps the text).
///
/// `ctx` is updated exactly as [`apply_motion`] updates it on success
/// or failure (goal column, remembered find).
pub fn motion_range(
    text: &str,
    cursor: usize,
    spec: MotionSpec,
    ctx: &mut MotionContext,
) -> Option<TextRange> {
    let effect = spec.effect(ctx);
    let target = apply_motion(text, cursor, spec, ctx)?;
    let len = text.chars().count();
    let cursor = cursor.min(len);
    Some(match effect {
        MotionEffect::Linewise => lines_range(text, cursor, target),
        MotionEffect::Inclusive => {
            let lo = cursor.min(target);
            let hi = (cursor.max(target) + 1).min(len);
            TextRange::charwise(lo, hi)
        }
        MotionEffect::Exclusive => exclusive_range(text, cursor, target, spec.motion),
    })
}

/// The linewise range for a doubled operator (`dd`, `2yy`, …):
/// `count` whole lines starting at the cursor line.
pub fn linewise_range(text: &str, cursor: usize, count: usize) -> TextRange {
    let chars: Vec<char> = text.chars().collect();
    let lines = LineTable::new(&chars);
    let first = lines.index_of(cursor.min(chars.len()));
    let last = (first + count.saturating_sub(1)).min(lines.count() - 1);
    TextRange::linewise(lines.start(first), lines.span_end(last))
}

/// Computes a text-object range, or `None` when no object matches
/// (e.g. `di"` with no quote pair at/after the cursor on the line).
pub fn text_object_range(text: &str, cursor: usize, spec: TextObjectSpec) -> Option<TextRange> {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    match spec.object {
        TextObject::Word { big } => word_object(&chars, cursor, spec, big),
        TextObject::Quote(q) => quote_object(&chars, cursor, spec, q),
        TextObject::Bracket(open) => bracket_object(&chars, cursor, spec, open),
        TextObject::Paragraph => paragraph_object(&chars, cursor, spec),
        TextObject::Sentence => sentence_object(&chars, cursor, spec),
    }
}

/// The outcome of [`apply_operator`]: what to splice into the buffer
/// and what it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorOutcome {
    /// Char range in the original text being replaced.
    pub edit_start: usize,
    /// Exclusive end of `edit_start..edit_end` in the original text.
    pub edit_end: usize,
    /// Replacement text for that range.
    pub replacement: String,
    /// Cursor (char offset in the *new* text) after the operation.
    pub cursor: usize,
    /// Register value to store (`d`/`c`/`y` on a non-empty range).
    pub register: Option<RegisterValue>,
    /// `true` when the operator enters Insert mode (`c`).
    pub enters_insert: bool,
    /// Whether the text changed (or may have for indent/case ops on
    /// a non-empty range); yank is never a change.
    pub changed: bool,
}

/// Applies `op` to `range` in `text`, purely. `cursor_before` is the
/// cursor before the operation (for yank placement and `=`), and
/// `indent_unit` is one shift level for `>`/`<`/`=` (e.g. `"\t"` or
/// `"    "`).
pub fn apply_operator(
    text: &str,
    range: &TextRange,
    op: Operator,
    cursor_before: usize,
    indent_unit: &str,
    source: RangeSource,
) -> OperatorOutcome {
    let len = text.chars().count();
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    let register = if op.writes_register() && end > start {
        Some(register_value(text, start, end, range.kind))
    } else {
        None
    };
    match op {
        Operator::Yank => OperatorOutcome {
            edit_start: start,
            edit_end: start,
            replacement: String::new(),
            cursor: yank_cursor(text, start, range.kind, source, cursor_before),
            register,
            enters_insert: false,
            changed: false,
        },
        Operator::Delete | Operator::Change => {
            let (edit_start, edit_end) = if op == Operator::Delete
                && range.kind == RangeKind::Linewise
                && end >= len
                && start > 0
                && nth_char(text, start - 1) == Some('\n')
            {
                // Deleting the final line(s) takes the preceding line
                // break with it: "one\ntwo" dd -> "one", not "one\n".
                (start - 1, end)
            } else {
                (start, end)
            };
            let new_text: String = text
                .chars()
                .take(edit_start)
                .chain(text.chars().skip(edit_end))
                .collect();
            let cursor = if range.kind == RangeKind::Linewise {
                if op == Operator::Change {
                    // cc leaves the insert point at the (now empty)
                    // first changed line's start.
                    edit_start.min(new_text.chars().count())
                } else {
                    let first_line_start = line_start_of(&new_text, edit_start);
                    first_nonblank_of(&new_text, first_line_start)
                }
            } else if op == Operator::Change {
                edit_start
            } else {
                clamp_on_char(&new_text, edit_start)
            };
            OperatorOutcome {
                edit_start,
                edit_end,
                replacement: String::new(),
                cursor,
                register: if end > start { register } else { None },
                enters_insert: op == Operator::Change,
                changed: edit_end > edit_start,
            }
        }
        Operator::IndentRight | Operator::IndentLeft | Operator::Equal => {
            indent_outcome(text, start, end, op, cursor_before, indent_unit, register)
        }
        Operator::ToggleCase | Operator::LowerCase | Operator::UpperCase => {
            let slice: String = slice_chars(text, start, end).iter().collect();
            let replacement: String = slice
                .chars()
                .map(|c| match op {
                    Operator::ToggleCase => toggle_case(c),
                    Operator::LowerCase => c.to_lowercase().collect::<String>(),
                    Operator::UpperCase => c.to_uppercase().collect::<String>(),
                    _ => unreachable!("case op"),
                })
                .collect();
            let changed = end > start;
            let new_text = splice(text, start, end, &replacement);
            OperatorOutcome {
                edit_start: start,
                edit_end: end,
                replacement,
                cursor: clamp_on_char(&new_text, start),
                register: None,
                enters_insert: false,
                changed,
            }
        }
    }
}

// ---------------------------------------------------------------------
// Motion ranges
// ---------------------------------------------------------------------

fn exclusive_range(text: &str, cursor: usize, target: usize, motion: Motion) -> TextRange {
    let len = text.chars().count();
    let lo = cursor.min(target);
    let mut hi = cursor.max(target);
    if target > cursor {
        // Forward exclusive motions.
        let big_word = matches!(motion, Motion::WordForward | Motion::WordForwardBig);
        let repeat_word = matches!(motion, Motion::RepeatFind | Motion::RepeatFindReverse);
        if big_word || repeat_word {
            let cursor_line = line_index_of(text, cursor);
            if line_index_of(text, target) > cursor_line {
                // dw never eats the line break: it stops at the end
                // of the cursor line.
                hi = line_end_of(text, cursor);
            } else if big_word
                && !is_word_start_at(text, target, matches!(motion, Motion::WordForwardBig))
            {
                // The w landed on the buffer's last character by
                // clamping (no next word): dw behaves like de.
                let last_pos = last_pos_of(text);
                if target == last_pos {
                    hi = (target + 1).min(len);
                }
            }
        }
    }
    TextRange::charwise(lo, hi.min(len))
}

fn lines_range(text: &str, a: usize, b: usize) -> TextRange {
    let chars: Vec<char> = text.chars().collect();
    let lines = LineTable::new(&chars);
    let ia = lines.index_of(a.min(chars.len()));
    let ib = lines.index_of(b.min(chars.len()));
    let (first, last) = (ia.min(ib), ia.max(ib));
    TextRange::linewise(lines.start(first), lines.span_end(last))
}

fn yank_cursor(
    text: &str,
    start: usize,
    kind: RangeKind,
    source: RangeSource,
    cursor_before: usize,
) -> usize {
    let len = text.chars().count();
    let start = start.min(len);
    match kind {
        RangeKind::Charwise => clamp_on_char(text, start),
        RangeKind::Linewise => match source {
            // Text-object and visual yanks land on the range start;
            // motion/doubled linewise yanks keep the column on the
            // first yanked line (Vim's "column is unmodified").
            RangeSource::TextObject | RangeSource::Visual => start,
            RangeSource::Motion | RangeSource::Doubled => {
                let line_start = line_start_of(text, start);
                let col = cursor_before.saturating_sub(line_start_of(text, cursor_before.min(len)));
                let le = line_end_of(text, line_start);
                if line_start >= le {
                    line_start
                } else {
                    (line_start + col).min(le - 1)
                }
            }
        },
    }
}

// ---------------------------------------------------------------------
// Indent operators
// ---------------------------------------------------------------------

fn indent_outcome(
    text: &str,
    start: usize,
    end: usize,
    op: Operator,
    cursor_before: usize,
    indent_unit: &str,
    register: Option<RegisterValue>,
) -> OperatorOutcome {
    let chars: Vec<char> = text.chars().collect();
    let lines = LineTable::new(&chars);
    let first = lines.index_of(start.min(chars.len()));
    let last = if end > start {
        lines.index_of((end - 1).min(chars.len()))
    } else {
        first
    };
    let edit_start = lines.start(first);
    let edit_end = lines.span_end(last);
    let unit_len = indent_unit.chars().count().max(1);
    let mut out: Vec<char> = Vec::new();
    let mut prev_level: usize = 0;
    for i in 0..lines.count() {
        let (ls, le) = (lines.start(i), lines.content_end(i));
        let line: Vec<char> = chars[ls..le].to_vec();
        let new_line: Vec<char> = if i < first || i > last {
            // Untouched lines still feed the `=` level tracker: their
            // measured indent plus their net bracket delta.
            prev_level = if op == Operator::Equal {
                next_level(&line, measure_level(&line, unit_len))
            } else {
                measure_level(&line, unit_len)
            };
            line
        } else {
            match op {
                Operator::IndentRight => {
                    let mut nl: Vec<char> = indent_unit.chars().collect();
                    nl.extend(&line);
                    nl
                }
                Operator::IndentLeft => dedent_line(&line, indent_unit),
                Operator::Equal => {
                    let computed = equal_level(&line, prev_level);
                    let mut nl: Vec<char> =
                        indent_unit.chars().collect::<Vec<_>>().repeat(computed);
                    if line.iter().all(|c| *c == ' ' || *c == '\t') {
                        nl.clear();
                    } else {
                        nl.extend(line.iter().skip(leading_ws_len(&line)));
                    }
                    prev_level = next_level(&nl, computed);
                    nl
                }
                _ => unreachable!("indent op"),
            }
        };
        // The replacement covers only the touched lines; untouched
        // lines above were iterated solely for `=` level tracking.
        if i >= first && i <= last {
            out.extend(&new_line);
            if lines.has_break(i) {
                out.push('\n');
            }
        }
    }
    let replacement: String = out.into_iter().collect();
    let new_text = splice(text, edit_start, edit_end, &replacement);
    let cursor_line_start = line_start_of(&new_text, edit_start);
    let cursor = if op == Operator::Equal {
        equal_cursor(&new_text, text, cursor_before)
    } else {
        first_nonblank_of(&new_text, cursor_line_start)
    };
    OperatorOutcome {
        edit_start,
        edit_end,
        replacement,
        cursor,
        register,
        enters_insert: false,
        changed: true,
    }
}

fn dedent_line(line: &[char], indent_unit: &str) -> Vec<char> {
    let unit: Vec<char> = indent_unit.chars().collect();
    let lead = leading_ws_len(line);
    if lead == 0 {
        return line.to_vec();
    }
    if line.starts_with(&unit) {
        return line[unit.len()..].to_vec();
    }
    // Remove up to one unit's worth of whitespace columns (a tab
    // counts as the whole unit when the unit is spaces).
    let width = unit.len();
    let mut remove = 0usize;
    let mut cols = 0usize;
    while remove < lead && cols < width {
        cols += if line[remove] == '\t' { width } else { 1 };
        remove += 1;
    }
    line[remove..].to_vec()
}

fn leading_ws_len(line: &[char]) -> usize {
    line.iter()
        .take_while(|c| **c == ' ' || **c == '\t')
        .count()
}

fn measure_level(line: &[char], unit_len: usize) -> usize {
    leading_ws_len(line) / unit_len.max(1)
}

/// The `=` level for one line: the previous level, one less when the
/// line starts with a closer.
fn equal_level(line: &[char], prev_level: usize) -> usize {
    let content: String = line.iter().skip(leading_ws_len(line)).collect();
    let first = content.chars().next();
    if matches!(first, Some(')' | ']' | '}')) {
        prev_level.saturating_sub(1)
    } else {
        prev_level
    }
}

/// The level after a line: opens minus closes (net brackets),
/// clamped at zero. Brackets inside strings/comments are counted —
/// a documented fallback limitation.
fn next_level(line: &[char], level: usize) -> usize {
    let mut delta: i64 = 0;
    for c in line {
        match c {
            '(' | '[' | '{' => delta += 1,
            ')' | ']' | '}' => delta -= 1,
            _ => {}
        }
    }
    (level as i64 + delta).max(0) as usize
}

fn equal_cursor(new_text: &str, old_text: &str, cursor_before: usize) -> usize {
    let len_new = new_text.chars().count();
    let len_old = old_text.chars().count();
    let cur = cursor_before.min(len_old);
    let old_ls = line_start_of(old_text, cur);
    let old_col = cur - old_ls;
    let old_fnb = first_nonblank_of(old_text, old_ls);
    // Same line index in the new text (line breaks never move).
    let new_ls = nth_line_start(new_text, line_index_of(old_text, cur));
    let new_fnb = first_nonblank_of(new_text, new_ls);
    let target = if cur <= old_fnb {
        new_fnb
    } else {
        (new_ls + old_col).min(line_end_of(new_text, new_ls))
    };
    target.min(len_new)
}

// ---------------------------------------------------------------------
// Text objects
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunClass {
    Blank,
    Keyword,
    Punct,
}

fn run_class(ch: char, big: bool) -> RunClass {
    if ch == ' ' || ch == '\t' || ch == '\n' {
        return RunClass::Blank;
    }
    if big {
        return RunClass::Punct; // any non-blank groups together
    }
    if is_word_char(ch) {
        RunClass::Keyword
    } else {
        RunClass::Punct
    }
}

/// Keyword characters, mirroring `motion.rs`: alphanumerics,
/// underscore, and combining marks (kept in sync by hand).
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

fn is_word_start_at(text: &str, pos: usize, big: bool) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if pos >= chars.len() {
        return false;
    }
    let class = run_class(chars[pos], big);
    if class == RunClass::Blank {
        return false;
    }
    if pos == 0 {
        return true;
    }
    let prev = run_class(chars[pos - 1], big);
    prev == RunClass::Blank || (!big && prev != class)
}

/// The `[start, end)` run of `class` containing index `at`.
fn run_bounds(chars: &[char], at: usize, class: RunClass, big: bool) -> (usize, usize) {
    let mut s = at;
    while s > 0 && run_class(chars[s - 1], big) == class && chars[s - 1] != '\n' {
        s -= 1;
    }
    let mut e = at + 1;
    while e < chars.len() && run_class(chars[e], big) == class && chars[e] != '\n' {
        e += 1;
    }
    (s, e)
}

fn word_object(
    chars: &[char],
    cursor: usize,
    spec: TextObjectSpec,
    big: bool,
) -> Option<TextRange> {
    if chars.is_empty() {
        return None;
    }
    let at = cursor.min(chars.len() - 1);
    if chars[at] == '\n' {
        // On an empty line's break: Vim's iw is empty there.
        return Some(TextRange::charwise(at, at));
    }
    let class = run_class(chars[at], big);
    let (mut start, mut end) = run_bounds(chars, at, class, big);
    if spec.inner {
        // Each extra count extends the end over one more run
        // (blank or word), never across a line break: d2iw is the
        // word plus its trailing space, d3iw two words.
        for _ in 1..spec.count {
            if end >= chars.len() || chars[end] == '\n' {
                break;
            }
            let next_class = run_class(chars[end], big);
            let (_, e2) = run_bounds(chars, end, next_class, big);
            end = e2;
        }
        return Some(TextRange::charwise(start, end));
    }
    // Outer: word plus trailing blanks on the line; with none, the
    // leading blanks instead. On blanks: the blank run plus the
    // following word (or the preceding word at end of line).
    let line_end = forward_to(chars, end, |c| c == '\n');
    if class == RunClass::Blank {
        let mut e = end;
        while e < line_end && run_class(chars[e], big) != RunClass::Blank {
            e += 1;
        }
        if e == end {
            // Trailing blanks at EOL: take the preceding word too.
            let mut s = start;
            while s > 0 && chars[s - 1] != '\n' && run_class(chars[s - 1], big) != RunClass::Blank {
                s -= 1;
            }
            start = s;
        }
        end = e;
    } else {
        let mut e = end;
        while e < line_end && chars[e] == ' ' || e < line_end && chars[e] == '\t' {
            if !(e < line_end && (chars[e] == ' ' || chars[e] == '\t')) {
                break;
            }
            e += 1;
        }
        if e == end {
            while start > 0 && (chars[start - 1] == ' ' || chars[start - 1] == '\t') {
                start -= 1;
            }
        }
        end = e;
    }
    // Extra counts extend by word+blank pairs.
    for _ in 1..spec.count {
        let le = forward_to(chars, end, |c| c == '\n');
        let mut e = end;
        while e < le && run_class(chars[e], big) != RunClass::Blank {
            e += 1;
        }
        while e < le && (chars[e] == ' ' || chars[e] == '\t') {
            e += 1;
        }
        if e == end {
            break;
        }
        end = e;
    }
    Some(TextRange::charwise(start, end))
}

fn quote_object(
    chars: &[char],
    cursor: usize,
    spec: TextObjectSpec,
    quote: char,
) -> Option<TextRange> {
    let lines = LineTable::new(chars);
    let li = lines.index_of(cursor);
    let (ls, le) = (lines.start(li), lines.content_end(li));
    let mut quotes: Vec<usize> = Vec::new();
    for (i, c) in chars[ls..le].iter().enumerate() {
        if *c == quote {
            quotes.push(ls + i);
        }
    }
    let pairs: Vec<(usize, usize)> = quotes
        .chunks(2)
        .filter(|p| p.len() == 2)
        .map(|p| (p[0], p[1]))
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let (open, close) = if spec.count >= 2 {
        // Counted quote objects include the quotes and take the
        // first pair at/after the cursor; strictly inside a pair
        // they fail (Vim quirk, probed).
        // Strictly inside any pair (past its opening quote) a
        // counted quote object fails in Vim (probed).
        if pairs.iter().any(|(o, c)| cursor > *o && cursor <= *c) {
            return None;
        }
        *pairs.iter().find(|(o, _)| *o >= cursor)?
    } else {
        let containing = pairs.iter().find(|(o, c)| cursor >= *o && cursor <= *c);
        let following = pairs.iter().find(|(o, _)| *o > cursor);
        *containing.or(following)?
    };
    let include_quotes = !spec.inner || spec.count >= 2;
    let start = if include_quotes { open } else { open + 1 };
    let mut end = if include_quotes { close + 1 } else { close };
    if !spec.inner {
        while end < le && (chars[end] == ' ' || chars[end] == '\t') {
            end += 1;
        }
    }
    Some(TextRange::charwise(start, end))
}

fn bracket_pair(open: char) -> (char, char) {
    match open {
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        _ => ('(', ')'),
    }
}

fn bracket_object(
    chars: &[char],
    cursor: usize,
    spec: TextObjectSpec,
    open: char,
) -> Option<TextRange> {
    let (open_ch, close_ch) = bracket_pair(open);
    let mut pair = find_bracket_pair(chars, cursor, open_ch, close_ch)?;
    for _ in 1..spec.count {
        // Expand outward: enclose the current opening bracket.
        pair = find_enclosing(chars, pair.0, open_ch, close_ch)?;
    }
    let (o, c) = pair;
    Some(if spec.inner {
        TextRange::charwise(o + 1, c)
    } else {
        TextRange::charwise(o, c + 1)
    })
}

fn find_bracket_pair(
    chars: &[char],
    cursor: usize,
    open_ch: char,
    close_ch: char,
) -> Option<(usize, usize)> {
    if cursor < chars.len() && chars[cursor] == open_ch {
        return match_forward(chars, cursor, open_ch, close_ch);
    }
    if cursor < chars.len() && chars[cursor] == close_ch {
        return match_backward(chars, cursor, open_ch, close_ch);
    }
    if let Some(p) = find_enclosing(chars, cursor, open_ch, close_ch) {
        return Some(p);
    }
    // Forward seek: the first complete pair at/after the cursor.
    let mut i = cursor;
    while i < chars.len() {
        if chars[i] == open_ch {
            if let Some(p) = match_forward(chars, i, open_ch, close_ch) {
                return Some(p);
            }
        }
        i += 1;
    }
    None
}

fn find_enclosing(
    chars: &[char],
    pos: usize,
    open_ch: char,
    close_ch: char,
) -> Option<(usize, usize)> {
    // Scan left from just before pos for an unmatched opener.
    let mut depth = 0usize;
    let mut i = pos;
    let open_at = loop {
        if i == 0 {
            return None;
        }
        i -= 1;
        match chars[i] {
            c if c == close_ch => depth += 1,
            c if c == open_ch => {
                if depth == 0 {
                    break i;
                }
                depth -= 1;
            }
            _ => {}
        }
    };
    match_forward(chars, open_at, open_ch, close_ch)
}

fn match_forward(
    chars: &[char],
    open_at: usize,
    open_ch: char,
    close_ch: char,
) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut i = open_at;
    while i < chars.len() {
        match chars[i] {
            c if c == open_ch => depth += 1,
            c if c == close_ch => {
                depth -= 1;
                if depth == 0 {
                    return Some((open_at, i));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn match_backward(
    chars: &[char],
    close_at: usize,
    open_ch: char,
    close_ch: char,
) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut i = close_at;
    loop {
        match chars[i] {
            c if c == close_ch => depth += 1,
            c if c == open_ch => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, close_at));
                }
            }
            _ => {}
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn paragraph_object(chars: &[char], cursor: usize, spec: TextObjectSpec) -> Option<TextRange> {
    let lines = LineTable::new(chars);
    let li = lines.index_of(cursor);
    let is_blank = |i: usize| lines.content_end(i) <= lines.start(i);
    let (mut first, mut last) = (li, li);
    if is_blank(li) {
        if !spec.inner {
            while first > 0 && is_blank(first - 1) {
                first -= 1;
            }
            while last + 1 < lines.count() && is_blank(last + 1) {
                last += 1;
            }
        }
    } else {
        while first > 0 && !is_blank(first - 1) {
            first -= 1;
        }
        while last + 1 < lines.count() && !is_blank(last + 1) {
            last += 1;
        }
        if !spec.inner {
            while last + 1 < lines.count() && is_blank(last + 1) {
                last += 1;
            }
        }
    }
    // Vim quirk (probed): an outer paragraph that reaches the end of
    // the buffer takes the preceding blank lines instead of following
    // ones (there are none), so `dap` at EOF also deletes the blank
    // separator above the paragraph.
    if !spec.inner && !is_blank(li) && last + 1 >= lines.count() {
        while first > 0 && is_blank(first - 1) {
            first -= 1;
        }
    }
    // Counts extend over following blank-run + paragraph groups.
    for _ in 1..spec.count {
        let mut n = last + 1;
        while n < lines.count() && is_blank(n) {
            n += 1;
        }
        if n >= lines.count() {
            break;
        }
        last = n;
        while last + 1 < lines.count() && !is_blank(last + 1) {
            last += 1;
        }
        if !spec.inner {
            while last + 1 < lines.count() && is_blank(last + 1) {
                last += 1;
            }
        }
    }
    if is_blank(li) && spec.inner {
        // ip on a blank line is that line only (probed).
        return Some(TextRange::linewise(lines.start(li), lines.span_end(li)));
    }
    Some(TextRange::linewise(
        lines.start(first),
        lines.span_end(last),
    ))
}

fn sentence_object(chars: &[char], cursor: usize, spec: TextObjectSpec) -> Option<TextRange> {
    let sentences = sentence_spans(chars);
    if sentences.is_empty() {
        return None;
    }
    let mut idx = sentences
        .iter()
        .position(|&(_, end)| cursor < end)
        .unwrap_or(sentences.len() - 1);
    if spec.count > 1 {
        idx = (idx + spec.count - 1).min(sentences.len() - 1);
    }
    let (start, term_end) = sentences[idx];
    let span_end = if idx + 1 < sentences.len() {
        sentences[idx + 1].0
    } else {
        // Trailing whitespace after the last terminator belongs to
        // the sentence's outer form only up to the text end.
        let mut e = term_end;
        while e < chars.len() && (chars[e] == ' ' || chars[e] == '\t') {
            e += 1;
        }
        e
    };
    Some(TextRange::charwise(
        start,
        if spec.inner { term_end } else { span_end },
    ))
}

/// Sentence `[start, terminator_end)` spans partitioning the text:
/// a sentence starts at the first non-blank after the previous
/// terminator (a `.`/`!`/`?` followed by blank or end of text).
/// This is deliberately naive about abbreviations, like Vim.
fn sentence_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    while start < chars.len()
        && (chars[start] == ' ' || chars[start] == '\t' || chars[start] == '\n')
    {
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
            while next < chars.len()
                && (chars[next] == ' ' || chars[next] == '\t' || chars[next] == '\n')
            {
                next += 1;
            }
            start = next;
            i = next;
        } else {
            i += 1;
        }
    }
    if start < chars.len() && spans.is_empty() {
        // No terminator at all: the whole text is one sentence-ish
        // span only when the cursor logic needs it; Vim fails here.
    }
    spans
}

// ---------------------------------------------------------------------
// Small text helpers (char offsets throughout)
// ---------------------------------------------------------------------

fn slice_chars(text: &str, start: usize, end: usize) -> Vec<char> {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

fn nth_char(text: &str, pos: usize) -> Option<char> {
    text.chars().nth(pos)
}

fn splice(text: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut s: String = text.chars().take(start).collect();
    s.push_str(replacement);
    s.extend(text.chars().skip(end));
    s
}

fn forward_to(chars: &[char], from: usize, pred: impl Fn(char) -> bool) -> usize {
    let mut i = from;
    while i < chars.len() && !pred(chars[i]) {
        i += 1;
    }
    i
}

fn register_value(text: &str, start: usize, end: usize, kind: RangeKind) -> RegisterValue {
    let slice: String = slice_chars(text, start, end).iter().collect();
    match kind {
        RangeKind::Charwise => RegisterValue::charwise(slice),
        RangeKind::Linewise => RegisterValue::linewise(slice),
    }
}

fn toggle_case(ch: char) -> String {
    if ch.is_uppercase() {
        ch.to_lowercase().collect()
    } else if ch.is_lowercase() {
        ch.to_uppercase().collect()
    } else {
        ch.to_string()
    }
}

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

fn line_end_of(text: &str, line_start: usize) -> usize {
    let mut i = line_start;
    for c in text.chars().skip(line_start) {
        if c == '\n' {
            break;
        }
        i += 1;
    }
    i
}

fn last_pos_of(text: &str) -> usize {
    let len = text.chars().count();
    if len == 0 || text.ends_with('\n') {
        len
    } else {
        len - 1
    }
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

/// Clamps `pos` onto a character in its line (Normal-mode cursor
/// position): the last character of the line at most, the line
/// start on an empty line.
fn clamp_on_char(text: &str, pos: usize) -> usize {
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

/// Line table over `chars` split on `'\n'`. A trailing `'\n'` yields
/// a final empty line, like Vim's buffer lines.
struct LineTable {
    starts: Vec<usize>,
    len: usize,
}

impl LineTable {
    fn new(chars: &[char]) -> Self {
        let mut starts = vec![0usize];
        for (i, c) in chars.iter().enumerate() {
            if *c == '\n' {
                starts.push(i + 1);
            }
        }
        Self {
            starts,
            len: chars.len(),
        }
    }

    fn count(&self) -> usize {
        self.starts.len()
    }

    fn start(&self, line: usize) -> usize {
        self.starts[line.min(self.starts.len() - 1)]
    }

    /// Char offset of the line's `\n` (or text end).
    fn content_end(&self, line: usize) -> usize {
        if line + 1 < self.starts.len() {
            self.starts[line + 1] - 1
        } else {
            self.len
        }
    }

    /// End including the line break when present.
    fn span_end(&self, line: usize) -> usize {
        if line + 1 < self.starts.len() {
            self.starts[line + 1]
        } else {
            self.len
        }
    }

    fn has_break(&self, line: usize) -> bool {
        line + 1 < self.starts.len()
    }

    fn index_of(&self, pos: usize) -> usize {
        let pos = pos.min(self.len);
        // Binary search: last start <= pos.
        let mut lo = 0usize;
        let mut hi = self.starts.len();
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.starts[mid] <= pos {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::parse_motion;
    use crate::register::RegisterKind;

    fn mrange(text: &str, cursor: usize, keys: &str) -> Option<TextRange> {
        let mut ctx = MotionContext::default();
        motion_range(text, cursor, parse_motion(keys).unwrap(), &mut ctx)
    }

    fn apply(
        text: &str,
        range: TextRange,
        op: Operator,
        cursor: usize,
        indent: &str,
    ) -> OperatorOutcome {
        apply_operator(text, &range, op, cursor, indent, RangeSource::Motion)
    }

    fn applied(text: &str, out: &OperatorOutcome) -> String {
        splice(text, out.edit_start, out.edit_end, &out.replacement)
    }

    fn tobj(
        text: &str,
        cursor: usize,
        object: TextObject,
        inner: bool,
        count: usize,
    ) -> Option<TextRange> {
        text_object_range(
            text,
            cursor,
            TextObjectSpec {
                object,
                inner,
                count,
            },
        )
    }

    // -- motion ranges ------------------------------------------------

    #[test]
    fn dw_ranges_match_vim() {
        // dw from word start eats the trailing space.
        let r = mrange("hello world", 0, "w").unwrap();
        assert_eq!((r.start, r.end), (0, 6));
        // dw mid-word.
        let r = mrange("hello world", 2, "w").unwrap();
        assert_eq!((r.start, r.end), (2, 6));
        // dw on the last word behaves like de (delete to its end).
        let r = mrange("hello world", 6, "w").unwrap();
        assert_eq!((r.start, r.end), (6, 11));
        // dw that would cross the line stops at line end.
        let r = mrange("hello   \nworld", 0, "w").unwrap();
        assert_eq!((r.start, r.end), (0, 8));
        // dw from mid last word.
        let r = mrange("hello world", 8, "w").unwrap();
        assert_eq!((r.start, r.end), (8, 11));
    }

    #[test]
    fn inclusive_and_backward_ranges() {
        // de inclusive of the word-end char.
        let r = mrange("hello world", 0, "e").unwrap();
        assert_eq!((r.start, r.end), (0, 5));
        // d$ inclusive.
        let r = mrange("hello world", 2, "$").unwrap();
        assert_eq!((r.start, r.end), (2, 11));
        // db exclusive backward.
        let r = mrange("hello world", 8, "b").unwrap();
        assert_eq!((r.start, r.end), (6, 8));
        // d0 / d^ exclusive to line start / first nonblank.
        let r = mrange("  hello", 5, "0").unwrap();
        assert_eq!((r.start, r.end), (0, 5));
        let r = mrange("  hello", 5, "^").unwrap();
        assert_eq!((r.start, r.end), (2, 5));
        // df inclusive, dF exclusive.
        let r = mrange("hello", 0, "fo").unwrap();
        assert_eq!((r.start, r.end), (0, 5));
        let r = mrange("hello", 4, "Fl").unwrap();
        assert_eq!((r.start, r.end), (3, 4));
        // dt inclusive of the char before the found char, dT
        // exclusive backward to just after the found char.
        let r = mrange("hello", 0, "to").unwrap();
        assert_eq!((r.start, r.end), (0, 4));
        let r = mrange("hello", 4, "Te").unwrap();
        assert_eq!((r.start, r.end), (2, 4));
        // d% inclusive both ways.
        let r = mrange("fn(aa, bb)", 2, "%").unwrap();
        assert_eq!((r.start, r.end), (2, 10));
        let r = mrange("fn(aa, bb)", 9, "%").unwrap();
        assert_eq!((r.start, r.end), (2, 10));
    }

    #[test]
    fn linewise_motion_ranges() {
        let t = "one\ntwo\nthree";
        let r = mrange(t, 0, "j").unwrap();
        assert_eq!(r.kind, RangeKind::Linewise);
        assert_eq!((r.start, r.end), (0, 8)); // lines 1-2 incl break
        let r = mrange(t, 4, "G").unwrap();
        assert_eq!((r.start, r.end), (4, 13));
        let r = mrange(t, 4, "gg").unwrap();
        assert_eq!((r.start, r.end), (0, 8));
        let r = mrange(t, 0, "2j").unwrap();
        assert_eq!((r.start, r.end), (0, 13));
        // Failed motion -> no range.
        assert_eq!(mrange(t, 8, "j"), None);
        assert_eq!(mrange("hello", 0, "fz"), None);
    }

    #[test]
    fn doubled_operator_line_ranges() {
        let t = "one\ntwo\nthree";
        let r = linewise_range(t, 4, 2);
        assert_eq!((r.start, r.end), (4, 13));
        let r = linewise_range(t, 8, 99);
        assert_eq!((r.start, r.end), (8, 13));
    }

    // -- operator application ------------------------------------------

    #[test]
    fn delete_applies_and_registers() {
        let t = "hello world";
        let out = apply(t, mrange(t, 0, "w").unwrap(), Operator::Delete, 0, "\t");
        assert_eq!(applied(t, &out), "world");
        assert_eq!(out.register.unwrap().text, "hello ");
        assert_eq!(out.cursor, 0);
        assert!(out.changed);
    }

    #[test]
    fn dd_last_line_drops_preceding_break() {
        let t = "one\ntwo";
        let out = apply(t, linewise_range(t, 4, 1), Operator::Delete, 4, "\t");
        assert_eq!(applied(t, &out), "one");
        assert_eq!(out.register.as_ref().unwrap().text, "two\n");
        assert_eq!(out.register.as_ref().unwrap().kind, RegisterKind::Linewise);
        // Cursor on the previous line's first nonblank.
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn dd_cursor_lands_on_first_nonblank_below() {
        let t = "one\n  two\nthree";
        let out = apply(t, linewise_range(t, 0, 1), Operator::Delete, 0, "\t");
        assert_eq!(applied(t, &out), "  two\nthree");
        assert_eq!(out.cursor, 2);
    }

    #[test]
    fn cc_leaves_empty_line_and_enters_insert() {
        let t = "  hello world";
        let out = apply(t, linewise_range(t, 5, 1), Operator::Change, 5, "\t");
        assert_eq!(applied(t, &out), "");
        assert_eq!(out.cursor, 0);
        assert!(out.enters_insert);
        assert_eq!(out.register.as_ref().unwrap().text, "  hello world\n");
        assert_eq!(out.register.as_ref().unwrap().kind, RegisterKind::Linewise);
    }

    #[test]
    fn change_word_uses_end_motion() {
        // cw == ce at the state level; here ce range deletes the word
        // only, cursor at range start in insert position.
        let t = "hello world";
        let out = apply(t, mrange(t, 0, "e").unwrap(), Operator::Change, 0, "\t");
        assert_eq!(applied(t, &out), " world");
        assert_eq!(out.cursor, 0);
        assert!(out.enters_insert);
    }

    #[test]
    fn yank_moves_cursor_to_range_start() {
        let t = "hello world";
        let r = tobj(t, 8, TextObject::Word { big: false }, true, 1).unwrap();
        let out = apply(t, r, Operator::Yank, 8, "\t");
        assert_eq!(out.cursor, 6);
        assert!(!out.changed);
        assert_eq!(out.register.unwrap().text, "world");
    }

    #[test]
    fn case_operators_transform() {
        let t = "HELLO world";
        let r = mrange(t, 0, "w").unwrap();
        let out = apply(t, r, Operator::LowerCase, 0, "\t");
        assert_eq!(applied(t, &out), "hello world");
        assert_eq!(out.cursor, 0);
        let out = apply(t, r, Operator::ToggleCase, 0, "\t");
        assert_eq!(applied(t, &out), "hello world");
    }

    #[test]
    fn indent_right_and_left() {
        let t = "one\ntwo";
        let r = linewise_range(t, 0, 1);
        let out = apply(t, r, Operator::IndentRight, 0, "\t");
        assert_eq!(applied(t, &out), "\tone\ntwo");
        assert_eq!(out.cursor, 1); // first nonblank after the tab
        assert_eq!(out.register, None);

        let t = "  one";
        let out = apply(t, linewise_range(t, 0, 1), Operator::IndentLeft, 0, "    ");
        assert_eq!(applied(t, &out), "one");
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn equal_op_brace_fallback() {
        let t = "if x {\ny\n}";
        let out = apply(t, linewise_range(t, 0, 2), Operator::Equal, 0, "\t");
        assert_eq!(applied(t, &out), "if x {\n\ty\n}");
        let t = "x {\n  y\n}";
        let out = apply(t, linewise_range(t, 4, 2), Operator::Equal, 4, "\t");
        assert_eq!(applied(t, &out), "x {\n\ty\n}");
    }

    // -- text objects ---------------------------------------------------

    #[test]
    fn word_objects_match_vim() {
        let t = "hello world foo";
        let r = tobj(t, 8, TextObject::Word { big: false }, true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "world");
        let r = tobj(t, 8, TextObject::Word { big: false }, false, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "world ");
        // aw on the last word takes the leading space.
        let r = tobj(t, 14, TextObject::Word { big: false }, false, 1).unwrap();
        assert_eq!(&t[r.start..r.end], " foo");
        // aw on whitespace takes the blanks plus the following word.
        let r = tobj("hello  world", 5, TextObject::Word { big: false }, false, 1).unwrap();
        assert_eq!(&"hello  world"[r.start..r.end], "  world");
        // iw on whitespace is the blank run itself.
        let r = tobj("hello  world", 5, TextObject::Word { big: false }, true, 1).unwrap();
        assert_eq!(&"hello  world"[r.start..r.end], "  ");
        // Punctuation is its own word for iw, part of WORD for iW.
        let r = tobj("a + b", 2, TextObject::Word { big: false }, true, 1).unwrap();
        assert_eq!(&"a + b"[r.start..r.end], "+");
        let r = tobj("a+b", 1, TextObject::Word { big: true }, true, 1).unwrap();
        assert_eq!(&"a+b"[r.start..r.end], "a+b");
    }

    #[test]
    fn counted_word_objects_extend_by_runs() {
        let t = "one two three four five six";
        let iw = |n| tobj(t, 0, TextObject::Word { big: false }, true, n).unwrap();
        assert_eq!(&t[iw(1).start..iw(1).end], "one");
        assert_eq!(&t[iw(2).start..iw(2).end], "one ");
        assert_eq!(&t[iw(3).start..iw(3).end], "one two");
        assert_eq!(&t[iw(4).start..iw(4).end], "one two ");
        let aw = |n| tobj(t, 0, TextObject::Word { big: false }, false, n).unwrap();
        assert_eq!(&t[aw(1).start..aw(1).end], "one ");
        assert_eq!(&t[aw(2).start..aw(2).end], "one two ");
        assert_eq!(&t[aw(3).start..aw(3).end], "one two three ");
    }

    #[test]
    fn quote_objects_match_vim() {
        let t = "say \"hello world\" ok";
        // Cursor inside the quotes.
        let r = tobj(t, 8, TextObject::Quote('"'), true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "hello world");
        let r = tobj(t, 8, TextObject::Quote('"'), false, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "\"hello world\" ");
        // Cursor on the opening quote.
        let r = tobj(t, 4, TextObject::Quote('"'), true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "hello world");
        // Cursor before the pair on the line.
        let r = tobj(t, 0, TextObject::Quote('"'), true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "hello world");
        // Cursor after the closing quote: no pair at/after -> fail.
        assert_eq!(tobj("x \"hi\" y", 7, TextObject::Quote('"'), true, 1), None);
        // Counted: quotes included, first pair at/after.
        let t2 = "a \"one\" b \"two\" c";
        let r = tobj(t2, 2, TextObject::Quote('"'), true, 2).unwrap();
        assert_eq!(&t2[r.start..r.end], "\"one\"");
        let r = tobj(t2, 2, TextObject::Quote('"'), false, 2).unwrap();
        assert_eq!(&t2[r.start..r.end], "\"one\" ");
        // Counted from inside a pair fails (probed Vim quirk).
        assert_eq!(tobj(t2, 4, TextObject::Quote('"'), true, 2), None);
        // No quotes on the line -> fail, even if later lines have them.
        assert_eq!(
            tobj("abc\n\"hi\"", 0, TextObject::Quote('"'), true, 1),
            None
        );
    }

    #[test]
    fn bracket_objects_match_vim() {
        let t = "fn(aa, bb(cc, dd), ee)";
        let r = tobj(t, 13, TextObject::Bracket('('), true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "cc, dd");
        let r = tobj(t, 13, TextObject::Bracket('('), true, 2).unwrap();
        assert_eq!(&t[r.start..r.end], "aa, bb(cc, dd), ee");
        let r = tobj(t, 4, TextObject::Bracket('('), false, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "(aa, bb(cc, dd), ee)");
        // Cursor on the bracket itself selects its pair.
        let r = tobj(t, 10, TextObject::Bracket('('), true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "cc, dd");
        // Square brackets nest independently.
        let t2 = "x = [[1,2],[3,4]]";
        let r = tobj(t2, 7, TextObject::Bracket('['), true, 1).unwrap();
        assert_eq!(&t2[r.start..r.end], "1,2");
        // No bracket anywhere -> fail.
        assert_eq!(
            tobj("plain text", 3, TextObject::Bracket('('), true, 1),
            None
        );
        // Unmatched opener -> fail.
        assert_eq!(tobj("(a b", 0, TextObject::Bracket('('), true, 1), None);
    }

    #[test]
    fn paragraph_objects_match_vim() {
        let t = "p1l1\np1l2\n\np2l1\np2l2\n\np3";
        let ip = tobj(t, 5, TextObject::Paragraph, true, 1).unwrap();
        assert_eq!(ip.kind, RangeKind::Linewise);
        assert_eq!(&t[ip.start..ip.end], "p1l1\np1l2\n");
        let ap = tobj(t, 5, TextObject::Paragraph, false, 1).unwrap();
        assert_eq!(&t[ap.start..ap.end], "p1l1\np1l2\n\n");
        // On the blank line: ip is the blank line itself.
        let ip = tobj(t, 10, TextObject::Paragraph, true, 1).unwrap();
        assert_eq!(&t[ip.start..ip.end], "\n");
    }

    #[test]
    fn sentence_objects_match_vim() {
        let t = "One two. Three four! Five.";
        let r = tobj(t, 2, TextObject::Sentence, true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "One two.");
        let r = tobj(t, 2, TextObject::Sentence, false, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "One two. ");
        let r = tobj(t, 12, TextObject::Sentence, true, 1).unwrap();
        assert_eq!(&t[r.start..r.end], "Three four!");
    }

    // -- property tests -------------------------------------------------

    use proptest::prelude::*;

    fn arb_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just('a'),
                Just('B'),
                Just(' '),
                Just('\t'),
                Just('\n'),
                Just('('),
                Just(')'),
                Just('"'),
                Just('.'),
                Just('_'),
                Just('é'),
            ],
            0..48,
        )
        .prop_map(|v| v.into_iter().collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn operators_never_panic_and_stay_in_bounds(
            text in arb_text(),
            raw_cursor in 0..64usize,
            raw_op in 0..9usize,
            raw_obj in 0..8usize,
        ) {
            let len = text.chars().count();
            let cursor = raw_cursor.min(len);
            let op = [
                Operator::Delete, Operator::Change, Operator::Yank,
                Operator::IndentRight, Operator::IndentLeft, Operator::Equal,
                Operator::ToggleCase, Operator::LowerCase, Operator::UpperCase,
            ][raw_op % 9];
            let object = [
                TextObject::Word { big: false },
                TextObject::Word { big: true },
                TextObject::Quote('"'),
                TextObject::Bracket('('),
                TextObject::Paragraph,
                TextObject::Sentence,
                TextObject::Bracket('['),
                TextObject::Quote('\''),
            ][raw_obj % 8];
            let mut ctx = MotionContext::default();
            if let Some(spec) = parse_motion(["w", "e", "b", "$", "j", "G", "%", "}"][raw_op % 8]) {
                if let Some(range) = motion_range(&text, cursor, spec, &mut ctx) {
                    let out = apply_operator(&text, &range, op, cursor, "  ", RangeSource::Motion);
                    prop_assert!(out.edit_start <= out.edit_end && out.edit_end <= len);
                    let new_len = len - (out.edit_end - out.edit_start)
                        + out.replacement.chars().count();
                    prop_assert!(out.cursor <= new_len);
                    let _ = splice(&text, out.edit_start, out.edit_end, &out.replacement);
                }
            }
            if let Some(range) = text_object_range(&text, cursor, TextObjectSpec {
                object,
                inner: raw_obj % 2 == 0,
                count: 1 + raw_obj % 3,
            }) {
                prop_assert!(range.start <= range.end && range.end <= len);
                let out = apply_operator(&text, &range, op, cursor, "\t", RangeSource::TextObject);
                prop_assert!(out.edit_start <= out.edit_end && out.edit_end <= len);
                let new_len = len - (out.edit_end - out.edit_start)
                    + out.replacement.chars().count();
                prop_assert!(out.cursor <= new_len);
            }
            let range = linewise_range(&text, cursor, 1 + raw_obj % 4);
            let out = apply_operator(&text, &range, op, cursor, "    ", RangeSource::Doubled);
            prop_assert!(out.edit_start <= out.edit_end && out.edit_end <= len);
        }

        #[test]
        fn delete_then_undo_apply_roundtrips(
            text in arb_text(),
            raw_cursor in 0..64usize,
        ) {
            let len = text.chars().count();
            let cursor = raw_cursor.min(len);
            let Some(range) = text_object_range(&text, cursor, TextObjectSpec {
                object: TextObject::Word { big: false },
                inner: raw_obj_inner(),
                count: 1,
            }) else {
                return Ok(());
            };
            let out = apply_operator(&text, &range, Operator::Delete, cursor, "\t", RangeSource::TextObject);
            let deleted = splice(&text, out.edit_start, out.edit_end, &out.replacement);
            let restored = splice(&deleted, out.edit_start, out.edit_start, &text.chars().skip(out.edit_start).take(out.edit_end - out.edit_start).collect::<String>());
            prop_assert_eq!(restored, text);
        }
    }

    fn raw_obj_inner() -> bool {
        true
    }

    #[test]
    fn small_delete_classification() {
        let t = "hello world";
        assert!(TextRange::charwise(0, 6).is_small_delete(t));
        assert!(!TextRange::charwise(0, 11).is_small_delete("hello\nworld"));
        assert!(!TextRange::linewise(0, 6).is_small_delete(t));
    }
}
