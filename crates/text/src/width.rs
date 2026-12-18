//! Unicode display widths and grapheme-aware column mapping.
//!
//! Editors do not lay out text in bytes or scalars: the caret moves in
//! *display columns*, and one column cell may hold a wide CJK glyph, an emoji
//! ZWJ sequence, or a base character carrying combining marks. This module is
//! the single implementation of that mapping for Kestrel. Everything is
//! computed over extended grapheme clusters (`unicode-segmentation`) with
//! per-cluster widths from `unicode-width`, which correctly measures emoji
//! ZWJ sequences, regional-indicator flags, skin-tone modifiers and
//! variation-selector sequences as one wide glyph.
//!
//! # Tabs and control characters
//!
//! Tabs have no intrinsic width: in the line-based functions a tab advances
//! the column to the next multiple of `tab_width`, so the width of a tab
//! depends on the column at which it occurs. A `tab_width` of 0 is treated
//! as 1 (preserving the original placeholder's behaviour). All-control
//! grapheme clusters (including `"\r\n"`) have width 0 in all functions;
//! `grapheme_width` therefore reports 0 for a lone tab.
//!
//! # Snap semantics
//!
//! Caret positions can only rest on grapheme boundaries:
//!
//! - [`char_offset_to_column`] / [`byte_offset_to_column`]: an offset inside
//!   a grapheme cluster reports the column of the cluster's first cell.
//! - [`column_to_char_offset`] / [`column_to_byte_offset`]: a column inside a
//!   wide grapheme's span (or inside a tab's expansion) reports the offset of
//!   the grapheme that owns that span (snap left). Zero-width graphemes own
//!   no cells, so a column lookup skips over them; consequently the
//!   column→char→column round trip is exact for every grapheme boundary, but
//!   char→column→char is exact only at boundaries of graphemes with width
//!   greater than zero (plus end-of-line, which always round-trips).
//!
//! Offsets past the end of the line clamp to the end: char/byte lookups
//! return the total width, column lookups return the char/byte count.
//!
//! # Performance
//!
//! [`display_columns`] has an ASCII fast path (most source lines are ASCII);
//! all functions are allocation-free single passes over the line.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Effective tab width: 0 is treated as 1.
#[inline]
fn eff_tab_width(tab_width: usize) -> usize {
    tab_width.max(1)
}

/// `(width, byte_len)` of the ASCII grapheme cluster at `bytes[i]`:
/// a CRLF pair is one zero-width cluster of 2 bytes, other controls
/// are zero-width singles, tabs pad to the next stop, and printable
/// ASCII is one column per byte. Mirrors what the grapheme path
/// computes cluster by cluster for ASCII input.
#[inline]
fn ascii_cluster(bytes: &[u8], i: usize, column: usize, tab_width: usize) -> (usize, usize) {
    match bytes[i] {
        b'\r' if bytes.get(i + 1) == Some(&b'\n') => (0, 2),
        b'\t' => (tab_width - column % tab_width, 1),
        0x00..=0x1f | 0x7f => (0, 1),
        _ => (1, 1),
    }
}

/// Width in columns of a single grapheme cluster that is not a tab.
#[inline]
fn cluster_width(grapheme: &str, column: usize, tab_width: usize) -> usize {
    if grapheme == "\t" {
        // Advance to the next tab stop.
        tab_width - column % tab_width
    } else {
        grapheme_width(grapheme)
    }
}

