//! Visual selections: charwise (`v`), linewise (`V`) and blockwise
//! (`<C-V>`) ranges, and applying operators over them.
//!
//! The blockwise selection is the multi-cursor surface of this crate:
//! [`VisualState::selections`] returns one char range per line, which
//! the editor maps one-to-one onto its multi-cursor `SelectionSet`
//! (the iPad shell draws one caret/selection per range). Blockwise
//! delete/change/yank operate on exactly those per-line segments, so
//! block editing and multi-cursor editing cannot drift apart.
//!
//! Semantics follow Vim 9.1 `visual` mode as probed against a real Vim:
//!
//! * Charwise visual selection includes both endpoints (the anchor and
//!   the cursor character), whether the cursor is before or after the
//!   anchor.
//! * Linewise selection covers whole lines.
//! * Blockwise selection is the rectangle between the anchor and cursor
//!   columns over the spanned lines; lines shorter than the rectangle
//!   contribute an empty segment (or, with `$`, everything to their last
//!   character). `$` in block mode stretches the rectangle to end-of-line
//!   on every line ([`VisualState::to_eol`]) until a horizontal motion
//!   clears it.
//! * Indent (`>`/`<`) in block mode shifts each selected line at the
//!   block's left column, not at column 0.
//! * `gv` reselects the last visual range: the state layer stores the
//!   [`VisualSelection`] (or its endpoints) when leaving visual mode.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::visual::{VisualKind, VisualState};
//!
//! let text = "abcd\nefgh\nijkl";
//! // Anchor at offset 0 ('a'), cursor moved to offset 7 ('g'): the
//! // block covers columns 0..=2 on lines 1-2.
//! let state = VisualState::new(VisualKind::Block, 0);
//! let sel = state.selection(text, 7);
//! let ranges: Vec<(usize, usize)> = sel.ranges.iter().map(|r| (r.start, r.end)).collect();
//! assert_eq!(ranges, vec![(0, 3), (5, 8)]);
//! ```

use crate::motion::hidden_range_containing;
use crate::operator::{
    apply_operator, change_linewise_str, expand_range_over_folds, OpRange, Operator, RangeKind,
};
use crate::register::RegisterContent;
use crate::text::*;
use std::ops::Range;

/// The shape of a visual selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualKind {
    /// `v` — characterwise, both endpoints inclusive.
    Char,
    /// `V` — whole lines.
    Line,
    /// `<C-V>` — rectangular block (see module docs).
    Block,
}

/// A live visual selection: anchor fixed, head at the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualState {
    /// Which visual mode is active.
    pub kind: VisualKind,
    /// Char offset where the selection started (the fixed end).
    pub anchor: usize,
    /// Blockwise `$`: extend the rectangle to end-of-line on each line.
    /// Set when a `LineEnd` motion lands in block mode, cleared by
    /// horizontal motions.
    pub to_eol: bool,
}

impl VisualState {
    /// Starts a selection of `kind` anchored at `anchor`.
    pub fn new(kind: VisualKind, anchor: usize) -> Self {
        Self {
            kind,
            anchor,
            to_eol: false,
        }
    }

    /// The current selection for a head (cursor) at `head` in `text`.
    pub fn selection(&self, text: &str, head: usize) -> VisualSelection {
        selection_range(text, self.anchor, head, self.kind, self.to_eol)
    }

    /// Per-line selection ranges for the editor's multi-cursor model:
    /// one range per segment — a single range for char/line visual, one
    /// range per line for blockwise. Ranges are `(start, end)` char
    /// offsets with `end` exclusive, sorted ascending, non-overlapping;
    /// empty block segments on short lines are included (start == end)
    /// so row alignment is preserved.
    pub fn selections(&self, text: &str, head: usize) -> Vec<std::ops::Range<usize>> {
        self.selection(text, head).ranges
    }
}

/// A computed visual selection over a specific text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualSelection {
    /// The visual mode that produced it.
    pub kind: VisualKind,
    /// Segment ranges (one for char/line, one per line for block).
    pub ranges: Vec<std::ops::Range<usize>>,
    /// Left column of a block selection, in chars.
    pub block_left: usize,
    /// Right column (inclusive) of a block selection, in chars.
    pub block_right: usize,
    /// Whether `$` stretched this block to end-of-line.
    pub to_eol: bool,
}

