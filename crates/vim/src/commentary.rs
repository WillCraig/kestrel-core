//! vim-commentary (`gcc`, `gc{motion}`, visual `gc`, #98) as a pure
//! toggle over whole lines, driven by a `commentstring`.
//!
//! The corpus (`tests/vim-corpus`) pins the default
//! `commentstring = "// %s"` behaviour; per-language comment tokens
//! come from the settings layer later (the editor passes the
//! buffer's commentstring via [`crate::state::VimState::set_commentstring`]).
//!
//! Toggle semantics (tpope commentary's documented behaviour):
//!
//! * Blank lines (empty or all blanks) are never touched.
//! * If any non-blank line in the range is uncommented, the range is
//!   *commented*: the prefix is inserted at each uncommented line's
//!   first non-blank character, the suffix (if any) appended at line
//!   end. Already-commented lines are left as they are.
//! * If every non-blank line is commented, the range is *uncommented*:
//!   the marker (the prefix without its trailing blanks) and one
//!   following blank (when the prefix ends with one) are removed,
//!   preserving indentation. Lines commented without the blank
//!   (`//int x;`) lose only the marker.
//!
//! The cursor is mapped through the edits: it keeps its column
//! relative to the code on its own line (shifted by edits at or
//! before it, across all edited lines above it too), except that a
//! cursor exactly at an insertion point stays put (it lands on the
//! inserted marker, as in the corpus `gcc` at column 0 cases).
//!
//! # Example
//!
//! ```
//! use kestrel_vim::commentary::{toggle_comment, CommentString};
//!
//! let cs = CommentString::parse("// %s");
//! let out = toggle_comment("int x = 1;\nint y = 2;", 0, 0, 1, &cs);
//! assert_eq!(out.text, "// int x = 1;\n// int y = 2;");
//! assert!(out.changed);
//! let back = toggle_comment(&out.text, 0, 0, 1, &cs);
//! assert_eq!(back.text, "int x = 1;\nint y = 2;");
//! ```

use crate::text::*;

/// A parsed `commentstring`: literal text before (`prefix`) and after
/// (`suffix`) the `%s` placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentString {
    /// Text inserted before the commented line content (e.g. `"// "`).
    pub prefix: String,
    /// Text appended after it (e.g. `" */"` for C block comments;
    /// empty for the `// %s` default).
    pub suffix: String,
}

impl CommentString {
    /// Parses a `commentstring` value at the first `%s`. A value
    /// without `%s` is treated as a bare prefix with the placeholder
    /// appended after one blank (`"//"` → `"// %s"`), matching how
    /// editors repair a missing placeholder. Empty input is an
    /// *inactive* commentstring (no marker, no suffix): languages
    /// without comments (JSON, #533) derive `""` from their file
    /// name, and toggling is a no-op for them.
    pub fn parse(raw: &str) -> Self {
        if raw.is_empty() {
            return Self {
                prefix: String::new(),
                suffix: String::new(),
            };
        }
        match raw.find("%s") {
            Some(at) => Self {
                prefix: raw[..at].to_string(),
                suffix: raw[at + 2..].to_string(),
            },
            None => Self {
                prefix: format!("{raw} "),
                suffix: String::new(),
            },
        }
    }

    /// The marker a commented line starts with (after indentation):
    /// the prefix without trailing blanks (`"// "`, `"/* "` → `"//"`,
    /// `"/*"`).
    pub fn marker(&self) -> &str {
        self.prefix.trim_end_matches([' ', '\t'])
    }

    /// Whether the prefix ends with a blank that uncommenting should
    /// also remove one of (`"// %s"` yes, `"//%s"` no).
    fn prefix_ends_with_blank(&self) -> bool {
        matches!(self.prefix.chars().last(), Some(' ' | '\t'))
    }

    /// Whether toggling can do anything (a marker or suffix exists).
    fn is_active(&self) -> bool {
        !self.marker().is_empty() || !self.suffix.trim().is_empty()
    }
}

/// The result of [`toggle_comment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentaryOutcome {
    /// Buffer text after the toggle.
    pub text: String,
    /// Cursor mapped through the edits (see module docs).
    pub cursor: usize,
    /// Whether any line actually changed (a range of only blank
    /// lines, or an inactive commentstring, changes nothing).
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineState {
    Blank,
    Commented,
    Plain,
}

/// One splice in original coordinates: replace `old_len` chars at
/// `start` with `text` (pure insert when `old_len == 0`, pure delete
/// when `text` is empty).
struct Edit {
    start: usize,
    old_len: usize,
    text: String,
}