/// Display width in columns of one extended grapheme cluster.
///
/// Combining marks add no width (`"e\u{301}"` is 1), an emoji ZWJ sequence is
/// one wide glyph (`"👨‍👩‍👧‍👦"` is 2), a regional-indicator flag is 2, and a
/// skin-tone-modified emoji is 2. All-control clusters — including a lone tab
/// and `"\r\n"` — have width 0: tabs are expanded against tab stops by the
/// line-based functions instead of having an intrinsic width.
///
/// ```
/// use kestrel_text::width::grapheme_width;
///
/// assert_eq!(grapheme_width("a"), 1);
/// assert_eq!(grapheme_width("中"), 2);
/// assert_eq!(grapheme_width("e\u{301}"), 1);
/// assert_eq!(grapheme_width("👨‍👩‍👧‍👦"), 2);
/// assert_eq!(grapheme_width("\t"), 0);
/// ```
#[must_use]
pub fn grapheme_width(grapheme: &str) -> usize {
    // A cluster made only of control characters (C0/C1/DEL — in practice a
    // lone control char or "\r\n") renders as nothing. Multi-byte UTF-8 lead
    // bytes are >= 0xC2, so this also rejects them via `is_control` on the
    // decoded char only when every char is a control.
    if grapheme.chars().all(char::is_control) {
        return 0;
    }
    UnicodeWidthStr::width(grapheme)
}

/// Display width in columns of a single scalar value, measured exactly as
/// [`grapheme_width`] measures a one-scalar grapheme.
///
/// This is the per-character entry point for callers whose API is
/// scalar-based (the wrap providers in [`crate::wrap`]): a wide CJK or
/// emoji scalar is 2, a combining mark or control scalar (including
/// `'\t'`, whose line-based advance is a tab stop, not an intrinsic
/// width) is 0, and ordinary scalars are 1. Multi-scalar graphemes
/// measured scalar-by-scalar can sum to more than [`grapheme_width`] of
/// the whole cluster (a ZWJ sequence's scalars are each wide); callers
/// that need cluster-exact widths should segment graphemes and call
/// [`grapheme_width`] per cluster, as the shaper does.
///
/// ```
/// use kestrel_text::width::char_grapheme_width;
///
/// assert_eq!(char_grapheme_width('a'), 1);
/// assert_eq!(char_grapheme_width('中'), 2);
/// assert_eq!(char_grapheme_width('\u{301}'), 0);
/// assert_eq!(char_grapheme_width('\t'), 0);
/// ```
#[must_use]
pub fn char_grapheme_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    grapheme_width(ch.encode_utf8(&mut buf))
}

/// Total display width of `line` in columns, expanding tabs to `tab_width`
/// stops.
///
/// Wide CJK glyphs and emoji count 2, combining marks and other zero-width
/// characters count 0, and control characters (including a trailing `"\r"`)
/// count 0. Runs an allocation-free ASCII fast path when the line is pure
/// ASCII. The result saturates at `usize::MAX` rather than overflowing for
/// absurd tab widths.
///
/// ```
/// use kestrel_text::width::display_columns;
///
/// assert_eq!(display_columns("abc", 4), 3);
/// assert_eq!(display_columns("a中b", 4), 4);
/// assert_eq!(display_columns("e\u{301}", 4), 1);
/// assert_eq!(display_columns("\tx", 4), 5);
/// ```
#[must_use]
pub fn display_columns(line: &str, tab_width: usize) -> usize {
    let tab_width = eff_tab_width(tab_width);
    if line.is_ascii() {
        let mut col = 0usize;
        for byte in line.bytes() {
            col = match byte {
                b'\t' => col.saturating_add(tab_width - col % tab_width),
                0x00..=0x1f | 0x7f => col,
                _ => col.saturating_add(1),
            };
        }
        return col;
    }
    let mut col = 0usize;
    for grapheme in line.graphemes(true) {
        col = col.saturating_add(cluster_width(grapheme, col, tab_width));
    }
    col
}

