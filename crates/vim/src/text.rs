//! Shared char-offset text helpers for the operator/visual/state layers.
//!
//! Everything in this crate addresses text by Unicode scalar (char)
//! offset, matching [`crate::motion`]. These helpers operate on a
//! `&[char]` view so indexed access stays O(1); callers convert once per
//! operation. Line breaks are exactly `'\n'`; a `'\r'` immediately
//! before a `'\n'` is part of the terminator, not the line content
//! (issue #639): [`line_end`] still reports the raw end (before the
//! `'\n'`, after any `'\r'`) for rebuilds that must round-trip CRLF
//! bytes, while cursor placement and to-end-of-line deletions use
//! [`line_end_content`] / [`content_end`], which exclude that `'\r'`.
//! A lone `'\r'` (not before `'\n'`) stays ordinary content.

/// Converts a string slice to an owned char vector.
pub(crate) fn to_chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// Byte offset of char offset `char_idx` in `text`, clamped to
/// `text.len()` past the end. ASCII text (the common case for code)
/// answers after a SIMD `is_ascii` scan bounded by the cursor: if
/// the first `char_idx` bytes are ASCII they are the first
/// `char_idx` chars (#375 — insert-at-cursor pays O(cursor), and
/// O(1) at the document start where macro playback runs, instead
/// of a whole-document scan per key). Other text scans char
/// boundaries from the start. Lets single-char edits mutate the
/// `String` in place instead of rebuilding it from a
/// whole-document `Vec<char>` per keystroke (#326).
pub(crate) fn byte_of_char(text: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    if char_idx <= text.len() {
        if let Some(prefix) = text.get(..char_idx) {
            if prefix.is_ascii() {
                return char_idx;
            }
        }
    }
    if text.is_ascii() {
        return char_idx.min(text.len());
    }
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Collects a char range back into a `String`.
///
/// The range is clamped to the slice: callers derive ranges from
/// cursor/visual state that can outlive the text it was computed on
/// (e.g. a one-char visual range on an empty document), and slicing
/// must degrade to a truncated/empty string instead of panicking.
pub(crate) fn slice_to_string(chars: &[char], range: core::ops::Range<usize>) -> String {
    let start = range.start.min(chars.len());
    let end = range.end.min(chars.len()).max(start);
    chars[start..end].iter().collect()
}

/// Start offset of the line containing `pos` (`pos` may be one past the
/// last char, on the virtual trailing empty line).
pub(crate) fn line_start(chars: &[char], pos: usize) -> usize {
    let pos = pos.min(chars.len());
    chars[..pos]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1)
}

/// End offset (exclusive, at the `'\n'` or at EOF) of the line containing `pos`.
pub(crate) fn line_end(chars: &[char], pos: usize) -> usize {
    let pos = pos.min(chars.len());
    chars[pos..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(chars.len(), |i| pos + i)
}

/// The content end for a raw line end `le` (see [`line_end`]):
/// excludes a `'\r'` immediately before the `'\n'` at `le`, so a
/// CRLF line's content ends before its `'\r'`. A trailing `'\r'` at
/// EOF (`le == chars.len()`, no `'\n'` follows) is content and kept.
pub(crate) fn content_end(chars: &[char], le: usize) -> usize {
    if le > 0 && le < chars.len() && chars[le - 1] == '\r' && chars[le] == '\n' {
        le - 1
    } else {
        le
    }
}

/// End offset (exclusive) of the line containing `pos` excluding a
/// CRLF `'\r'`: the offset cursor placement and to-end-of-line
/// deletions must use so they never land on, insert before, or eat
/// the `'\r'` half of a `"\r\n"` terminator (issue #639).
pub(crate) fn line_end_content(chars: &[char], pos: usize) -> usize {
    content_end(chars, line_end(chars, pos))
}

/// [`line_end_content`] computed directly on the string.
pub(crate) fn line_end_char_content(text: &str, pos: usize) -> usize {
    let le = line_end_char(text, pos);
    if le > 0 && char_at(text, le - 1) == Some('\r') && char_at(text, le) == Some('\n') {
        le - 1
    } else {
        le
    }
}

/// `(start, end_excluding_newline)` for every line. A trailing `'\n'`
/// yields a final empty line, mirroring Vim's extra empty line.
pub(crate) fn line_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            lines.push((start, i));
            start = i + 1;
        }
    }
    lines.push((start, chars.len()));
    lines
}

/// 0-based line index containing `pos`.
pub(crate) fn line_of(chars: &[char], pos: usize) -> usize {
    chars[..pos.min(chars.len())]
        .iter()
        .filter(|&&c| c == '\n')
        .count()
}