fn classify(chars: &[char], line: (usize, usize), cs: &CommentString) -> LineState {
    let (ls, le) = line;
    if chars[ls..le].iter().all(|&c| c == ' ' || c == '\t') {
        return LineState::Blank;
    }
    let marker: Vec<char> = cs.marker().chars().collect();
    let mut i = ls;
    while i < le && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if !marker.is_empty() && le - i >= marker.len() && chars[i..i + marker.len()] == marker[..] {
        LineState::Commented
    } else {
        LineState::Plain
    }
}

/// Toggles comments over 0-based lines `[first_line, last_line]`
/// (clamped to the buffer) in `text`, mapping `cursor` through the
/// edits. See the module docs for the exact rules.
pub fn toggle_comment(
    text: &str,
    cursor: usize,
    first_line: usize,
    last_line: usize,
    cs: &CommentString,
) -> CommentaryOutcome {
    let chars = to_chars(text);
    let ranges = line_ranges(&chars);
    let cursor = cursor.min(chars.len());
    let unchanged = CommentaryOutcome {
        text: text.to_string(),
        cursor,
        changed: false,
    };
    if !cs.is_active() || ranges.is_empty() {
        return unchanged;
    }
    let first = first_line.min(ranges.len() - 1);
    let last = last_line.min(ranges.len() - 1).max(first);
    let states: Vec<LineState> = (first..=last)
        .map(|li| classify(&chars, ranges[li], cs))
        .collect();
    let any_plain = states.contains(&LineState::Plain);
    let any_nonblank = states.iter().any(|&s| s != LineState::Blank);
    if !any_nonblank {
        return unchanged;
    }

    let mut edits: Vec<Edit> = Vec::new();
    let marker_len = cs.marker().chars().count();
    for (offset, &state) in states.iter().enumerate() {
        let (ls, le) = ranges[first + offset];
        if any_plain {
            // Commenting: only plain lines gain the marker.
            if state != LineState::Plain {
                continue;
            }
            let at = first_nonblank(&chars, (ls, le));
            edits.push(Edit {
                start: at,
                old_len: 0,
                text: cs.prefix.clone(),
            });
            if !cs.suffix.is_empty() {
                edits.push(Edit {
                    start: le,
                    old_len: 0,
                    text: cs.suffix.clone(),
                });
            }
        } else {
            // Uncommenting: every non-blank line is commented.
            if state != LineState::Commented {
                continue;
            }
            let mut at = ls;
            while at < le && (chars[at] == ' ' || chars[at] == '\t') {
                at += 1;
            }
            let mut remove_end = at + marker_len;
            if cs.prefix_ends_with_blank()
                && remove_end < le
                && (chars[remove_end] == ' ' || chars[remove_end] == '\t')
            {
                remove_end += 1;
            }
            edits.push(Edit {
                start: at,
                old_len: remove_end - at,
                text: String::new(),
            });
            if let Some(suffix_span) = suffix_removal(cs, &chars, ls, le) {
                edits.push(Edit {
                    start: suffix_span.0,
                    old_len: suffix_span.1 - suffix_span.0,
                    text: String::new(),
                });
            }
        }
    }
    if edits.is_empty() {
        return unchanged;
    }
    // Edits are generated line by line, prefix before suffix, so they
    // are already in ascending order; sort defensively by start.
    edits.sort_by_key(|e| e.start);

    let mapped_cursor = map_cursor(cursor, &edits);
    let mut out = chars.clone();
    for edit in edits.iter().rev() {
        let new_chars: Vec<char> = edit.text.chars().collect();
        let tail: Vec<char> = out.drain(edit.start + edit.old_len..).collect();
        out.truncate(edit.start);
        out.extend(new_chars);
        out.extend(tail);
    }
    let cursor = clamp_normal_cursor(&out, mapped_cursor);
    let text: String = out.iter().collect();
    CommentaryOutcome {
        text,
        cursor,
        changed: true,
    }
}

/// The span to remove when uncommenting a line whose content ends
/// with the (trimmed) suffix, plus one preceding blank when the
/// parsed suffix starts with one. `None` when the line does not end
/// with the suffix marker.
fn suffix_removal(
    cs: &CommentString,
    chars: &[char],
    ls: usize,
    le: usize,
) -> Option<(usize, usize)> {
    let trimmed = cs.suffix.trim();
    if trimmed.is_empty() {
        return None;
    }
    let needle: Vec<char> = trimmed.chars().collect();
    if le - ls < needle.len() || chars[le - needle.len()..le] != needle[..] {
        return None;
    }
    let mut start = le - needle.len();
    let suffix_starts_with_blank = matches!(cs.suffix.chars().next(), Some(' ' | '\t'));
    if suffix_starts_with_blank
        && start > ls
        && (chars[start - 1] == ' ' || chars[start - 1] == '\t')
    {
        start -= 1;
    }
    Some((start, le))
}