/// Column at which the grapheme containing char offset `char_offset` starts.
///
/// `char_offset` counts Unicode scalar values. An offset in the middle of a
/// grapheme cluster snaps to the cluster's first column; an offset at or past
/// the end of the line returns [`display_columns`].
///
/// ```
/// use kestrel_text::width::char_offset_to_column;
///
/// // "a中b": 'a' is char 0 at column 0, '中' is char 1 at column 1,
/// // 'b' is char 2 at column 3, end of line is char 3 at column 4.
/// assert_eq!(char_offset_to_column("a中b", 2, 4), 3);
/// assert_eq!(char_offset_to_column("a中b", 3, 4), 4);
/// ```
#[must_use]
pub fn char_offset_to_column(line: &str, char_offset: usize, tab_width: usize) -> usize {
    let tab_width = eff_tab_width(tab_width);
    if line.is_ascii() {
        let bytes = line.as_bytes();
        let (mut col, mut ch, mut i) = (0usize, 0usize, 0usize);
        while i < bytes.len() {
            let (w, n) = ascii_cluster(bytes, i, col, tab_width);
            if char_offset < ch + n {
                return col;
            }
            col = col.saturating_add(w);
            ch += n;
            i += n;
        }
        return col;
    }
    let mut col = 0usize;
    let mut ch = 0usize;
    for grapheme in line.graphemes(true) {
        let n_chars = grapheme.chars().count();
        if char_offset < ch + n_chars {
            return col;
        }
        col = col.saturating_add(cluster_width(grapheme, col, tab_width));
        ch += n_chars;
    }
    col
}

/// Char offset of the grapheme whose column span contains `column`.
///
/// This is the inverse of [`char_offset_to_column`]: a column in the second
/// cell of a wide grapheme, or inside a tab expansion, snaps left to the
/// grapheme owning that span. A column at or past the end of the line returns
/// the char count of the line.
///
/// ```
/// use kestrel_text::width::column_to_char_offset;
///
/// assert_eq!(column_to_char_offset("a中b", 1, 4), 1); // start of 中
/// assert_eq!(column_to_char_offset("a中b", 2, 4), 1); // inside 中, snaps left
/// assert_eq!(column_to_char_offset("a中b", 3, 4), 2); // start of 'b'
/// ```
#[must_use]
pub fn column_to_char_offset(line: &str, column: usize, tab_width: usize) -> usize {
    let tab_width = eff_tab_width(tab_width);
    if line.is_ascii() {
        let bytes = line.as_bytes();
        let (mut col, mut ch, mut i) = (0usize, 0usize, 0usize);
        while i < bytes.len() {
            let (w, n) = ascii_cluster(bytes, i, col, tab_width);
            if column < col.saturating_add(w) {
                return ch;
            }
            col = col.saturating_add(w);
            ch += n;
            i += n;
        }
        return ch;
    }
    let mut col = 0usize;
    let mut ch = 0usize;
    for grapheme in line.graphemes(true) {
        let width = cluster_width(grapheme, col, tab_width);
        if column < col.saturating_add(width) {
            return ch;
        }
        col = col.saturating_add(width);
        ch += grapheme.chars().count();
    }
    ch
}

/// Column at which the grapheme containing byte offset `byte_offset` starts.
///
/// An offset in the middle of a grapheme cluster — including in the middle
/// of a multi-byte scalar — snaps to the cluster's first column; an offset
/// at or past the end of the line returns [`display_columns`]. Never panics
/// on non-boundary offsets.
///
/// ```
/// use kestrel_text::width::byte_offset_to_column;
///
/// // '中' occupies bytes 1..4 and columns 1..3.
/// assert_eq!(byte_offset_to_column("a中b", 2, 4), 1);
/// assert_eq!(byte_offset_to_column("a中b", 4, 4), 3);
/// ```
#[must_use]
pub fn byte_offset_to_column(line: &str, byte_offset: usize, tab_width: usize) -> usize {
    let tab_width = eff_tab_width(tab_width);
    if line.is_ascii() {
        let bytes = line.as_bytes();
        let (mut col, mut i) = (0usize, 0usize);
        while i < bytes.len() {
            let (w, n) = ascii_cluster(bytes, i, col, tab_width);
            if byte_offset < i + n {
                return col;
            }
            col = col.saturating_add(w);
            i += n;
        }
        return col;
    }
    let mut col = 0usize;
    for (byte_idx, grapheme) in line.grapheme_indices(true) {
        if byte_offset < byte_idx + grapheme.len() {
            return col;
        }
        col = col.saturating_add(cluster_width(grapheme, col, tab_width));
    }
    col
}