/// 0-based char column of `pos` within its line.
pub(crate) fn col_of(chars: &[char], pos: usize) -> usize {
    pos.min(chars.len()) - line_start(chars, pos)
}

/// Offset of the first non-blank (`' '`/`'\t'` are blanks) in a line range,
/// or the line start when the line is all blanks.
pub(crate) fn first_nonblank(chars: &[char], line: (usize, usize)) -> usize {
    let mut i = line.0;
    while i < line.1 && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i < line.1 {
        i
    } else {
        line.0
    }
}

/// Clamps a Normal-mode cursor offset onto a character of its line: at
/// most the last character before the line break (a position landing on
/// the break itself, e.g. after `dw` deletes to end-of-line, steps back
/// onto that last character), except the virtual empty line after a
/// trailing newline (offset `len`, e.g. after `dip` at EOF) and the
/// empty buffer (offset 0).
pub(crate) fn clamp_normal_cursor(chars: &[char], pos: usize) -> usize {
    if chars.is_empty() {
        return 0;
    }
    let pos = pos.min(chars.len());
    let ls = line_start(chars, pos);
    // Content end, not raw line end: on a CRLF line the cursor must
    // rest on the last content char, never the `'\r'` (issue #639).
    // An empty CRLF line has content end == start and rests there.
    let le = line_end_content(chars, pos);
    if le == ls {
        ls
    } else {
        pos.min(le - 1)
    }
}

/// Number of chars in `text` (byte length for ASCII, via the same
/// SIMD `is_ascii` scan as [`byte_of_char`]).
pub(crate) fn char_len(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    }
}

/// Char offset of byte offset `byte` in `text`: clamped to the text
/// length and snapped down to a char boundary first. The exact
/// inverse of [`byte_of_char`] at char boundaries.
pub(crate) fn char_of_byte(text: &str, byte: usize) -> usize {
    let mut byte = byte.min(text.len());
    if byte == 0 {
        return 0;
    }
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    if byte == 0 {
        return 0;
    }
    // Prefix-bounded ASCII check (#375), mirroring `byte_of_char`:
    // an all-ASCII prefix of `byte` bytes holds exactly `byte` chars.
    if text[..byte].is_ascii() {
        return byte;
    }
    text[..byte].chars().count()
}

/// The char at char offset `pos`, or `None` past the last char.
pub(crate) fn char_at(text: &str, pos: usize) -> Option<char> {
    let byte = byte_of_char(text, pos);
    text.get(byte..)?.chars().next()
}

/// Collects a char range of `text` into a `String`, with the same
/// clamping as [`slice_to_string`]: a range running past the end
/// (or reversed) degrades to a truncated/empty string, never a panic.
pub(crate) fn slice_char_range(text: &str, range: core::ops::Range<usize>) -> String {
    let len = char_len(text);
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    if start == end {
        return String::new();
    }
    let bs = byte_of_char(text, start);
    let be = byte_of_char(text, end);
    text[bs..be].to_string()
}

/// Start char offset of the line containing `pos`; see [`line_start`].
pub(crate) fn line_start_char(text: &str, pos: usize) -> usize {
    let byte = byte_of_char(text, pos);
    let ls = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    char_of_byte(text, ls)
}

/// End char offset (exclusive, at the `'\n'` or at EOF) of the line
/// containing `pos`; see [`line_end`].
pub(crate) fn line_end_char(text: &str, pos: usize) -> usize {
    let byte = byte_of_char(text, pos);
    let le = text[byte..].find('\n').map_or(text.len(), |i| byte + i);
    char_of_byte(text, le)
}

/// 0-based line index containing `pos`; see [`line_of`].
pub(crate) fn line_of_char(text: &str, pos: usize) -> usize {
    let byte = byte_of_char(text, pos);
    text[..byte].matches('\n').count()
}

/// 0-based char column of `pos` within its line; see [`col_of`].
/// Line-local (#375): converts `pos` to a byte offset (prefix scan),
/// then counts chars only between the line start and `pos`.
pub(crate) fn col_of_char(text: &str, pos: usize) -> usize {
    let byte = byte_of_char(text, pos);
    let ls_byte = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    text[ls_byte..byte].chars().count()
}

/// `(start, end_excluding_newline)` of line `idx` (char offsets),
/// clamped to the last line, found by scanning newline bytes from
/// the start — the lazy counterpart of indexing [`line_ranges`]
/// without building the whole table.
pub(crate) fn line_range_by_index_char(text: &str, idx: usize) -> (usize, usize) {
    let mut start_byte = 0usize;
    let mut cur = 0usize;
    while cur < idx {
        match text[start_byte..].find('\n') {
            Some(i) => {
                start_byte += i + 1;
                cur += 1;
            }
            None => break,
        }
    }
    let end_byte = text[start_byte..]
        .find('\n')
        .map_or(text.len(), |i| start_byte + i);
    (char_of_byte(text, start_byte), char_of_byte(text, end_byte))
}