impl VisualSelection {
    /// Whether this is a blockwise selection.
    pub fn is_block(&self) -> bool {
        self.kind == VisualKind::Block
    }

    /// The single range for char/line selections, as an [`OpRange`].
    /// For block selections this is the bounding linewise range and is
    /// only meaningful for line-oriented operators; prefer
    /// [`Self::ranges`] for block work.
    pub fn op_range(&self, chars: &[char]) -> OpRange {
        match self.kind {
            VisualKind::Char => OpRange {
                start: self.ranges[0].start,
                end: self.ranges[0].end,
                kind: RangeKind::Charwise,
            },
            VisualKind::Line => OpRange {
                start: self.ranges[0].start,
                end: self.ranges[0].end,
                kind: RangeKind::Linewise,
            },
            VisualKind::Block => {
                let first_line = line_of(chars, self.ranges[0].start);
                let last_line = line_of(
                    chars,
                    self.ranges[self.ranges.len() - 1].end.saturating_sub(1),
                );
                let ranges = line_ranges(chars);
                OpRange {
                    start: ranges[first_line].0,
                    end: ranges[last_line].1,
                    kind: RangeKind::Linewise,
                }
            }
        }
    }

    /// The register payload for yank/delete/change over this selection.
    pub fn content(&self, text: &str) -> RegisterContent {
        match self.kind {
            VisualKind::Char => {
                RegisterContent::charwise(slice_char_range(text, self.ranges[0].clone()))
            }
            VisualKind::Line => {
                RegisterContent::linewise(slice_char_range(text, self.ranges[0].clone()))
            }
            VisualKind::Block => {
                let rows: Vec<String> = self
                    .ranges
                    .iter()
                    .map(|r| slice_char_range(text, r.clone()))
                    .collect();
                let width = if self.to_eol {
                    rows.iter().map(|r| r.chars().count()).max().unwrap_or(0)
                } else {
                    self.block_right + 1 - self.block_left
                };
                RegisterContent::blockwise(&rows, width)
            }
        }
    }
}

/// Computes the selection between `anchor` and `head` (both char
/// offsets) in `text`.
#[allow(clippy::single_range_in_vec_init)] // one range per segment, uniform with Block
pub fn selection_range(
    text: &str,
    anchor: usize,
    head: usize,
    kind: VisualKind,
    to_eol: bool,
) -> VisualSelection {
    let anchor = clamp_normal_cursor_str(text, anchor);
    let head = clamp_normal_cursor_str(text, head);
    match kind {
        VisualKind::Char => {
            let (lo, hi) = (anchor.min(head), anchor.max(head));
            // Clamp to the text length: on an empty buffer (or the
            // trailing empty line) `hi + 1` would exceed it, handing
            // consumers an out-of-bounds range.
            let end = (hi + 1).min(char_len(text));
            VisualSelection {
                kind,
                ranges: vec![lo..end],
                block_left: col_of_char(text, lo),
                block_right: col_of_char(text, hi),
                to_eol: false,
            }
        }
        VisualKind::Line => {
            let (lo, hi) = (line_of_char(text, anchor), line_of_char(text, head));
            let (first, last) = (lo.min(hi), lo.max(hi));
            VisualSelection {
                kind,
                ranges: vec![
                    line_range_by_index_char(text, first).0..line_range_by_index_char(text, last).1,
                ],
                block_left: 0,
                block_right: 0,
                to_eol: false,
            }
        }
        VisualKind::Block => {
            let (ca, ch) = (col_of_char(text, anchor), col_of_char(text, head));
            let (left, right) = (ca.min(ch), ca.max(ch));
            let (la, lh) = (line_of_char(text, anchor), line_of_char(text, head));
            let (first, last) = (la.min(lh), la.max(lh));
            let mut segs = Vec::new();
            for li in first..=last {
                let (ls, _) = line_range_by_index_char(text, li);
                // Content end (#626, #639): a CRLF `'\r'` is part of
                // the line terminator, not content, so a `$`-stretched
                // (or over-wide plain) segment must stop before it —
                // never swallow the `'\r'` half of a `"\r\n"` ending.
                // Short/empty lines cap at the content end, yielding
                // an empty segment there (row alignment preserved).
                let ce = line_end_char_content(text, ls);
                let start = (ls + left).min(ce);
                let end = if to_eol {
                    ce
                } else {
                    (ls + right + 1).min(ce).max(start)
                };
                segs.push(start..end);
            }
            VisualSelection {
                kind,
                ranges: segs,
                block_left: left,
                block_right: right,
                to_eol,
            }
        }
    }
}