/// Byte offset of the grapheme whose column span contains `column`.
///
/// The inverse of [`byte_offset_to_column`], with the same snap-left rule as
/// [`column_to_char_offset`]. A column at or past the end of the line returns
/// `line.len()`.
///
/// ```
/// use kestrel_text::width::column_to_byte_offset;
///
/// assert_eq!(column_to_byte_offset("a中b", 2, 4), 1); // inside 中, snaps left
/// assert_eq!(column_to_byte_offset("a中b", 3, 4), 4); // start of 'b'
/// ```
#[must_use]
pub fn column_to_byte_offset(line: &str, column: usize, tab_width: usize) -> usize {
    let tab_width = eff_tab_width(tab_width);
    if line.is_ascii() {
        let bytes = line.as_bytes();
        let (mut col, mut i) = (0usize, 0usize);
        while i < bytes.len() {
            let (w, n) = ascii_cluster(bytes, i, col, tab_width);
            if column < col.saturating_add(w) {
                return i;
            }
            col = col.saturating_add(w);
            i += n;
        }
        return line.len();
    }
    let mut col = 0usize;
    for (byte_idx, grapheme) in line.grapheme_indices(true) {
        let width = cluster_width(grapheme, col, tab_width);
        if column < col.saturating_add(width) {
            return byte_idx;
        }
        col = col.saturating_add(width);
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;

    #[test]
    fn ascii_and_tabs() {
        assert_eq!(display_columns("abc", 4), 3);
        assert_eq!(display_columns("", 4), 0);
        assert_eq!(display_columns("\tx", 4), 5);
        assert_eq!(display_columns("ab\tx", 4), 5);
        assert_eq!(display_columns("abcd\tx", 4), 9);
        assert_eq!(display_columns("a\tb\tc", 4), 9);
        // tab_width 0 behaves as 1 (original placeholder semantics).
        assert_eq!(display_columns("\tx", 0), 2);
        assert_eq!(display_columns("\tx", 1), 2);
    }

    #[test]
    fn cjk_is_wide() {
        assert_eq!(display_columns("中文", 4), 4);
        assert_eq!(display_columns("a中b", 4), 4);
        assert_eq!(grapheme_width("中"), 2);
        assert_eq!(grapheme_width("가"), 2);
        assert_eq!(grapheme_width("가"), 2);
    }

    #[test]
    fn combining_marks_are_zero_width() {
        assert_eq!(display_columns("e\u{301}", 4), 1);
        assert_eq!(display_columns("\u{e9}", 4), 1);
        assert_eq!(display_columns("a\u{20dd}", 4), 1);
        assert_eq!(display_columns("\u{301}", 4), 0);
        assert_eq!(grapheme_width("\u{301}"), 0);
        assert_eq!(display_columns("ب\u{064b}", 4), 1);
    }

    #[test]
    fn emoji_sequences_are_one_wide_glyph() {
        assert_eq!(display_columns("👨‍👩‍👧‍👦", 4), 2);
        assert_eq!(display_columns("👩‍💻", 4), 2);
        assert_eq!(display_columns("🧑🏽‍💻", 4), 2);
        assert_eq!(display_columns("👋🏽", 4), 2);
        assert_eq!(display_columns("🏳️‍🌈", 4), 2);
        assert_eq!(display_columns("👁️‍🗨️", 4), 2);
        assert_eq!(display_columns("👍", 4), 2);
        assert_eq!(grapheme_width("👨‍👩‍👧‍👦"), 2);
    }

    #[test]
    fn flags_and_presentation_sequences() {
        assert_eq!(display_columns("🇺🇸", 4), 2);
        assert_eq!(display_columns("🇺🇸🇨🇦", 4), 4);
        assert_eq!(display_columns("🇺", 4), 1);
        assert_eq!(display_columns("❤️", 4), 2);
        assert_eq!(display_columns("❤", 4), 1);
        assert_eq!(display_columns("☀️", 4), 2);
        assert_eq!(display_columns("©️", 4), 2);
        assert_eq!(display_columns("1️⃣", 4), 2);
        assert_eq!(display_columns("⌚", 4), 2);
    }

    #[test]
    fn zero_width_and_control_clusters() {
        assert_eq!(display_columns("a\u{200b}b", 4), 2);
        assert_eq!(display_columns("a\u{200d}b", 8), 2);
        assert_eq!(display_columns("a\0b", 4), 2);
        assert_eq!(display_columns("é\0x", 4), 2);
        assert_eq!(grapheme_width("\t"), 0);
        assert_eq!(grapheme_width("\r\n"), 0);
        assert_eq!(grapheme_width(""), 0);
        assert_eq!(display_columns("a\r\nb", 4), 2);
    }

    #[test]
    fn char_offset_to_column_snaps_to_grapheme_start() {
        // "a中b": chars 0,1,2; columns 0,1,3.
        assert_eq!(char_offset_to_column("a中b", 0, 4), 0);
        assert_eq!(char_offset_to_column("a中b", 1, 4), 1);
        assert_eq!(char_offset_to_column("a中b", 2, 4), 3);
        assert_eq!(char_offset_to_column("a中b", 3, 4), 4);
        assert_eq!(char_offset_to_column("a中b", 99, 4), 4);
        // Inside a combining sequence.
        assert_eq!(char_offset_to_column("e\u{301}x", 1, 4), 0);
        assert_eq!(char_offset_to_column("e\u{301}x", 2, 4), 1);
        // Inside a ZWJ emoji: 7 chars, one grapheme, width 2.
        assert_eq!(char_offset_to_column("👨‍👩‍👧‍👦x", 1, 4), 0);
        assert_eq!(char_offset_to_column("👨‍👩‍👧‍👦x", 7, 4), 2);
        assert_eq!(char_offset_to_column("👨‍👩‍👧‍👦x", 8, 4), 3);
        // Tabs: "a\tb" -> a@0, tab@1, b@4.
        assert_eq!(char_offset_to_column("a\tb", 1, 4), 1);
        assert_eq!(char_offset_to_column("a\tb", 2, 4), 4);
        assert_eq!(char_offset_to_column("a\tb", 3, 4), 5);
        assert_eq!(char_offset_to_column("", 0, 4), 0);
        assert_eq!(char_offset_to_column("", 5, 4), 0);
    }

    #[test]
    fn column_to_char_offset_snaps_left() {
        assert_eq!(column_to_char_offset("a中b", 0, 4), 0);
        assert_eq!(column_to_char_offset("a中b", 1, 4), 1);
        assert_eq!(column_to_char_offset("a中b", 2, 4), 1);
        assert_eq!(column_to_char_offset("a中b", 3, 4), 2);
        assert_eq!(column_to_char_offset("a中b", 4, 4), 3);
        assert_eq!(column_to_char_offset("a中b", 99, 4), 3);
        // Inside a tab expansion snaps to the tab.
        assert_eq!(column_to_char_offset("a\tb", 1, 4), 1);
        assert_eq!(column_to_char_offset("a\tb", 2, 4), 1);
        assert_eq!(column_to_char_offset("a\tb", 3, 4), 1);
        assert_eq!(column_to_char_offset("a\tb", 4, 4), 2);
        // Inside a wide emoji snaps to the grapheme start (char 0).
        assert_eq!(column_to_char_offset("👨‍👩‍👧‍👦x", 1, 4), 0);
        assert_eq!(column_to_char_offset("👨‍👩‍👧‍👦x", 2, 4), 7);
        assert_eq!(column_to_char_offset("", 3, 4), 0);
    }

    #[test]
    fn zero_width_graphemes_are_skipped_by_column_lookup() {
        // "a\u{200b}b": ZWSP is char 1 at column 1, sharing it with 'b'.
        assert_eq!(char_offset_to_column("a\u{200b}b", 1, 4), 1);
        assert_eq!(char_offset_to_column("a\u{200b}b", 2, 4), 1);
        assert_eq!(column_to_char_offset("a\u{200b}b", 1, 4), 2);
        // CRLF cluster (chars 1..3) is zero-width.
        assert_eq!(char_offset_to_column("a\r\nb", 2, 4), 1);
        assert_eq!(column_to_char_offset("a\r\nb", 1, 4), 3);
        // Trailing zero-width grapheme: end column maps to char count.
        assert_eq!(column_to_char_offset("ab\u{200b}", 2, 4), 3);
    }

    #[test]
    fn byte_offset_mapping() {
        // "a中b": bytes a=0, 中=1..4, b=4.
        assert_eq!(byte_offset_to_column("a中b", 0, 4), 0);
        assert_eq!(byte_offset_to_column("a中b", 1, 4), 1);
        assert_eq!(byte_offset_to_column("a中b", 2, 4), 1);
        assert_eq!(byte_offset_to_column("a中b", 3, 4), 1);
        assert_eq!(byte_offset_to_column("a中b", 4, 4), 3);
        assert_eq!(byte_offset_to_column("a中b", 5, 4), 4);
        assert_eq!(byte_offset_to_column("a中b", 99, 4), 4);
        assert_eq!(column_to_byte_offset("a中b", 0, 4), 0);
        assert_eq!(column_to_byte_offset("a中b", 2, 4), 1);
        assert_eq!(column_to_byte_offset("a中b", 3, 4), 4);
        assert_eq!(column_to_byte_offset("a中b", 4, 4), 5);
        assert_eq!(column_to_byte_offset("a中b", 99, 4), 5);
        // Tab: "a\tb" columns: a@0, tab@1..4, b@4.
        assert_eq!(column_to_byte_offset("a\tb", 2, 4), 1);
        assert_eq!(byte_offset_to_column("a\tb", 2, 4), 4);
    }

    #[test]
    fn grapheme_boundary_round_trip_on_mixed_line() {
        let line = "a\t中e\u{301}👨‍👩‍👧‍👦🇺🇸b";
        let tab = 4;
        let mut col = 0usize;
        let mut ch = 0usize;
        for grapheme in line.graphemes(true) {
            assert_eq!(char_offset_to_column(line, ch, tab), col, "char {ch}");
            if grapheme_width(grapheme) > 0 || grapheme == "\t" {
                assert_eq!(column_to_char_offset(line, col, tab), ch, "col {col}");
            }
            col += cluster_width(grapheme, col, tab);
            ch += grapheme.chars().count();
        }
        assert_eq!(col, display_columns(line, tab));
        assert_eq!(column_to_char_offset(line, col, tab), ch);
        assert_eq!(char_offset_to_column(line, ch, tab), col);
    }

    #[test]
    fn ascii_fast_path_matches_grapheme_semantics_on_tricky_line() {
        // "a \t b \r\n c \x07 d": clusters a(1) tab(1->4) b(4->5)
        // CRLF(0) c(5->6) BEL(0) d(6->7). Char indices: a0 tab1 b2
        // \r3 \n4 c5 BEL6 d7.
        let line = "a\tb\r\nc\u{7}d";
        let expected_at_char = [0usize, 1, 4, 5, 5, 5, 6, 6, 7];
        for (ch, &col) in expected_at_char.iter().enumerate() {
            assert_eq!(char_offset_to_column(line, ch, 4), col, "char {ch}");
            assert_eq!(byte_offset_to_column(line, ch, 4), col, "byte {ch}");
        }
        let expected_at_col = [0usize, 1, 1, 1, 2, 5, 7, 8];
        for (col, &ch) in expected_at_col.iter().enumerate() {
            assert_eq!(column_to_char_offset(line, col, 4), ch, "col {col}");
            assert_eq!(column_to_byte_offset(line, col, 4), ch, "col {col}");
        }
        assert_eq!(display_columns(line, 4), 7);
    }

    #[test]
    fn huge_tab_width_saturates_instead_of_overflowing() {
        assert_eq!(display_columns("\tx", usize::MAX), usize::MAX);
        assert_eq!(char_offset_to_column("\tx", 2, usize::MAX), usize::MAX);
        assert_eq!(column_to_char_offset("\tx", 3, usize::MAX), 0);
    }

    #[test]
    fn char_grapheme_width_matches_grapheme_width_for_boundary_scalars() {
        // Documented contract: a scalar is measured exactly as a
        // one-scalar grapheme. Pins control, format and wide scalars
        // that the line-based tests only reach inside clusters.
        let zeroes = [
            '\u{0}', '\t', '\u{7f}', '\u{85}', '\u{300}', '\u{200d}', '\u{202e}', '\u{2060}',
            '\u{fe0f}', '\u{ad}',
        ];
        for ch in zeroes {
            assert_eq!(char_grapheme_width(ch), 0, "{ch:?}");
            assert_eq!(
                char_grapheme_width(ch),
                grapheme_width(&ch.to_string()),
                "{ch:?}"
            );
        }
        assert_eq!(char_grapheme_width(' '), 1);
        assert_eq!(char_grapheme_width('\u{fffd}'), 1);
        assert_eq!(char_grapheme_width('\u{1f1fa}'), 1); // lone regional indicator
        assert_eq!(char_grapheme_width('\u{4e2d}'), 2);
        assert_eq!(char_grapheme_width('\u{1f44d}'), 2);
        for ch in ['a', ' ', '\u{fffd}', '\u{4e2d}', '\u{1f44d}', '\u{1f3fd}'] {
            assert_eq!(
                char_grapheme_width(ch),
                grapheme_width(&ch.to_string()),
                "{ch:?}"
            );
        }
    }

    #[test]
    fn tab_width_zero_behaves_as_one_in_every_mapping() {
        // `display_columns` with tab_width 0 is covered in `ascii_and_tabs`;
        // the offset mappings share `eff_tab_width` and must agree too.
        for line in ["\tx", "a\tb"] {
            for off in 0..=line.chars().count() {
                assert_eq!(
                    char_offset_to_column(line, off, 0),
                    char_offset_to_column(line, off, 1),
                    "char {off} in {line:?}"
                );
            }
            for off in 0..=line.len() {
                assert_eq!(
                    byte_offset_to_column(line, off, 0),
                    byte_offset_to_column(line, off, 1),
                    "byte {off} in {line:?}"
                );
            }
            for col in 0..=display_columns(line, 1) {
                assert_eq!(
                    column_to_char_offset(line, col, 0),
                    column_to_char_offset(line, col, 1)
                );
                assert_eq!(
                    column_to_byte_offset(line, col, 0),
                    column_to_byte_offset(line, col, 1)
                );
            }
            assert_eq!(display_columns(line, 0), display_columns(line, 1));
        }
        assert_eq!(byte_offset_to_column("", 99, 4), 0);
        assert_eq!(column_to_byte_offset("", 99, 4), 0);
    }

    #[test]
    fn huge_tab_width_saturates_across_tabs_and_column_lookups() {
        // `huge_tab_width_saturates_instead_of_overflowing` covers one tab
        // via column mappings; a second tab and the far column must not wrap.
        assert_eq!(display_columns("\t\t", usize::MAX), usize::MAX);
        assert_eq!(char_offset_to_column("\t\t", 2, usize::MAX), usize::MAX);
        assert_eq!(byte_offset_to_column("\t\t", 2, usize::MAX), usize::MAX);
        assert_eq!(column_to_char_offset("\tx", usize::MAX, 4), 2);
        assert_eq!(column_to_byte_offset("\tx", usize::MAX, 4), 2);
    }

    mod props {
        use super::*;
        use tear_pbt::prelude::*;

        const TOKENS: &[&str] = &[
            "a",
            " ",
            "let ",
            "中",
            "文",
            "e\u{301}",
            "\u{e9}",
            "\t",
            "👍",
            "👨‍👩‍👧‍👦",
            "🇺🇸",
            "👋🏽",
            "❤️",
            "\u{200b}",
            "1️⃣",
            "\r\n",
            "\0",
        ];

        fn line_strategy() -> Gen<String> {
            gens::vec(gens::constant_from(TOKENS.iter().copied()), 0..16)
                .map(|tokens| tokens.concat())
        }

        fn line_and_tab() -> Gen<(String, usize)> {
            gens::tuple((line_strategy(), gens::usize_range(1..=8)))
        }

        #[test]
        fn end_of_line_maps_both_ways() {
            property(line_and_tab(), |_cx, (line, tab): (String, usize)| {
                prop_assert_eq!(
                    char_offset_to_column(&line, usize::MAX, tab),
                    display_columns(&line, tab)
                );
                prop_assert_eq!(
                    column_to_char_offset(&line, display_columns(&line, tab), tab),
                    line.chars().count()
                );
                prop_assert_eq!(
                    byte_offset_to_column(&line, usize::MAX, tab),
                    display_columns(&line, tab)
                );
                prop_assert_eq!(
                    column_to_byte_offset(&line, display_columns(&line, tab), tab),
                    line.len()
                );
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn char_to_column_is_monotonic() {
            property(line_and_tab(), |_cx, (line, tab): (String, usize)| {
                let n = line.chars().count();
                let cols: Vec<usize> = (0..=n)
                    .map(|off| char_offset_to_column(&line, off, tab))
                    .collect();
                prop_assert!(cols.windows(2).all(|w| w[0] <= w[1]));
                prop_assert_eq!(
                    cols.last().copied().unwrap_or(0),
                    display_columns(&line, tab)
                );
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn column_to_char_is_monotonic_and_floors() {
            property(line_and_tab(), |_cx, (line, tab): (String, usize)| {
                let total = display_columns(&line, tab);
                let chars: Vec<usize> = (0..=total + 2)
                    .map(|col| column_to_char_offset(&line, col, tab))
                    .collect();
                prop_assert!(chars.windows(2).all(|w| w[0] <= w[1]));
                // char(column) never lands past the right edge, and mapping
                // back yields a column at or before the queried column.
                for (col, ch) in chars.iter().enumerate() {
                    // enumerate index is the column only for col <= total+2 range
                    prop_assert!(char_offset_to_column(&line, *ch, tab) <= col);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn grapheme_boundaries_round_trip() {
            property(line_and_tab(), |_cx, (line, tab): (String, usize)| {
                let mut col = 0usize;
                let mut ch = 0usize;
                for (byte, grapheme) in line.grapheme_indices(true) {
                    let w = cluster_width(grapheme, col, tab);
                    if w > 0 {
                        prop_assert_eq!(char_offset_to_column(&line, ch, tab), col);
                        prop_assert_eq!(column_to_char_offset(&line, col, tab), ch);
                        prop_assert_eq!(byte_offset_to_column(&line, byte, tab), col);
                        prop_assert_eq!(column_to_byte_offset(&line, col, tab), byte);
                    }
                    col = col.saturating_add(w);
                    ch += grapheme.chars().count();
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn byte_view_floors_to_grapheme_start() {
            property(line_and_tab(), |_cx, (line, tab): (String, usize)| {
                let total_cols = display_columns(&line, tab);
                for col in 0..=total_cols {
                    let byte = column_to_byte_offset(&line, col, tab);
                    prop_assert!(byte <= line.len());
                    prop_assert!(line.is_char_boundary(byte));
                    // Mapping back floors to the owning grapheme's start
                    // column, and that start maps back to the same byte.
                    let floored = byte_offset_to_column(&line, byte, tab);
                    prop_assert!(floored <= col);
                    prop_assert_eq!(column_to_byte_offset(&line, floored, tab), byte);
                }
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
