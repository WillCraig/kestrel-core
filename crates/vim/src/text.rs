//! Shared char-offset text helpers for the operator/visual/state layers.
//!
//! Everything in this crate addresses text by Unicode scalar (char)
//! offset, matching [`crate::motion`]. These helpers operate on a
//! `&[char]` view so indexed access stays O(1); callers convert once per
//! operation. Line breaks are exactly `'\n'` (a preceding `'\r'` is part
//! of the line content, matching how the replay engine treats CRLF input
//! as ordinary characters before the `'\n'`).

/// Converts a string slice to an owned char vector.
pub(crate) fn to_chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// Byte offset of char offset `char_idx` in `text`, clamped to
/// `text.len()` past the end. ASCII text (the common case for code)
/// answers in O(1) after the SIMD `is_ascii` scan; other text scans
/// char boundaries from the start. Lets single-char edits mutate
/// the `String` in place instead of rebuilding it from a
/// whole-document `Vec<char>` per keystroke (#326).
pub(crate) fn byte_of_char(text: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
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
    let le = line_end(chars, pos);
    if le == ls {
        ls
    } else {
        pos.min(le - 1)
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
