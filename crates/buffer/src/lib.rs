//! Text storage for Kestrel: a rope-backed buffer with char and line indexing.
//!
//! Backed by ropey today. ARCHITECTURE.md describes the plan to evaluate a
//! custom SumTree rope with anchors and snapshots.
//!
//! [`mod@index`] provides the offset conversions every other crate builds
//! on: char <-> byte <-> UTF-16 <-> [`Point`], all O(log n) and clamping
//! instead of panicking.

use ropey::Rope;
use std::ops::Range;

pub mod index;
pub use index::Point;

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
}
