//! Text storage for Kestrel: a rope-backed buffer with char and line indexing.
//!
//! Backed by ropey today. ARCHITECTURE.md describes the plan to evaluate a
//! custom SumTree rope with anchors and snapshots.
//!
//! Files are loaded through the streaming loader in [`load`]
//! ([`Buffer::load`]), which detects encoding and line endings and
//! classifies large files for feature degradation.
//!
//! Every edit is recorded in an edit log (see the [`anchor`] module) so that
//! [`Anchor`] positions captured earlier keep resolving to the right place
//! after any sequence of insertions and deletions.
//! [`mod@index`] provides the offset conversions every other crate builds
//! on: char <-> byte <-> UTF-16 <-> [`Point`], all O(log n) and clamping
//! instead of panicking.

pub mod load;

pub use load::{
    detect_encoding, detect_line_endings, Encoding, FeaturePolicy, HighlightScope, LargeFileMode,
    LineEnding, LineEndingCounts, LoadError, LoadMetadata, LoadOptions, LoadProgress,
    DEFAULT_CHUNK_SIZE, DEFAULT_LARGE_FILE_THRESHOLD_BYTES,
};

pub mod anchor;

use anchor::{Edit, EditLog};
use ropey::Rope;
use std::ops::Range;

pub use anchor::{Anchor, Bias};
pub mod index;
pub use index::Point;

/// A mutable text buffer.
#[derive(Debug, Clone, Default)]
pub struct Buffer {
    rope: Rope,
    version: u64,
    meta: LoadMetadata,
    log: EditLog,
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
            meta: LoadMetadata::for_str(text),
            log: EditLog::new(),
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
    ///
    /// Records the edit in the log (after the rope accepts it, so a panicking
    /// insert leaves version and log consistent) and bumps [`version`](Self::version)
    /// by one — including for empty text, keeping one log entry per version.
    pub fn insert(&mut self, char_idx: usize, text: &str) {
        let len = text.chars().count();
        self.rope.insert(char_idx, text);
        self.log.record(Edit::Insert { at: char_idx, len });
        self.version += 1;
    }

    /// Deletes the chars in "range".
    ///
    /// Records the edit in the log and bumps [`version`](Self::version) by
    /// one — including for an empty range, keeping one log entry per version.
    pub fn delete(&mut self, range: Range<usize>) {
        let edit = Edit::Delete {
            start: range.start,
            end: range.end,
        };
        self.rope.remove(range);
        self.log.record(edit);
        self.version += 1;
    }

    /// Replaces the chars in "range" with "text".
    ///
    /// Implemented as a delete followed by an insert so every mutation goes
    /// through the edit log that [`Anchor`]s replay: [`Buffer::version`]
    /// advances once per non-empty half (twice for a true replacement, not
    /// at all for a no-op replace of an empty range with empty text).
    /// Panics if "range" is out of bounds, mirroring [`Buffer::insert`].
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let start = range.start;
        if !range.is_empty() {
            self.delete(range);
        }
        if !text.is_empty() {
            self.insert(start, text);
        }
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

    /// Creates an [`Anchor`] at char offset `offset` in the current version
    /// of this buffer, with the given [`Bias`].
    ///
    /// `offset` clamps to [`len_chars`](Self::len_chars), so anchoring at or
    /// past the end (the common "caret at EOF" case) is always safe. The
    /// anchor keeps resolving correctly after later edits; see
    /// [`Anchor::resolve`].
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_buffer::{Bias, Buffer};
    /// let mut buffer = Buffer::from_text("hello world");
    /// let anchor = buffer.anchor_at(6, Bias::Left);
    /// buffer.insert(0, "say: ");
    /// assert_eq!(anchor.resolve(&buffer), 11);
    /// ```
    pub fn anchor_at(&self, offset: usize, bias: Bias) -> Anchor {
        Anchor::at_version(offset.min(self.len_chars()), bias, self.version)
    }

    /// Drops edit-log history that only anchors older than `before_version`
    /// could still need, bounding memory growth on long-lived buffers.
    pub fn prune_edit_log(&mut self, before_version: u64) {
        self.log.prune(before_version, self.version);
    }

    /// Number of edits currently retained in the log (the replay window
    /// size behind [`Anchor::resolve`]).
    ///
    /// Invariant: `version() - edit_log_base_version() == edit_log_len()`.
    pub fn edit_log_len(&self) -> usize {
        self.log.len()
    }

    /// The oldest buffer version from which anchors still resolve exactly.
    /// Anchors created before this version resolve approximately (their
    /// pre-horizon edits are skipped, then clamped); see
    /// [`prune_edit_log`](Self::prune_edit_log).
    pub fn edit_log_base_version(&self) -> u64 {
        self.log.base_version()
    }

    /// The retained edit history, for `Anchor::resolve` within this crate.
    pub(crate) fn edit_log(&self) -> &EditLog {
        &self.log
    }

    /// Returns line "idx" including its trailing newline, if any.
    ///
    /// `idx` clamps to the last line (consistent with the [`index`] module):
    /// a viewport off-by-one past the end returns the final line instead of
    /// panicking on the foreground thread.
    pub fn line(&self, idx: usize) -> String {
        self.rope.line(idx.min(self.line_count() - 1)).to_string()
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
    fn line_clamps_out_of_range_index_to_last_line() {
        // Regression (#107): line(99) used to panic inside ropey. The
        // index module clamps, so the read accessor clamps too.
        let b = Buffer::from_text("a\nb");
        assert_eq!(b.line(99), "b");
        assert_eq!(b.line(usize::MAX), "b");
        let empty = Buffer::from_text("");
        assert_eq!(empty.line(0), "");
        assert_eq!(empty.line(99), "");
        let trailing = Buffer::from_text("a\n");
        assert_eq!(trailing.line(2), "");
    }

    #[test]
    fn anchors_stay_consistent_across_replace() {
        let mut b = Buffer::from_text("hello world");
        let before = b.anchor_at(2, Bias::Left);
        let after = b.anchor_at(9, Bias::Right);
        b.replace(4..7, "XY");
        assert_eq!(
            b.edit_log_len() as u64,
            b.version() - b.edit_log_base_version()
        );
        assert_eq!(before.resolve(&b), 2);
        assert_eq!(after.resolve(&b), 8);
    }

    #[test]
    fn slice_replace_and_line_indexing() {
        let mut b = Buffer::from_text("héllo\nwörld\n");
        assert_eq!(b.slice(1..3), "él");
        assert_eq!(b.slice(0..0), "");
        b.replace(4..5, "o!");
        assert_eq!(b.text(), "héllo!\nwörld\n");
        assert_eq!(
            b.version(),
            2,
            "replace = delete + insert, one log entry each"
        );
        b.replace(6..6, "");
        assert_eq!(b.version(), 2, "no-op replace must not bump version");
        assert_eq!(b.line_of_char(0), 0);
        assert_eq!(b.line_of_char(6), 0);
        assert_eq!(b.line_of_char(7), 1);
        assert_eq!(b.line_of_char(b.len_chars()), 2);
        assert_eq!(b.line_start_char(0), 0);
        assert_eq!(b.line_start_char(1), 7);
        assert_eq!(b.line_start_char(2), b.len_chars());
    }
}