/// [`clamp_normal_cursor`] computed directly on the string: byte
/// scans around the cursor only, no whole-document char vector and
/// no whole-document ASCII scan (#375 — the column arithmetic is
/// line-local; only the line-start conversion scans a prefix).
pub(crate) fn clamp_normal_cursor_str(text: &str, pos: usize) -> usize {
    if text.is_empty() {
        return 0;
    }
    let byte = byte_of_char(text, pos);
    let ls_byte = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    let le_byte = text[byte..].find('\n').map_or(text.len(), |i| byte + i);
    // Exclude a CRLF `'\r'` (one ASCII byte right before the `'\n'`)
    // from the clampable content, mirroring `clamp_normal_cursor`.
    let content_end_byte =
        if le_byte > ls_byte && le_byte < text.len() && text.as_bytes()[le_byte - 1] == b'\r' {
            le_byte - 1
        } else {
            le_byte
        };
    if content_end_byte == ls_byte {
        return char_of_byte(text, ls_byte);
    }
    let col = text[ls_byte..byte].chars().count();
    let line_chars = text[ls_byte..content_end_byte].chars().count();
    char_of_byte(text, ls_byte) + col.min(line_chars - 1)
}

/// [`first_nonblank`] computed directly on the string. Blanks are
/// ASCII (`' '`/`'\t'`), so the scan runs on bytes.
pub(crate) fn first_nonblank_char(text: &str, line: (usize, usize)) -> usize {
    let bs = byte_of_char(text, line.0);
    let be = byte_of_char(text, line.1);
    let bytes = text.get(bs..be).map_or(&[][..], str::as_bytes);
    let mut skipped = 0usize;
    while skipped < bytes.len() && matches!(bytes[skipped], b' ' | b'\t') {
        skipped += 1;
    }
    if skipped < bytes.len() {
        line.0 + skipped
    } else {
        line.0
    }
}