/// Maps a cursor offset through ascending edits. A cursor at an
/// insertion point is not shifted by that insertion; a cursor inside
/// a deleted span lands where the deletion began (new coordinates).
fn map_cursor(cursor: usize, edits: &[Edit]) -> usize {
    let mut delta: isize = 0;
    for edit in edits {
        if cursor <= edit.start {
            return (cursor as isize + delta).max(0) as usize;
        }
        if edit.old_len > 0 && cursor < edit.start + edit.old_len {
            return (edit.start as isize + delta).max(0) as usize;
        }
        delta += edit.text.chars().count() as isize - edit.old_len as isize;
    }
    (cursor as isize + delta).max(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cs() -> CommentString {
        CommentString::parse("// %s")
    }

    #[test]
    fn parse_commentstring() {
        let c = CommentString::parse("// %s");
        assert_eq!(c.prefix, "// ");
        assert_eq!(c.suffix, "");
        assert_eq!(c.marker(), "//");
        let c = CommentString::parse("/* %s */");
        assert_eq!(c.prefix, "/* ");
        assert_eq!(c.suffix, " */");
        assert_eq!(c.marker(), "/*");
        // Missing placeholder is repaired; empty input is
        // inactive (#533), not the `//` default.
        assert_eq!(CommentString::parse("//").prefix, "// ");
        assert_eq!(CommentString::parse("").prefix, "");
        assert_eq!(CommentString::parse("%s").marker(), "");
    }

    #[test]
    fn comment_and_uncomment_single_line() {
        let out = toggle_comment("int x = 1;", 0, 0, 0, &cs());
        assert_eq!(out.text, "// int x = 1;");
        assert_eq!(out.cursor, 0);
        assert!(out.changed);
        let back = toggle_comment(&out.text, 5, 0, 0, &cs());
        assert_eq!(back.text, "int x = 1;");
        assert_eq!(back.cursor, 2);
    }

    #[test]
    fn cursor_tracks_code_on_its_line() {
        // Mid-line cursor shifts by the inserted prefix.
        let out = toggle_comment("int x = 1;\nint y = 2;", 15, 1, 1, &cs());
        assert_eq!(out.text, "int x = 1;\n// int y = 2;");
        assert_eq!(out.cursor, 18);
        // Lines above also shift the absolute offset.
        let out = toggle_comment("aa\nbb\ncc", 4, 0, 2, &cs()); // cursor line2 'b' col1
        assert_eq!(out.text, "// aa\n// bb\n// cc");
        assert_eq!(out.cursor, 10); // line2 starts 6, code col1 -> col4 -> 6+4
    }

    #[test]
    fn uncomment_removes_only_marker_without_blank() {
        let out = toggle_comment("//int x;", 4, 0, 0, &cs());
        assert_eq!(out.text, "int x;");
        assert_eq!(out.cursor, 2);
    }

    #[test]
    fn indentation_is_preserved() {
        let out = toggle_comment("    int x;", 6, 0, 0, &cs());
        assert_eq!(out.text, "    // int x;");
        assert_eq!(out.cursor, 9);
        let back = toggle_comment(&out.text, 9, 0, 0, &cs());
        assert_eq!(back.text, "    int x;");
        assert_eq!(back.cursor, 6);
    }

    #[test]
    fn mixed_range_comments_only_plain_lines() {
        let out = toggle_comment("// int x;\nint y;", 0, 0, 1, &cs());
        assert_eq!(out.text, "// int x;\n// int y;");
        let back = toggle_comment(&out.text, 0, 0, 1, &cs());
        assert_eq!(back.text, "int x;\nint y;");
    }

    #[test]
    fn blank_lines_are_skipped() {
        let out = toggle_comment("int x;\n\nint y;", 7, 1, 1, &cs());
        assert!(!out.changed);
        assert_eq!(out.cursor, 7);
        let out = toggle_comment("int x;\n\nint y;", 0, 0, 2, &cs());
        assert_eq!(out.text, "// int x;\n\n// int y;");
    }

    #[test]
    fn block_commentstring_round_trips() {
        let block = CommentString::parse("/* %s */");
        let out = toggle_comment("int x;", 0, 0, 0, &block);
        assert_eq!(out.text, "/* int x; */");
        let back = toggle_comment(&out.text, 0, 0, 0, &block);
        assert_eq!(back.text, "int x;");
    }

    #[test]
    fn inactive_commentstring_is_noop() {
        let none = CommentString::parse("%s");
        let out = toggle_comment("int x;", 3, 0, 0, &none);
        assert!(!out.changed);
        assert_eq!(out.text, "int x;");
        assert_eq!(out.cursor, 3);
        // Empty input parses inactive too (JSON derivation, #533),
        // not as the `// %s` default.
        let empty = CommentString::parse("");
        assert_eq!(empty.marker(), "");
        let out = toggle_comment("int x;", 3, 0, 0, &empty);
        assert!(!out.changed);
        assert_eq!(out.text, "int x;");
    }
}