/// Hidden logical lines inside a block selection's line span (the folds
/// covering them open before block segments materialize, `foldopen=block`
/// in `docs/vim-folds.md` §4.5).
pub(crate) fn block_span_hidden_lines(
    text: &str,
    anchor: usize,
    head: usize,
    hidden: &[Range<usize>],
) -> Vec<usize> {
    if hidden.is_empty() {
        return Vec::new();
    }
    let (la, lh) = (line_of_char(text, anchor), line_of_char(text, head));
    let (first, last) = (la.min(lh), la.max(lh));
    let mut out = Vec::new();
    for line in first..=last {
        if hidden_range_containing(hidden, line).is_some() {
            out.push(line);
        }
    }
    out
}

/// Expands a char/line visual selection over every closed fold it touches
/// to a linewise selection covering the whole fold(s) (§4.5). Block
/// selections are opened instead and returned unchanged here.
#[allow(clippy::single_range_in_vec_init)] // one range per selection, like selection_range
pub(crate) fn expand_visual_selection_over_folds(
    text: &str,
    sel: &VisualSelection,
    hidden: &[Range<usize>],
) -> VisualSelection {
    if hidden.is_empty() || sel.is_block() || sel.ranges.is_empty() {
        return sel.clone();
    }
    let base = OpRange {
        start: sel.ranges[0].start,
        end: sel.ranges[0].end,
        kind: if sel.kind == VisualKind::Line {
            RangeKind::Linewise
        } else {
            RangeKind::Charwise
        },
    };
    let expanded = expand_range_over_folds(text, base, hidden);
    if expanded == base {
        return sel.clone();
    }
    VisualSelection {
        kind: VisualKind::Line,
        ranges: vec![expanded.start..expanded.end],
        block_left: 0,
        block_right: 0,
        to_eol: false,
    }
}

/// The result of applying an operator to a visual selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualOutcome {
    /// New buffer text.
    pub text: String,
    /// New cursor (char offset).
    pub cursor: usize,
    /// Register payload for delete/change/yank.
    pub content: Option<RegisterContent>,
    /// Whether Insert mode follows (`c` over a selection).
    pub enter_insert: bool,
    /// Whether the text changed.
    pub changed: bool,
}