/// Whether `c` is a Vim "blank" for word/line purposes.
pub(crate) fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Whether `c` may appear in a Vim word (`iskeyword` default approximation:
/// alphanumeric plus underscore, Unicode-aware).
pub(crate) fn is_word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_to_string_clamps_out_of_range() {
        // Regression (vim_visual fuzz): a 0..1 visual range on an
        // empty document panicked slicing.
        assert_eq!(slice_to_string(&[], 0..1), "");
        assert_eq!(slice_to_string(&to_chars("ab"), 0..99), "ab");
        assert_eq!(slice_to_string(&to_chars("ab"), 5..9), "");
        let reversed = core::ops::Range { start: 2, end: 1 };
        assert_eq!(slice_to_string(&to_chars("ab"), reversed), "");
        assert_eq!(slice_to_string(&to_chars("ab"), 1..2), "b");
    }

    #[test]
    fn line_helpers() {
        let t = to_chars("ab\ncd\n");
        assert_eq!(line_ranges(&t), vec![(0, 2), (3, 5), (6, 6)]);
        assert_eq!(line_of(&t, 4), 1);
        assert_eq!(col_of(&t, 4), 1);
        assert_eq!(line_start(&t, 6), 6);
        assert_eq!(first_nonblank(&t, (3, 5)), 3);
        let t = to_chars("  a\n \n");
        assert_eq!(first_nonblank(&t, (0, 3)), 2);
        assert_eq!(first_nonblank(&t, (4, 5)), 4);
    }

    #[test]
    fn crlf_content_end_and_clamp() {
        // #639: a CRLF pair is one line ending; content ends exclude
        // the CR, and the normal-mode clamp never parks on CR or LF.
        let t = to_chars("ab\r\ncd\r\n");
        let ranges = line_ranges(&t);
        // Content ends are exclusive: "ab" occupies [0, 2).
        assert_eq!(content_end(&t, ranges[0].1), 2);
        assert_eq!(content_end(&t, ranges[1].1), 6);
        // Empty CRLF line: the content end is the CR itself.
        let e = to_chars("\r\nx");
        assert_eq!(content_end(&e, line_ranges(&e)[0].1), 0);
        // A lone trailing CR at EOF is content, not half of a pair.
        let lone = to_chars("ab\r");
        assert_eq!(content_end(&lone, 3), 3);
        assert_eq!(clamp_normal_cursor(&t, 2), 1);
        assert_eq!(clamp_normal_cursor(&t, 3), 1);
        assert_eq!(clamp_normal_cursor_str("ab\r\ncd\r\n", 2), 1);
        assert_eq!(line_end_char_content("ab\r\ncd", 0), 2);
    }

    #[test]
    fn str_helpers_match_char_helpers() {
        // The byte-based helpers (#339) must agree with the &[char]
        // originals at every position, ASCII and non-ASCII alike.
        for text in [
            "",
            "\n",
            "hello world\nfoo\n",
            "héllo\nwörld ß\n\nend",
            "  indented\n\ta tab\nlast",
            "a\r\nb\r\n",
            "trailing\n\n",
        ] {
            let chars = to_chars(text);
            let len = chars.len();
            let ranges = line_ranges(&chars);
            for pos in 0..len + 2 {
                assert_eq!(
                    char_at(text, pos),
                    chars.get(pos).copied(),
                    "{text:?} @{pos}"
                );
                assert_eq!(
                    line_start_char(text, pos),
                    line_start(&chars, pos),
                    "{text:?} @{pos}"
                );
                assert_eq!(
                    line_end_char(text, pos),
                    line_end(&chars, pos),
                    "{text:?} @{pos}"
                );
                assert_eq!(
                    line_of_char(text, pos),
                    line_of(&chars, pos),
                    "{text:?} @{pos}"
                );
                assert_eq!(
                    col_of_char(text, pos),
                    col_of(&chars, pos),
                    "{text:?} @{pos}"
                );
                assert_eq!(
                    clamp_normal_cursor_str(text, pos),
                    clamp_normal_cursor(&chars, pos),
                    "{text:?} @{pos}"
                );
            }
            for pos in 0..=len {
                assert_eq!(
                    char_of_byte(text, byte_of_char(text, pos)),
                    pos,
                    "{text:?} @{pos}"
                );
            }
            let reversed = core::ops::Range { start: 3, end: 1 };
            for range in [0..len, 0..1, 1..3, len..len + 5, reversed, len + 2..len + 9] {
                assert_eq!(
                    slice_char_range(text, range.clone()),
                    slice_to_string(&chars, range),
                    "{text:?}"
                );
            }
            for idx in 0..ranges.len() + 2 {
                let expect = ranges[idx.min(ranges.len() - 1)];
                assert_eq!(
                    line_range_by_index_char(text, idx),
                    expect,
                    "{text:?} line {idx}"
                );
                assert_eq!(
                    first_nonblank_char(text, expect),
                    first_nonblank(&chars, expect),
                    "{text:?} line {idx}"
                );
            }
        }
    }

    #[test]
    fn byte_of_char_prefix_fast_path_cases() {
        // ASCII prefix answers directly; a cursor splitting a
        // multi-byte char (or past a non-ASCII prefix) falls back to
        // the char-boundary scan (#375).
        assert_eq!(byte_of_char("héllo", 1), 1); // 'h'
        assert_eq!(byte_of_char("héllo", 2), 3); // past 'é' (2 bytes)
        assert_eq!(byte_of_char("héllo", 6), 6);
        assert_eq!(byte_of_char("héllo", 99), 6);
        assert_eq!(byte_of_char("plain", 3), 3);
        assert_eq!(byte_of_char("plain", 99), 5);
        assert_eq!(byte_of_char("", 4), 0);
        // ASCII prefix with non-ASCII later still answers directly.
        assert_eq!(byte_of_char("abcé", 3), 3);
        assert_eq!(char_of_byte("héllo", 2), 1); // snaps down to 'h' end
        assert_eq!(char_of_byte("héllo", 3), 2);
        assert_eq!(char_of_byte("abcé", 3), 3);
    }

    #[test]
    fn clamp_normal_cursor_is_line_aware() {
        // On the line break itself (dw deleted to EOL): step back onto
        // the last char of the line.
        let t = to_chars("hello \nnext");
        assert_eq!(clamp_normal_cursor(&t, 6), 5);
        // EOF without a trailing newline clamps to the last char.
        assert_eq!(clamp_normal_cursor(&t, t.len()), t.len() - 1);
        // The virtual empty line after a trailing newline keeps
        // offset `len` (dip at EOF lands here).
        let t = to_chars("abc\n");
        assert_eq!(clamp_normal_cursor(&t, t.len()), t.len());
        // An empty middle line clamps to its start; empty buffer to 0.
        let t = to_chars("a\n\nb");
        assert_eq!(clamp_normal_cursor(&t, 2), 2);
        assert_eq!(clamp_normal_cursor(&[], 3), 0);
    }
}
