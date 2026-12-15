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

/// Edit-log length at which automatic pruning kicks in. Every buffer
/// mutation records one small log entry for [`Anchor`] replay; once the
/// retained log passes this many entries the buffer drops all but the
/// newest [`EDIT_LOG_RETAINED`] entries (see
/// [`Buffer::prune_edit_log`]). This bounds the log — and therefore the
/// cost of [`Buffer::clone`] — on long-lived buffers, at the price of
/// approximate resolution for anchors older than the retained window
/// (the documented skip-and-clamp behaviour). 4096 entries is a few
/// tens of KiB: large enough that ordinary editing sessions never notice
/// it, small enough that a clone stays cheap.
pub const EDIT_LOG_PRUNE_THRESHOLD: usize = 4096;

/// Number of newest edit-log entries kept by automatic pruning when the
/// log passes [`EDIT_LOG_PRUNE_THRESHOLD`]. Anchors created within this
/// many edits of the current version keep resolving exactly.
pub const EDIT_LOG_RETAINED: usize = 1024;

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
        self.maybe_prune_edit_log();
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
        self.maybe_prune_edit_log();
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

    /// Resolves many anchors in one batch, with results identical to
    /// calling [`Anchor::resolve`] on each.
    ///
    /// This is the fast path when a frame touches many anchors at
    /// once (diagnostics, folds, selections over a long edit
    /// history): anchors are grouped by version and each large group
    /// sweeps its edit slice once in `O(edits * sqrt(anchors))`
    /// instead of replaying the full history per anchor. See the
    /// `anchor` module docs.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_buffer::{Bias, Buffer};
    /// let mut buffer = Buffer::from_text("hello world");
    /// let anchors: Vec<_> = (0..=11).map(|o| buffer.anchor_at(o, Bias::Right)).collect();
    /// buffer.insert(0, "say: ");
    /// assert_eq!(buffer.resolve_anchors(&anchors)[6], 11);
    /// ```
    pub fn resolve_anchors(&self, anchors: &[Anchor]) -> Vec<usize> {
        anchor::resolve_batch(self, anchors)
    }

    /// Drops edit-log history that only anchors older than `before_version`
    /// could still need, bounding memory growth on long-lived buffers.
    ///
    /// Mutations prune automatically (see [`EDIT_LOG_PRUNE_THRESHOLD`]);
    /// this remains for callers that hold only recent anchors and want
    /// the tightest possible log — e.g. before handing the buffer to a
    /// background snapshot consumer.
    pub fn prune_edit_log(&mut self, before_version: u64) {
        self.log.prune(before_version, self.version);
    }

    /// Automatic pruning, run after every recorded mutation: once the
    /// retained log passes [`EDIT_LOG_PRUNE_THRESHOLD`] entries, drop
    /// everything older than [`EDIT_LOG_RETAINED`] edits ago. The check
    /// is O(1) on the hot path (one length compare).
    fn maybe_prune_edit_log(&mut self) {
        if self.log.len() > EDIT_LOG_PRUNE_THRESHOLD {
            let keep_from = self.version.saturating_sub(EDIT_LOG_RETAINED as u64);
            self.log.prune(keep_from, self.version);
        }
    }

    /// A cheap immutable snapshot of the current text for background
    /// consumers (highlighting, search, git status): shares the rope
    /// (ropey clones are subtree-sharing, not copies) and load metadata,
    /// but starts with an *empty* edit log rebased at the current
    /// version, so it never copies potentially thousands of retained
    /// log entries the way [`Clone`] would.
    ///
    /// Anchors created on the snapshot (or on the source afterwards and
    /// resolved against the snapshot at the same version) resolve
    /// exactly; anchors predating the snapshot version take the
    /// documented approximate path on the snapshot — same as after a
    /// manual [`prune_edit_log`](Self::prune_edit_log) to the snapshot
    /// version. Edits made through the snapshot afterwards are tracked
    /// normally from its rebased horizon.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_buffer::{Bias, Buffer};
    ///
    /// let mut buffer = Buffer::from_text("hello world");
    /// let snap = buffer.snapshot();
    /// buffer.insert(0, "say: ");
    /// assert_eq!(snap.text(), "hello world");
    /// let anchor = snap.anchor_at(6, Bias::Left);
    /// assert_eq!(anchor.resolve(&snap), 6);
    /// ```
    pub fn snapshot(&self) -> Buffer {
        Buffer {
            rope: self.rope.clone(),
            version: self.version,
            meta: self.meta,
            log: EditLog::empty_at(self.version),
        }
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
    fn line_breaks_follow_ropey_cr_lines_semantics() {
        // Characterizes the line indexing `Buffer` exposes today. The
        // workspace enables ropey's `cr_lines` but not `unicode_lines`, so
        // only LF, CRLF (one break) and CR end a line, and a trailing break
        // still starts a final empty line. VT, FF, NEL, LS and PS are
        // ordinary characters. Pinned by the `rope_edits` fuzz target
        // (issue #31), whose model must agree exactly; the minimized fuzz
        // input is fuzz/corpus/rope_edits/seed-007.
        let cases: &[(&str, &[&str])] = &[
            ("", &[""]),
            ("a\n", &["a\n", ""]),
            ("a\r\nb", &["a\r\n", "b"]),
            ("a\rb", &["a\r", "b"]),
            ("a\u{b}b", &["a\u{b}b"]),
            ("a\u{c}b", &["a\u{c}b"]),
            ("a\u{85}b", &["a\u{85}b"]),
            ("a\u{2028}b", &["a\u{2028}b"]),
            ("a\u{2029}b", &["a\u{2029}b"]),
        ];
        for (text, expected_lines) in cases {
            let buffer = Buffer::from_text(text);
            assert_eq!(buffer.line_count(), expected_lines.len(), "{text:?}");
            for (idx, expected) in expected_lines.iter().enumerate() {
                assert_eq!(buffer.line(idx), *expected, "{text:?} line {idx}");
            }
        }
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

    #[test]
    fn edit_log_prunes_automatically_past_threshold() {
        // One-char appends at the end, well past the prune threshold.
        let edits = EDIT_LOG_PRUNE_THRESHOLD + 500;
        let mut b = Buffer::from_text("");
        let ancient = b.anchor_at(0, Bias::Left);
        for _ in 0..edits {
            let at = b.len_chars();
            b.insert(at, "x");
        }
        assert_eq!(b.version(), edits as u64);
        // The retained window is bounded: never more than threshold+1
        // entries, and the invariant still holds exactly.
        assert!(b.edit_log_len() <= EDIT_LOG_PRUNE_THRESHOLD + 1);
        assert_eq!(
            b.edit_log_len() as u64,
            b.version() - b.edit_log_base_version()
        );
        // Pruning actually engaged: the horizon advanced well past 0,
        // and the retained window is the newest slice of the log.
        assert!(b.edit_log_base_version() > 0);
        assert!(b.edit_log_base_version() + EDIT_LOG_RETAINED as u64 <= b.version());
        // Recent anchors still resolve exactly...
        let recent = b.anchor_at(b.len_chars() - 1, Bias::Left);
        let at = b.len_chars();
        b.insert(at, "y");
        assert_eq!(recent.resolve(&b), b.len_chars() - 2);
        // ...while the ancient anchor takes the approximate path and
        // still resolves somewhere sane instead of panicking.
        let resolved = ancient.resolve(&b);
        assert!(resolved <= b.len_chars());
        // A clone now copies at most threshold+1 log entries.
        let cloned = b.clone();
        assert_eq!(cloned.edit_log_len(), b.edit_log_len());
        assert_eq!(cloned.text(), b.text());
    }

    #[test]
    fn snapshot_rebases_the_edit_log() {
        let mut b = Buffer::from_text("hello world");
        for _ in 0..100 {
            let at = b.len_chars();
            b.insert(at, "!");
        }
        let pre_snapshot_anchor = b.anchor_at(5, Bias::Left);
        let snap = b.snapshot();
        assert_eq!(snap.version(), b.version());
        assert_eq!(snap.text(), b.text());
        assert_eq!(snap.edit_log_len(), 0);
        assert_eq!(snap.edit_log_base_version(), snap.version());
        // Anchors created on the snapshot resolve exactly through
        // further snapshot edits, and the source is unaffected.
        let anchor = snap.anchor_at(5, Bias::Right);
        let mut snap = snap;
        snap.insert(5, "say: ");
        assert_eq!(anchor.resolve(&snap), 10);
        assert_eq!(&snap.text()[..5], "hello");
        assert!(!b.text().contains("say:"));
        // A pre-snapshot anchor resolved against the snapshot at the
        // same version is unchanged (no edits replayed past the rebase).
        assert_eq!(pre_snapshot_anchor.resolve(&b), 5);
    }
}
