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

/// Collects a char range back into a `String`.
pub(crate) fn slice_to_string(chars: &[char], range: core::ops::Range<usize>) -> String {
    chars[range].iter().collect()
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

/// Clamps a Normal-mode cursor offset: at most the last character, except
/// the virtual empty line after a trailing newline (offset `len`) and the
/// empty buffer (offset 0).
pub(crate) fn clamp_normal_cursor(len: usize, pos: usize) -> usize {
    if len == 0 {
        return 0;
    }
    pos.min(len - 1)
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
}
