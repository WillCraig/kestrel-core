//! Text storage for Kestrel: a rope-backed buffer with char and line indexing.
//!
//! Backed by ropey today. ARCHITECTURE.md describes the plan to evaluate a
//! custom SumTree rope with anchors and snapshots.

use ropey::Rope;
use std::ops::Range;

/// A mutable text buffer.
#[derive(Debug, Clone, Default)]
pub struct Buffer {
    rope: Rope,
    version: u64,
}

impl Buffer {
    /// Creates an empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a buffer holding "text".
    pub fn from_text(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
            version: 0,
        }
    }

    /// Number of Unicode scalar values in the buffer.
    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    /// Whether the buffer holds no text.
    pub fn is_empty(&self) -> bool {
        self.rope.len_chars() == 0
    }

    /// Number of lines (an empty buffer has one line).
    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    /// Monotonic edit counter, bumped on every mutation.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Inserts "text" at "char_idx". Panics if "char_idx" is past the end.
    pub fn insert(&mut self, char_idx: usize, text: &str) {
        self.rope.insert(char_idx, text);
        self.version += 1;
    }

    /// Deletes the chars in "range".
    pub fn delete(&mut self, range: Range<usize>) {
        self.rope.remove(range);
        self.version += 1;
    }

    /// Replaces the chars in "range" with "text" as a single mutation.
    ///
    /// Bumps [`Buffer::version`] once when anything actually changes; a
    /// no-op replace (empty range, empty text) does not bump it. Panics if
    /// "range" is out of bounds, mirroring [`Buffer::insert`].
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        if !range.is_empty() {
            self.rope.remove(range.clone());
        }
        if !text.is_empty() {
            self.rope.insert(range.start, text);
        }
        self.version += 1;
    }

    /// Returns the chars in "range" as a String, without copying the whole
    /// buffer. Panics if "range" is out of bounds.
    pub fn slice(&self, range: Range<usize>) -> String {
        self.rope.slice(range).to_string()
    }

    /// Index of the line containing char "char_idx".
    ///
    /// `char_idx == len_chars()` is valid and yields the last line (the
    /// empty trailing line when the text ends with a newline). Panics if
    /// "char_idx" is past the end.
    pub fn line_of_char(&self, char_idx: usize) -> usize {
        self.rope.char_to_line(char_idx)
    }

    /// Char offset of the first char of line "idx".
    ///
    /// Panics if "idx" is past the last line, mirroring [`Buffer::line`].
    pub fn line_start_char(&self, idx: usize) -> usize {
        self.rope.line_to_char(idx)
    }

    /// Returns line "idx" including its trailing newline, if any.
    pub fn line(&self, idx: usize) -> String {
        self.rope.line(idx).to_string()
    }

    /// Returns the whole buffer as a String (O(n); avoid on hot paths).
    pub fn text(&self) -> String {
        self.rope.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_delete_and_lines() {
        let mut b = Buffer::from_text("hello\nworld");
        assert_eq!(b.line_count(), 2);
        b.insert(5, ", kestrel");
        assert_eq!(b.line(0), "hello, kestrel\n");
        b.delete(0..7);
        assert_eq!(b.text(), "kestrel\nworld");
        assert_eq!(b.version(), 2);
        assert!(!b.is_empty());
    }

    #[test]
    fn slice_replace_and_line_indexing() {
        let mut b = Buffer::from_text("héllo\nwörld\n");
        assert_eq!(b.slice(1..3), "él");
        assert_eq!(b.slice(0..0), "");
        b.replace(4..5, "o!");
        assert_eq!(b.text(), "héllo!\nwörld\n");
        assert_eq!(b.version(), 1);
        b.replace(6..6, "");
        assert_eq!(b.version(), 1, "no-op replace must not bump version");
        assert_eq!(b.line_of_char(0), 0);
        assert_eq!(b.line_of_char(6), 0);
        assert_eq!(b.line_of_char(7), 1);
        assert_eq!(b.line_of_char(b.len_chars()), 2);
        assert_eq!(b.line_start_char(0), 0);
        assert_eq!(b.line_start_char(1), 7);
        assert_eq!(b.line_start_char(2), b.len_chars());
    }
}