/// Applies `op` to every segment of `sel` (bottom-up, so offsets stay
/// valid). For char/line selections this delegates to
/// [`apply_operator`]; for block selections each per-line segment is
/// operated on — which is exactly the multi-cursor edit the editor
/// performs for the same ranges.
pub fn apply_visual_operator(
    text: &str,
    sel: &VisualSelection,
    op: Operator,
    shiftwidth: usize,
) -> VisualOutcome {
    if !sel.is_block() {
        // Char/line selections carry their range directly; only the
        // block form needs the line table (handled below) (#339).
        let range = OpRange {
            start: sel.ranges[0].start,
            end: sel.ranges[0].end,
            kind: if sel.kind == VisualKind::Line {
                RangeKind::Linewise
            } else {
                RangeKind::Charwise
            },
        };
        if op == Operator::Change && range.kind == RangeKind::Linewise {
            let content = sel.content(text);
            let mut owned = text.to_string();
            let cur = change_linewise_str(&mut owned, range);
            return VisualOutcome {
                text: owned,
                cursor: cur,
                content: Some(content),
                enter_insert: true,
                changed: true,
            };
        }
        let out = apply_operator(text, range.start, op, range, shiftwidth);
        return VisualOutcome {
            text: out.text,
            cursor: out.cursor,
            content: out.content,
            enter_insert: out.enter_insert,
            changed: out.changed,
        };
    }

    // Blockwise: gather content first (offsets shift as we edit).
    let content = match op {
        Operator::Delete | Operator::Change | Operator::Yank => Some(sel.content(text)),
        _ => None,
    };
    let mut owned = text.to_string();
    let mut changed = false;
    match op {
        Operator::Yank => VisualOutcome {
            text: text.to_string(),
            cursor: sel.ranges[0].start,
            content,
            enter_insert: false,
            changed: false,
        },
        Operator::Delete | Operator::Change => {
            for seg in sel.ranges.iter().rev() {
                if seg.start < seg.end {
                    let len = char_len(&owned);
                    let s = seg.start.min(len);
                    let e = seg.end.min(len).max(s);
                    let bs = byte_of_char(&owned, s);
                    let be = byte_of_char(&owned, e);
                    owned.drain(bs..be);
                    changed = true;
                }
            }
            // Cursor at the block's top-left segment start (clamped):
            // for `c`, Insert begins there; for `d`, Normal rests there.
            let len = char_len(&owned);
            let top_line = line_of_char(&owned, sel.ranges[0].start.min(len));
            let (ls, le) = line_range_by_index_char(&owned, top_line);
            let cursor = clamp_normal_cursor_str(
                &owned,
                (ls + sel.block_left).min(le.max(ls + sel.block_left).min(len)),
            );
            VisualOutcome {
                text: owned,
                cursor,
                content,
                enter_insert: op == Operator::Change,
                changed,
            }
        }
        Operator::IndentRight | Operator::IndentLeft => {
            let sw = shiftwidth.max(1);
            for seg in sel.ranges.iter().rev() {
                let ls = line_start_char(&owned, seg.start);
                let at = ls + sel.block_left;
                // Content end (#639): padding a short CRLF line in a
                // `$` block inserts before the `'\r'`, never inside
                // the `"\r\n"` terminator.
                let ce = line_end_char_content(&owned, seg.start);
                if at > ce && !sel.ranges.is_empty() {
                    // Line shorter than the block column: Vim pads only
                    // in `$` blocks; plain blocks leave it alone.
                    if !sel.to_eol {
                        continue;
                    }
                }
                if op == Operator::IndentRight {
                    let indent = " ".repeat(sw);
                    let atb = byte_of_char(&owned, at.min(ce));
                    owned.insert_str(atb, &indent);
                    changed = true;
                } else {
                    let le = ce;
                    let mut cols = 0usize;
                    let mut end = at;
                    while end < le && cols < sw {
                        match char_at(&owned, end) {
                            Some(' ') => {
                                cols += 1;
                                end += 1;
                            }
                            Some('\t') => {
                                cols += sw;
                                end += 1;
                            }
                            _ => break,
                        }
                    }
                    if end > at {
                        let bs = byte_of_char(&owned, at);
                        let be = byte_of_char(&owned, end);
                        owned.drain(bs..be);
                        changed = true;
                    }
                }
            }
            let cursor = clamp_normal_cursor_str(&owned, sel.ranges[0].start);
            VisualOutcome {
                text: owned,
                cursor,
                content: None,
                enter_insert: false,
                changed,
            }
        }
        Operator::Lowercase | Operator::Uppercase | Operator::ToggleCase => {
            for seg in sel.ranges.iter() {
                // Case mapping preserves char counts, so later segment
                // char offsets stay valid as byte lengths change.
                let len = char_len(&owned);
                let s = seg.start.min(len);
                let e = seg.end.min(len).max(s);
                if s < e {
                    let bs = byte_of_char(&owned, s);
                    let be = byte_of_char(&owned, e);
                    let mapped: String = owned[bs..be].chars().map(|c| map_case(c, op)).collect();
                    owned.replace_range(bs..be, &mapped);
                    changed = true;
                }
            }
            let cursor = clamp_normal_cursor_str(&owned, sel.ranges[0].start);
            VisualOutcome {
                text: owned,
                cursor,
                content: None,
                enter_insert: false,
                changed,
            }
        }
        Operator::Format | Operator::Equal => {
            // No engine-side change (#529, #631): the state layer
            // emits `lsp.format` instead of routing visual `gq`/`=`
            // here, but keep the pure layer total.
            VisualOutcome {
                text: text.to_string(),
                cursor: sel.ranges[0].start,
                content: None,
                enter_insert: false,
                changed: false,
            }
        }
    }
}

fn map_case(c: char, op: Operator) -> char {
    match op {
        Operator::Lowercase => c.to_lowercase().next().unwrap_or(c),
        Operator::Uppercase => c.to_uppercase().next().unwrap_or(c),
        Operator::ToggleCase => {
            if c.is_lowercase() {
                c.to_uppercase().next().unwrap_or(c)
            } else if c.is_uppercase() {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                c
            }
        }
        _ => c,
    }
}

/// Builds the blockwise register for a selection — the payload a block
/// yank/delete stores (rows joined in [`RegisterContent::blockwise`]).
pub fn block_register(text: &str, sel: &VisualSelection) -> RegisterContent {
    debug_assert!(sel.is_block());
    sel.content(text)
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn expand_visual_selection_over_folds_and_block_span() {
        let text = "HEADER\nhidden\ntail";
        let hidden = [1usize..2];
        // Charwise selection on the header expands to a linewise fold span.
        let sel = selection_range(text, 0, 1, VisualKind::Char, false);
        let expanded = expand_visual_selection_over_folds(text, &sel, &hidden);
        assert_eq!(expanded.kind, VisualKind::Line);
        assert_eq!(expanded.ranges, vec![0.."HEADER\nhidden".len()]);
        // Empty hidden_lines leaves the selection unchanged.
        assert_eq!(expand_visual_selection_over_folds(text, &sel, &[]), sel);
        // Block visual: hidden line in the line span is reported so the
        // state layer can open its fold first.
        assert_eq!(
            block_span_hidden_lines(text, 0, "HEADER\nhidden\ntail".len(), &hidden),
            vec![1]
        );
        assert!(block_span_hidden_lines(text, 0, 6, &hidden).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::register::RegisterKind;

    #[test]
    fn char_selection_inclusive_both_directions() {
        let sel = selection_range("hello world", 2, 4, VisualKind::Char, false);
        assert_eq!(sel.ranges, vec![2..5]);
        let sel = selection_range("hello world", 4, 2, VisualKind::Char, false);
        assert_eq!(sel.ranges, vec![2..5]);
    }

    #[test]
    fn line_selection_whole_lines() {
        let sel = selection_range("one\ntwo\nthree", 5, 1, VisualKind::Line, false);
        assert_eq!(sel.ranges, vec![0..7]);
    }

    #[test]
    fn block_selection_per_line_ranges() {
        let text = "abcd\nefgh\nijkl";
        let state = VisualState::new(VisualKind::Block, 0);
        let sel = state.selection(text, 7); // line 2, col 2 ('g')
        assert_eq!(sel.ranges, vec![0..3, 5..8]);
        // Short line inside the block contributes an empty segment.
        let sel = selection_range("abcd\ne\nijkl", 0, 9, VisualKind::Block, false);
        assert_eq!(sel.ranges, vec![0..3, 5..6, 7..10]);
    }

    #[test]
    fn block_to_eol_stretches_each_line() {
        let sel = selection_range("a\nabcd\nab", 0, 7, VisualKind::Block, true);
        assert_eq!(sel.ranges, vec![0..1, 2..6, 7..9]);
    }

    #[test]
    fn block_to_eol_crlf_uses_content_ends() {
        // #626/#639: a `$`-stretched block over CRLF lines stops at
        // each content end (before the `'\r'`), never swallowing
        // half of the `"\r\n"` terminator.
        let text = "abc\r\ndefgh\r\nij";
        let sel = selection_range(text, 1, 13, VisualKind::Block, true);
        assert_eq!(sel.ranges, vec![1..3, 6..10, 13..14]);
        let out = apply_visual_operator(text, &sel, Operator::Delete, 4);
        assert_eq!(out.text, "a\r\nd\r\ni");
        let content = out.content.unwrap();
        assert_eq!(content.kind, RegisterKind::Blockwise { width: 4 });
        assert_eq!(content.text, "bc\nefgh\nj");
        // A plain (non-`$`) block wider than a short CRLF line also
        // stops at its content end instead of including the `'\r'`.
        let sel = selection_range("a\r\nabcd", 0, 6, VisualKind::Block, false);
        assert_eq!(sel.ranges, vec![0..1, 3..7]);
    }

    #[test]
    fn block_delete_and_yank_content() {
        let text = "abcd\nefgh\nijkl";
        let sel = selection_range(text, 0, 7, VisualKind::Block, false);
        let out = apply_visual_operator(text, &sel, Operator::Delete, 4);
        assert_eq!(out.text, "d\nh\nijkl");
        let content = out.content.unwrap();
        assert_eq!(content.kind, RegisterKind::Blockwise { width: 3 });
        assert_eq!(content.text, "abc\nefg");
        let out = apply_visual_operator(text, &sel, Operator::Yank, 4);
        assert_eq!(out.text, text);
    }

    #[test]
    fn block_indent_at_left_column() {
        let text = "abcd\nefgh";
        let sel = selection_range(text, 2, 7, VisualKind::Block, false);
        let out = apply_visual_operator(text, &sel, Operator::IndentRight, 2);
        assert_eq!(out.text, "ab  cd\nef  gh");
    }

    #[test]
    fn visual_line_delete_content() {
        let text = "one\ntwo\nthree";
        let sel = selection_range(text, 0, 5, VisualKind::Line, false);
        let out = apply_visual_operator(text, &sel, Operator::Delete, 4);
        assert_eq!(out.text, "three");
        assert_eq!(out.content.unwrap().kind, RegisterKind::Linewise);
    }

    #[test]
    fn char_selection_on_empty_buffer_is_empty_range() {
        // Regression (#251): the char range was `0..1` on an empty
        // buffer, which panicked downstream (`do_visual_put` slicing
        // `chars[0..1]`) and handed an out-of-bounds range to the
        // editor layer via `visual_selections()`.
        let sel = selection_range("", 0, 0, VisualKind::Char, false);
        assert_eq!(sel.ranges, vec![0..0]);
        assert_eq!(sel.content("").text, "");
        let out = apply_visual_operator("", &sel, Operator::Delete, 4);
        assert_eq!(out.text, "");
    }

    #[test]
    fn char_selection_on_trailing_empty_line_clamps_to_len() {
        // Regression (#251): the virtual empty line after a trailing
        // newline sits at offset `len`; its char range clamped to
        // `len..len` instead of `len..len + 1`.
        let sel = selection_range("abc\n", 4, 4, VisualKind::Char, false);
        assert_eq!(sel.ranges, vec![4..4]);
        let out = apply_visual_operator("abc\n", &sel, Operator::Delete, 4);
        assert_eq!(out.text, "abc\n");
        // A selection spanning into the trailing empty line also
        // stops at `len`.
        let sel = selection_range("abc\n", 0, 4, VisualKind::Char, false);
        assert_eq!(sel.ranges, vec![0..4]);
    }

    #[test]
    fn visual_equal_is_format_noop() {
        // Issue #631: Visual `=` (block included) formats via
        // `lsp.format` at the state layer; the pure layer changes
        // no text and never copies the line above's indent.
        let text = "void f() {\n        x=1;\n        y=2;\n}";
        let sel = selection_range(text, 19, 28, VisualKind::Line, false);
        let out = apply_visual_operator(text, &sel, Operator::Equal, 4);
        assert_eq!(out.text, text);
        assert!(!out.changed);
        let sel = selection_range(text, 11, 30, VisualKind::Block, false);
        let out = apply_visual_operator(text, &sel, Operator::Equal, 4);
        assert_eq!(out.text, text);
        assert!(!out.changed);
    }

    #[test]
    fn visual_char_delete_inclusive() {
        let text = "hello world";
        let sel = selection_range(text, 0, 2, VisualKind::Char, false);
        let out = apply_visual_operator(text, &sel, Operator::Delete, 4);
        assert_eq!(out.text, "lo world");
        assert_eq!(out.content.unwrap().text, "hel");
    }
}
