//! Stable positions that survive edits.
//!
//! An [`Anchor`] is a position in a [`Buffer`] captured at some buffer
//! version, together with a [`Bias`]. Unlike a raw offset it stays meaningful
//! after arbitrary insertions and deletions: [`Anchor::resolve`] replays the
//! buffer's edit log from the anchor's version to the buffer's current
//! version, transforming the offset through every intervening edit.
//!
//! Resolution is therefore `O(edits since anchor)` time and `O(1)` extra
//! space. The edit log itself grows by one small entry per edit, but
//! [`Buffer`] prunes it automatically once it passes
//! [`EDIT_LOG_PRUNE_THRESHOLD`](crate::EDIT_LOG_PRUNE_THRESHOLD) entries
//! (keeping the newest [`EDIT_LOG_RETAINED`](crate::EDIT_LOG_RETAINED)),
//! so long-lived buffers and their clones stay bounded; callers needing a
//! longer exact window for a specific anchor can still prune manually
//! with [`Buffer::prune_edit_log`](crate::Buffer::prune_edit_log) — or
//! not at all, accepting the documented approximate resolution for
//! anchors older than the retained window.
//!
//! Anchors are plain `Copy` values: they can be stored in selections,
//! diagnostics, folds, git hunks or any other consumer state, cloned freely,
//! and sent between threads. Only the buffer they were created from (or a
//! clone sharing its history) can resolve them exactly; resolving against an
//! unrelated buffer clamps into range instead of panicking.

use std::cmp::Ordering;
use std::ops::Range;

use crate::Buffer;

/// Which side of an insertion at the anchor's exact position the anchor
/// sticks to.
///
/// Bias only matters when text is inserted *exactly at* the anchored offset:
///
/// - [`Bias::Left`] — the anchor stays before the inserted text (it sticks to
///   the preceding character).
/// - [`Bias::Right`] — the anchor moves after the inserted text (it sticks to
///   the following character).
///
/// Insertions anywhere else shift or leave the anchor regardless of bias.
/// Deletions never depend on bias: an anchor inside a deleted range collapses
/// to the deletion start under either bias, because the character before the
/// range and the character after it end up adjacent at that same position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Bias {
    /// Stay before text inserted at the anchor position.
    ///
    /// This is the right bias for the start of a range (a diagnostic range, a
    /// selection end anchored at its first character, the opening of a fold):
    /// text typed at that boundary is *not* absorbed into the range.
    #[default]
    Left,
    /// Move after text inserted at the anchor position.
    ///
    /// This is the right bias for the end of a range: text typed at that
    /// boundary *is* absorbed into the range.
    Right,
}

/// A position in a [`Buffer`] that stays valid across edits.
///
/// Create anchors with [`Buffer::anchor_at`](crate::Buffer::anchor_at) (which
/// stamps the buffer's current version) and read them back with
/// [`Anchor::resolve`]. [`Anchor::new`] creates an anchor at version 0 — the
/// state of a freshly created buffer — which is convenient when the anchor
/// point is known before any edits happen.
///
/// # Examples
///
/// ```
/// use kestrel_buffer::{Anchor, Bias, Buffer};
/// let mut buffer = Buffer::from_text("hello");
/// let anchor = Anchor::new(5, Bias::Right);
/// buffer.insert(0, "say: ");
/// assert_eq!(anchor.resolve(&buffer), 10);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Anchor {
    offset: usize,
    bias: Bias,
    version: u64,
}

impl Anchor {
    /// Creates an anchor at `offset` in version 0 of a buffer (the state
    /// before any edits), with the given `bias`.
    ///
    /// Prefer [`Buffer::anchor_at`](crate::Buffer::anchor_at) when anchoring
    /// in a buffer that has already been edited: `new` cannot see the
    /// buffer, so it always assumes version 0 and would replay edits the
    /// offset was never meant to cross.
    ///
    /// No bounds checking happens here (there is no buffer to check
    /// against); [`Anchor::resolve`] clamps the result into the buffer's
    /// current bounds.
    pub const fn new(offset: usize, bias: Bias) -> Self {
        Self {
            offset,
            bias,
            version: 0,
        }
    }

    /// Creates an anchor stamped with an explicit buffer `version`.
    /// Used by `Buffer::anchor_at`; not part of the public API because
    /// forging a version produces meaningless resolution.
    pub(crate) const fn at_version(offset: usize, bias: Bias, version: u64) -> Self {
        Self {
            offset,
            bias,
            version,
        }
    }

    /// The offset this anchor was created at, in the buffer version it was
    /// created at. For diagnostics and tests; use
    /// [`Anchor::resolve`] for the current position.
    pub const fn offset(&self) -> usize {
        self.offset
    }

    /// The bias this anchor was created with.
    pub const fn bias(&self) -> Bias {
        self.bias
    }

    /// The buffer version this anchor was created at.
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Resolves this anchor to a char offset in `buffer`'s current text.
    ///
    /// Replays every edit recorded since the anchor's version, transforming
    /// the offset through each insertion and deletion, in
    /// `O(edits since anchor)` time. The result is always within
    /// `0..=buffer.len_chars()`:
    ///
    /// - An anchor created with an out-of-range offset (or resolved against
    ///   a shorter, unrelated buffer) clamps to the nearest bound instead
    ///   of panicking.
    /// - An anchor whose version is *newer* than the buffer's cannot be
    ///   replayed backwards; its stored offset clamps into range.
    /// - An anchor older than the buffer's pruned edit-log horizon (see
    ///   [`Buffer::prune_edit_log`](crate::Buffer::prune_edit_log)) resolves
    ///   approximately: edits before the horizon are skipped, then the
    ///   result clamps into range. Prune only past versions no live anchor
    ///   still needs.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_buffer::{Bias, Buffer};
    /// let mut buffer = Buffer::from_text("hello world");
    /// let world = buffer.anchor_at(6, Bias::Left);
    /// buffer.insert(0, "say: ");
    /// assert_eq!(world.resolve(&buffer), 11);
    /// buffer.delete(0..5);
    /// assert_eq!(world.resolve(&buffer), 6);
    /// assert_eq!(&buffer.text()[world.resolve(&buffer)..], "world");
    /// ```
    pub fn resolve(&self, buffer: &Buffer) -> usize {
        let mut offset = self.offset;
        if self.version <= buffer.version() {
            for edit in buffer.edit_log().edits_since(self.version) {
                offset = edit.transform(offset, self.bias);
            }
        }
        offset.min(buffer.len_chars())
    }
}

impl Bias {
    fn rank(self) -> u8 {
        match self {
            Bias::Left => 0,
            Bias::Right => 1,
        }
    }
}

/// Resolves many anchors against `buffer` in one batch; the batch
/// counterpart of [`Anchor::resolve`] with identical results.
///
/// Per-anchor resolution replays `O(edits since anchor)` per anchor,
/// so resolving 10k anchors after 1k edits costs 10M transforms.
/// The batch path groups anchors by version and bias and, for each
/// group large enough to repay the setup, sweeps the group's edit
/// slice *once* over the anchors sorted by offset: within one bias
/// transforms preserve that order, and each edit touches a
/// contiguous index range of the sorted array (a suffix shift plus,
/// for a right-biased group, the anchors exactly at an insertion
/// point; a `range-assign` to the deletion start plus a suffix
/// shift for a deletion). Splitting by bias is essential: mixed
/// biases are *not* order-preserving (a right-biased anchor before
/// a character and a left-biased anchor after it collapse to the
/// same offset under a deletion, then split at the next insertion
/// there). A sqrt-decomposition with per-block lazy add/assign
/// applies each edit in `O(num_blocks + block_size)` instead of
/// `O(anchors)`, so the batch is `O(anchors + edits * sqrt(anchors))`.
/// Small groups fall back to per-anchor replay, where the sweep's
/// setup would not pay for itself.
pub(crate) fn resolve_batch(buffer: &Buffer, anchors: &[Anchor]) -> Vec<usize> {
    let mut results = vec![0usize; anchors.len()];
    if anchors.is_empty() {
        return results;
    }
    let len = buffer.len_chars();
    // Sort anchor indices by (version, offset, bias): groups sharing a
    // version are contiguous and already in batch-sweep order.
    let mut order: Vec<usize> = (0..anchors.len()).collect();
    order.sort_by_key(|&i| {
        let anchor = &anchors[i];
        (anchor.version, anchor.offset, anchor.bias.rank())
    });

    let mut group_start = 0;
    while group_start < order.len() {
        let version = anchors[order[group_start]].version;
        let mut group_end = group_start + 1;
        while group_end < order.len() && anchors[order[group_end]].version == version {
            group_end += 1;
        }
        let group = &order[group_start..group_end];
        // Future-version anchors and groups with no edits to replay
        // take the plain per-anchor path (which also clamps).
        let edits: &[Edit] = if version <= buffer.version() {
            buffer.edit_log().edits_since(version)
        } else {
            &[]
        };
        if edits.is_empty() || group.len() < 64 {
            for &i in group {
                results[i] = anchors[i].resolve(buffer);
            }
        } else {
            for bias in [Bias::Left, Bias::Right] {
                // `group` is offset-sorted, so the filtered
                // subsequence is too.
                let sub: Vec<usize> = group
                    .iter()
                    .copied()
                    .filter(|&i| anchors[i].bias == bias)
                    .collect();
                if sub.len() < 8 {
                    for &i in &sub {
                        results[i] = anchors[i].resolve(buffer);
                    }
                    continue;
                }
                let mut sweep =
                    BatchSweep::new(sub.iter().map(|&i| anchors[i].offset as i128).collect());
                for edit in edits {
                    sweep.apply(*edit, bias);
                }
                sweep.materialize();
                for (slot, &i) in sub.iter().enumerate() {
                    let value = sweep.vals[slot];
                    results[i] = if value <= 0 {
                        0
                    } else if value >= len as i128 {
                        len
                    } else {
                        value as usize
                    };
                }
            }
        }
        group_start = group_end;
    }
    results
}

/// Sorted anchors under a sequence of edits, with sqrt-decomposition
/// lazy range-add / range-assign so each edit costs
/// `O(num_blocks + block_size)` regardless of the anchor count.
///
/// Invariant: effective values stay sorted non-decreasing (every
/// transform is monotone), which is what makes the binary searches
/// and the contiguous-range updates valid. Values are `i128` so
/// forged near-`usize::MAX` offsets cannot overflow mid-sweep; the
/// final clamp to the buffer length absorbs the difference from the
/// saturating arithmetic in [`Edit::transform`] (thresholds compared
/// during the sweep are real buffer offsets, far from `usize::MAX`).
struct BatchSweep {
    /// Base values, meaningful only for blocks without an assignment.
    vals: Vec<i128>,
    block_size: usize,
    lazy_add: Vec<i128>,
    /// Whole-block collapse target, if the block was assign-updated.
    assign: Vec<Option<i128>>,
}

impl BatchSweep {
    fn new(sorted: Vec<i128>) -> Self {
        let n = sorted.len();
        // ~64 blocks: per-edit block scan and per-partial-block scan
        // stay balanced for both small and large groups.
        let block_size = (n / 64).clamp(16, 256);
        let blocks = n.div_ceil(block_size);
        Self {
            vals: sorted,
            block_size,
            lazy_add: vec![0; blocks],
            assign: vec![None; blocks],
        }
    }

    fn effective(&self, i: usize) -> i128 {
        let block = i / self.block_size;
        match self.assign[block] {
            Some(base) => base + self.lazy_add[block],
            None => self.vals[i] + self.lazy_add[block],
        }
    }

    /// First index whose effective value is `>= target`.
    fn lower_bound_value(&self, target: i128) -> usize {
        let (mut lo, mut hi) = (0, self.vals.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.effective(mid) < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn push_block(&mut self, block: usize) {
        let start = block * self.block_size;
        let end = (start + self.block_size).min(self.vals.len());
        if let Some(base) = self.assign[block].take() {
            let value = base + self.lazy_add[block];
            for slot in &mut self.vals[start..end] {
                *slot = value;
            }
            self.lazy_add[block] = 0;
        } else if self.lazy_add[block] != 0 {
            let add = self.lazy_add[block];
            for slot in &mut self.vals[start..end] {
                *slot += add;
            }
            self.lazy_add[block] = 0;
        }
    }

    fn materialize(&mut self) {
        for block in 0..self.assign.len() {
            self.push_block(block);
        }
    }

    fn range_add(&mut self, range: Range<usize>, delta: i128) {
        let (l, r) = (range.start, range.end);
        if l >= r || delta == 0 {
            return;
        }
        let bs = self.block_size;
        let (bl, br) = (l / bs, (r - 1) / bs);
        if bl == br {
            self.push_block(bl);
            for slot in &mut self.vals[l..r] {
                *slot += delta;
            }
            return;
        }
        let left_end = (bl + 1) * bs;
        self.push_block(bl);
        for slot in &mut self.vals[l..left_end] {
            *slot += delta;
        }
        for add in &mut self.lazy_add[bl + 1..br] {
            *add += delta;
        }
        let right_start = br * bs;
        self.push_block(br);
        for slot in &mut self.vals[right_start..r] {
            *slot += delta;
        }
    }

    fn range_assign(&mut self, range: Range<usize>, value: i128) {
        let (l, r) = (range.start, range.end);
        if l >= r {
            return;
        }
        let bs = self.block_size;
        let (bl, br) = (l / bs, (r - 1) / bs);
        if bl == br {
            self.push_block(bl);
            for slot in &mut self.vals[l..r] {
                *slot = value;
            }
            return;
        }
        let left_end = (bl + 1) * bs;
        self.push_block(bl);
        for slot in &mut self.vals[l..left_end] {
            *slot = value;
        }
        for (assign, add) in self.assign[bl + 1..br]
            .iter_mut()
            .zip(&mut self.lazy_add[bl + 1..br])
        {
            *assign = Some(value);
            *add = 0;
        }
        let right_start = br * bs;
        self.push_block(br);
        for slot in &mut self.vals[right_start..r] {
            *slot = value;
        }
    }

    /// Applies one edit to every anchor of one bias, mirroring
    /// [`Edit::transform`] on the sorted array.
    fn apply(&mut self, edit: Edit, bias: Bias) {
        let n = self.vals.len();
        match edit {
            Edit::Insert { at, len } => {
                if len == 0 {
                    return;
                }
                let at = at as i128;
                // Anchors past the insertion shift; a right-biased
                // group exactly at it moves with the inserted text.
                // Both ranges are contiguous: the array holds one
                // bias, whose transforms preserve offset order.
                let first_at = self.lower_bound_value(at);
                let first_after = self.lower_bound_value(at + 1);
                if bias == Bias::Right {
                    self.range_add(first_at..first_after, len as i128);
                }
                self.range_add(first_after..n, len as i128);
            }
            Edit::Delete { start, end } => {
                if end <= start {
                    return;
                }
                let (start, end) = (start as i128, end as i128);
                let first_in = self.lower_bound_value(start);
                let first_after = self.lower_bound_value(end);
                self.range_assign(first_in..first_after, start);
                self.range_add(first_after..n, start - end);
            }
        }
    }
}

/// One recorded mutation, in the coordinates of the buffer *before* the
/// edit was applied. Exactly one `Edit` is recorded per version bump, so
/// `log[i]` transitions version `base + i` to `base + i + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edit {
    /// `len` chars were inserted at `at`.
    Insert { at: usize, len: usize },
    /// Chars in `[start, end)` were deleted.
    Delete { start: usize, end: usize },
}

impl Edit {
    /// Maps a pre-edit `offset` to its post-edit position.
    ///
    /// Insertions at exactly `offset` are the only bias-sensitive case.
    /// Deletions are bias-independent by construction (see [`Bias`]).
    /// Saturating arithmetic keeps even forged anchors (created via
    /// [`Anchor::new`] with a huge offset) from overflowing; `resolve`
    /// clamps the final result into range regardless.
    pub(crate) fn transform(&self, offset: usize, bias: Bias) -> usize {
        match *self {
            Edit::Insert { at, len } => match at.cmp(&offset) {
                Ordering::Less => offset.saturating_add(len),
                Ordering::Greater => offset,
                Ordering::Equal => match bias {
                    Bias::Left => offset,
                    Bias::Right => offset.saturating_add(len),
                },
            },
            Edit::Delete { start, end } => {
                if offset < start {
                    offset
                } else if offset >= end {
                    offset.saturating_sub(end - start)
                } else {
                    start
                }
            }
        }
    }
}

/// Append-only history of a buffer's edits, minus any pruned prefix.
///
/// Invariant: `edits.len() as u64 == current_version - base_version`, and
/// `edits[i]` is the edit that moved the buffer from version
/// `base_version + i` to `base_version + i + 1`.
#[derive(Debug, Clone, Default)]
pub(crate) struct EditLog {
    base_version: u64,
    edits: Vec<Edit>,
}

impl EditLog {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// An empty log whose horizon is `version`: the starting point for a
    /// snapshot taken at that version, where anchors created afterwards
    /// resolve exactly and older anchors take the documented approximate
    /// (skip-and-clamp) path.
    pub(crate) fn empty_at(version: u64) -> Self {
        Self {
            base_version: version,
            edits: Vec::new(),
        }
    }

    /// Appends the edit that the caller is about to apply (and then
    /// records by bumping the buffer version).
    pub(crate) fn record(&mut self, edit: Edit) {
        self.edits.push(edit);
    }

    /// The oldest buffer version anchors can still resolve exactly from.
    pub(crate) fn base_version(&self) -> u64 {
        self.base_version
    }

    /// Number of edits currently retained.
    pub(crate) fn len(&self) -> usize {
        self.edits.len()
    }

    /// Drops every edit needed only by anchors older than
    /// `before_version`. Never prunes past `current_version`.
    pub(crate) fn prune(&mut self, before_version: u64, current_version: u64) {
        let target = before_version.min(current_version);
        if target <= self.base_version {
            return;
        }
        let drop_n = ((target - self.base_version) as usize).min(self.edits.len());
        self.edits.drain(..drop_n);
        self.base_version += drop_n as u64;
    }

    /// The slice of edits that take a `version`-era offset to the current
    /// version. Empty when `version` is at or past the current version;
    /// starts at the retained horizon when `version` predates it (the
    /// documented approximate path for pruned anchors).
    pub(crate) fn edits_since(&self, version: u64) -> &[Edit] {
        let start = version
            .saturating_sub(self.base_version)
            .min(self.edits.len() as u64) as usize;
        &self.edits[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    // ---- hand-computed semantics -------------------------------------
    // Every expectation below is derived from the Bias documentation by
    // hand, independent of the implementation, to pin the contract.

    #[test]
    fn insert_before_anchor_shifts_both_biases() {
        let mut b = Buffer::from_text("abcd");
        let left = b.anchor_at(3, Bias::Left);
        let right = b.anchor_at(3, Bias::Right);
        b.insert(1, "XY");
        assert_eq!(left.resolve(&b), 5);
        assert_eq!(right.resolve(&b), 5);
    }

    #[test]
    fn insert_after_anchor_leaves_it() {
        let mut b = Buffer::from_text("abcd");
        let left = b.anchor_at(1, Bias::Left);
        let right = b.anchor_at(1, Bias::Right);
        b.insert(3, "XY");
        assert_eq!(left.resolve(&b), 1);
        assert_eq!(right.resolve(&b), 1);
    }

    #[test]
    fn insert_at_anchor_respects_bias() {
        let mut b = Buffer::from_text("abcd");
        let left = b.anchor_at(2, Bias::Left);
        let right = b.anchor_at(2, Bias::Right);
        b.insert(2, "XY");
        assert_eq!(b.text(), "abXYcd");
        // Left stays before the inserted text; Right moves past it.
        assert_eq!(left.resolve(&b), 2);
        assert_eq!(right.resolve(&b), 4);
    }

    #[test]
    fn delete_before_anchor_shifts_it_back() {
        let mut b = Buffer::from_text("abcdef");
        let left = b.anchor_at(5, Bias::Left);
        let right = b.anchor_at(5, Bias::Right);
        b.delete(1..3);
        assert_eq!(left.resolve(&b), 3);
        assert_eq!(right.resolve(&b), 3);
    }

    #[test]
    fn delete_after_anchor_leaves_it() {
        let mut b = Buffer::from_text("abcdef");
        let a = b.anchor_at(1, Bias::Left);
        b.delete(3..5);
        assert_eq!(a.resolve(&b), 1);
    }

    #[test]
    fn delete_containing_anchor_collapses_to_deletion_start() {
        let mut b = Buffer::from_text("abcdefgh");
        // Interior of the range, both biases.
        let inside_left = b.anchor_at(4, Bias::Left);
        let inside_right = b.anchor_at(4, Bias::Right);
        // Exactly at the deletion start and end boundaries.
        let at_start = b.anchor_at(2, Bias::Right);
        let at_end = b.anchor_at(6, Bias::Left);
        b.delete(2..6);
        assert_eq!(b.text(), "abgh");
        assert_eq!(inside_left.resolve(&b), 2);
        assert_eq!(inside_right.resolve(&b), 2);
        assert_eq!(at_start.resolve(&b), 2);
        assert_eq!(at_end.resolve(&b), 2);
    }

    #[test]
    fn replace_via_delete_then_insert_uses_bias_at_insert() {
        let mut b = Buffer::from_text("hello world");
        let left_at_end = b.anchor_at(7, Bias::Left); // just after "wor"
        let right_at_end = b.anchor_at(7, Bias::Right);
        // Replace "wor" (chars 6..7 is 'w'... use 6..9 "wor") with "XY":
        // delete collapses both anchors to 6, the insert at 6 then splits
        // them by bias.
        b.delete(6..9);
        assert_eq!(b.text(), "hello ld");
        b.insert(6, "XY");
        assert_eq!(b.text(), "hello XYld");
        assert_eq!(left_at_end.resolve(&b), 6);
        assert_eq!(right_at_end.resolve(&b), 8);
    }

    #[test]
    fn anchors_at_buffer_edges() {
        let mut b = Buffer::from_text("abc");
        let start_left = b.anchor_at(0, Bias::Left);
        let start_right = b.anchor_at(0, Bias::Right);
        let end_left = b.anchor_at(3, Bias::Left);
        let end_right = b.anchor_at(3, Bias::Right);
        b.insert(0, "X");
        assert_eq!(start_left.resolve(&b), 0);
        assert_eq!(start_right.resolve(&b), 1);
        assert_eq!(end_left.resolve(&b), 4);
        assert_eq!(end_right.resolve(&b), 4);
        b.insert(4, "Y"); // append at (new) end
        assert_eq!(end_left.resolve(&b), 4);
        assert_eq!(end_right.resolve(&b), 5);
        assert_eq!(b.text(), "XabcY");
    }

    #[test]
    fn sequential_edits_replay_in_order() {
        let mut b = Buffer::from_text("the quick brown fox");
        let fox = b.anchor_at(16, Bias::Left); // 'f' of "fox"
        b.insert(0, "say: ");
        assert_eq!(fox.resolve(&b), 21);
        b.delete(0..5);
        assert_eq!(fox.resolve(&b), 16);
        b.insert(16, "red ");
        // Left bias: the anchor stays before text inserted at its position,
        // so it resolves to the "r" of "red" — the inserted text is after it.
        assert_eq!(fox.resolve(&b), 16);
        assert_eq!(&b.text()[fox.resolve(&b)..], "red fox");
        b.delete(4..10); // remove "quick "
        assert_eq!(fox.resolve(&b), 10);
        assert_eq!(&b.text()[fox.resolve(&b)..], "red fox");
    }

    #[test]
    fn anchor_created_mid_history_ignores_earlier_edits() {
        let mut b = Buffer::from_text("abcd");
        b.insert(0, "XYZ"); // buffer now "XYZabcd", version 1
        let a = b.anchor_at(5, Bias::Left); // 'c'
        assert_eq!(a.version(), 1);
        b.insert(0, "q");
        assert_eq!(a.resolve(&b), 6);
        b.delete(0..2);
        assert_eq!(a.resolve(&b), 4);
        assert_eq!(&b.text()[a.resolve(&b)..], "cd");
    }

    #[test]
    fn empty_edits_do_not_move_anchors() {
        let mut b = Buffer::from_text("abc");
        let a = b.anchor_at(2, Bias::Right);
        let v = b.version();
        b.insert(2, "");
        b.delete(1..1);
        // Version still advances by one per call (one log entry each),
        // which keeps version <-> log indexing exact.
        assert_eq!(b.version(), v + 2);
        assert_eq!(b.edit_log_len(), 2);
        assert_eq!(a.resolve(&b), 2);
    }

    #[test]
    fn offsets_are_char_offsets_not_bytes() {
        let mut b = Buffer::from_text("a🦀b");
        assert_eq!(b.len_chars(), 3);
        let after_crab = b.anchor_at(2, Bias::Left); // 'b'
        let crab_right = b.anchor_at(1, Bias::Right); // sticks to the 🦀 at 1
        b.insert(1, "🦀🦀"); // two more crabs before the original 🦀
        assert_eq!(after_crab.resolve(&b), 4);
        // Right bias tracks the original 🦀 to its new index, 3.
        assert_eq!(crab_right.resolve(&b), 3);
        assert_eq!(b.text(), "a🦀🦀🦀b");
    }

    #[test]
    fn resolve_clamps_out_of_range_and_foreign_anchors() {
        let b = Buffer::from_text("abc");
        // Forged offset far past the end: clamps, never panics.
        assert_eq!(Anchor::new(999, Bias::Left).resolve(&b), 3);
        assert_eq!(Anchor::new(usize::MAX, Bias::Right).resolve(&b), 3);
        // Anchor from a more-edited buffer resolved against a fresh one:
        // version is in the future, so resolution clamps its raw offset.
        let mut other = Buffer::from_text("0123456789");
        other.insert(0, "ab");
        let future = other.anchor_at(8, Bias::Left);
        assert_eq!(future.resolve(&b), 3);
        // anchor_at itself clamps to the buffer length at creation.
        let clamped = b.anchor_at(999, Bias::Left);
        assert_eq!(clamped.offset(), 3);
        assert_eq!(clamped.resolve(&b), 3);
    }

    #[test]
    fn prune_keeps_recent_anchors_exact_and_old_anchors_clamped() {
        let mut b = Buffer::from_text("abcdefghij");
        let old = b.anchor_at(8, Bias::Left); // created at version 0
        b.insert(0, "XYZ"); // v1, len 13
        let recent = b.anchor_at(11, Bias::Left); // 'h' after shift
        assert_eq!(recent.resolve(&b), 11);

        // Prune everything before version 1: `recent` (v1) stays exact.
        b.prune_edit_log(1);
        assert_eq!(b.edit_log_base_version(), 1);
        assert_eq!(b.edit_log_len(), 0);
        assert_eq!(recent.resolve(&b), 11);

        // `old` predates the horizon: its offset is taken as-is at the
        // horizon version and clamped — documented approximate behaviour.
        assert_eq!(old.resolve(&b), 8);

        // Pruning past the current version clamps to the current version.
        b.prune_edit_log(999);
        assert_eq!(b.edit_log_base_version(), b.version());
        assert_eq!(recent.resolve(&b), 11);
    }

    #[test]
    fn anchor_tracks_substring_through_edits() {
        let mut b = Buffer::from_text("hello world, hello kestrel");
        let second_hello = b.anchor_at(13, Bias::Left);
        b.insert(0, "say: ");
        b.delete(5..12); // remove the first "hello w" region start
        let resolved = second_hello.resolve(&b);
        assert_eq!(&b.text()[resolved..resolved + 5], "hello");
    }

    #[test]
    fn edit_transform_boundaries_directly() {
        // Deleted-range interior collapses under both biases.
        let del = Edit::Delete { start: 2, end: 6 };
        for bias in [Bias::Left, Bias::Right] {
            assert_eq!(del.transform(0, bias), 0);
            assert_eq!(del.transform(2, bias), 2);
            assert_eq!(del.transform(4, bias), 2);
            assert_eq!(del.transform(6, bias), 2);
            assert_eq!(del.transform(9, bias), 5);
        }
        let ins = Edit::Insert { at: 3, len: 5 };
        assert_eq!(ins.transform(3, Bias::Left), 3);
        assert_eq!(ins.transform(3, Bias::Right), 8);
        assert_eq!(ins.transform(4, Bias::Left), 9);
        assert_eq!(ins.transform(2, Bias::Right), 2);
    }

    // ---- batch resolution ----------------------------------------------

    #[test]
    fn batch_resolve_matches_hand_computed_cases() {
        let mut b = Buffer::from_text("abcdefghij");
        // 70 anchors at version 0 (past the sweep threshold), both
        // biases at every offset, so block boundaries at 16 and the
        // assign/add paths are all exercised.
        let mut anchors: Vec<Anchor> = Vec::new();
        for offset in 0..=10 {
            for _ in 0..7 {
                anchors.push(b.anchor_at(offset, Bias::Left));
                anchors.push(b.anchor_at(offset, Bias::Right));
            }
        }
        b.insert(3, "XYZ"); // "abcXYZdefghij"
        b.delete(5..8); // remove "Zde" -> "abcXYfghij"
        b.insert(0, ">>");
        let expected: Vec<usize> = anchors.iter().map(|a| a.resolve(&b)).collect();
        assert_eq!(b.resolve_anchors(&anchors), expected);
        assert_eq!(b.text(), ">>abcXYfghij");
    }

    #[test]
    fn batch_resolve_across_versions_and_empty() {
        let mut b = Buffer::from_text("hello world");
        let early: Vec<Anchor> = (0..70).map(|i| b.anchor_at(i % 12, Bias::Right)).collect();
        b.insert(0, "say: ");
        let late: Vec<Anchor> = (0..70).map(|i| b.anchor_at(i % 18, Bias::Left)).collect();
        b.delete(0..5);
        // Interleave the two version groups; results must come back
        // in input order, each matching per-anchor resolution.
        let mut mixed: Vec<Anchor> = Vec::new();
        for pair in early.iter().zip(&late) {
            mixed.push(*pair.0);
            mixed.push(*pair.1);
        }
        let expected: Vec<usize> = mixed.iter().map(|a| a.resolve(&b)).collect();
        assert_eq!(b.resolve_anchors(&mixed), expected);
        assert_eq!(b.resolve_anchors(&[]), Vec::<usize>::new());
        // Forged far-future offsets clamp exactly like `resolve`.
        let forged = vec![Anchor::new(usize::MAX, Bias::Right)];
        assert_eq!(b.resolve_anchors(&forged), vec![b.len_chars()]);
    }

    #[test]
    fn batch_resolve_large_group_through_many_edits_matches() {
        // 1,000 anchors over 200 edits: the sweep path (not the
        // small-group fallback) must still agree anchor-for-anchor.
        let mut b = Buffer::from_text(&"a".repeat(500));
        let anchors: Vec<Anchor> = (0..1000)
            .map(|i| {
                let bias = if i % 2 == 0 { Bias::Left } else { Bias::Right };
                b.anchor_at(i * 500 / 1000, bias)
            })
            .collect();
        let mut state: u64 = 0x853c_49e6_748f_ea9b;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for i in 0..200 {
            let pos = next() % b.len_chars().max(1);
            if i % 3 == 2 {
                b.delete(pos..pos + 1);
            } else {
                b.insert(pos, "xy");
            }
        }
        let expected: Vec<usize> = anchors.iter().map(|a| a.resolve(&b)).collect();
        assert_eq!(b.resolve_anchors(&anchors), expected);
    }

    // ---- naive identity model -----------------------------------------
    //
    // The oracle below tracks buffer cells by *identity* (a linked list
    // with tombstones), not by replaying offset transforms. A Left anchor
    // is modelled as "just after cell X" and a Right anchor as "just
    // before cell Y"; resolving walks tombstone links to the nearest live
    // neighbour. This encodes the Bias contract from first principles
    // ("sticks to the preceding/following character") independently of the
    // production transform-replay implementation, so a shared
    // misunderstanding cannot cancel out. The model's live text is also
    // asserted equal to the buffer text after every step, which catches
    // oracle bugs masquerading as anchor mismatches.

    #[derive(Debug, Clone)]
    struct ModelCell {
        ch: char,
        alive: bool,
        prev: Option<usize>,
        next: Option<usize>,
    }

    #[derive(Debug, Clone, Copy)]
    enum ModelAnchor {
        /// Just after this cell (or at BOF for `None`).
        After(Option<usize>),
        /// Just before this cell (or at EOF for `None`).
        Before(Option<usize>),
    }

    struct NaiveModel {
        cells: Vec<ModelCell>,
        head: Option<usize>,
        tail: Option<usize>,
        live_len: usize,
    }

    impl NaiveModel {
        fn new(text: &[char]) -> Self {
            let mut model = Self {
                cells: Vec::new(),
                head: None,
                tail: None,
                live_len: 0,
            };
            model.insert(0, text);
            model
        }

        fn live_ids(&self) -> Vec<usize> {
            let mut ids = Vec::with_capacity(self.live_len);
            let mut cur = self.head;
            while let Some(id) = cur {
                ids.push(id);
                cur = self.cells[id].next;
            }
            ids
        }

        fn text(&self) -> String {
            self.live_ids()
                .iter()
                .map(|&id| self.cells[id].ch)
                .collect()
        }

        fn id_at(&self, live_index: usize) -> Option<usize> {
            self.live_ids().get(live_index).copied()
        }

        fn index_of(&self, id: usize) -> usize {
            self.live_ids().iter().position(|&x| x == id).unwrap()
        }

        fn insert(&mut self, at: usize, text: &[char]) {
            let at = at.min(self.live_len);
            let prev_id = if at == 0 { None } else { self.id_at(at - 1) };
            let next_id = self.id_at(at);
            let mut prev = prev_id;
            let mut first_new: Option<usize> = None;
            for &ch in text {
                let id = self.cells.len();
                if first_new.is_none() {
                    first_new = Some(id);
                }
                self.cells.push(ModelCell {
                    ch,
                    alive: true,
                    prev,
                    next: next_id,
                });
                if let Some(p) = prev {
                    self.cells[p].next = Some(id);
                }
                prev = Some(id);
                self.live_len += 1;
            }
            if let Some(n) = next_id {
                self.cells[n].prev = prev;
            }
            if prev_id.is_none() {
                self.head = first_new.or(next_id);
            }
            if next_id.is_none() {
                // `prev` is the last new cell, or `prev_id` when the
                // inserted text was empty.
                self.tail = prev;
            }
        }

        fn delete(&mut self, start: usize, len: usize) {
            let start = start.min(self.live_len);
            let len = len.min(self.live_len - start);
            if len == 0 {
                return;
            }
            let ids = self.live_ids();
            let prev_id = if start == 0 {
                None
            } else {
                Some(ids[start - 1])
            };
            let next_id = ids.get(start + len).copied();
            for &id in &ids[start..start + len] {
                // Tombstone: prev/next intentionally keep pointing at the
                // neighbours that were live at deletion time. Walking
                // those links visits cells in decreasing/increasing order
                // and ends at a still-live cell or the list edge.
                self.cells[id].alive = false;
            }
            if let Some(p) = prev_id {
                self.cells[p].next = next_id;
            } else {
                self.head = next_id;
            }
            if let Some(n) = next_id {
                self.cells[n].prev = prev_id;
            } else {
                self.tail = prev_id;
            }
            self.live_len -= len;
        }

        fn anchor_at(&self, offset: usize, bias: Bias) -> ModelAnchor {
            let offset = offset.min(self.live_len);
            match bias {
                Bias::Left => {
                    let prev = if offset == 0 {
                        None
                    } else {
                        self.id_at(offset - 1)
                    };
                    ModelAnchor::After(prev)
                }
                Bias::Right => ModelAnchor::Before(self.id_at(offset)),
            }
        }

        fn resolve(&self, anchor: &ModelAnchor) -> usize {
            match *anchor {
                ModelAnchor::After(None) => 0,
                ModelAnchor::After(Some(id)) => {
                    let mut cur = Some(id);
                    while let Some(c) = cur {
                        if self.cells[c].alive {
                            return self.index_of(c) + 1;
                        }
                        cur = self.cells[c].prev;
                    }
                    0
                }
                ModelAnchor::Before(None) => self.live_len,
                ModelAnchor::Before(Some(id)) => {
                    let mut cur = Some(id);
                    while let Some(c) = cur {
                        if self.cells[c].alive {
                            return self.index_of(c);
                        }
                        cur = self.cells[c].next;
                    }
                    self.live_len
                }
            }
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Insert { at: usize, text: Vec<char> },
        Delete { start: usize, len: usize },
    }

    fn small_char() -> Gen<char> {
        gens::char_range('a'..='c')
    }

    fn op_strategy() -> Gen<Op> {
        gens::one_of(vec![
            gens::tuple((gens::usize_range(0..=29), gens::vec(small_char(), 0..=3)))
                .map(|(at, text)| Op::Insert { at, text }),
            gens::tuple((gens::usize_range(0..=29), gens::usize_range(0..=9)))
                .map(|(start, len)| Op::Delete { start, len }),
        ])
    }

    fn apply_op(buffer: &mut Buffer, model: &mut NaiveModel, op: &Op) {
        match op {
            Op::Insert { at, text } => {
                let at = (*at).min(model.live_len);
                let text_string: String = text.iter().collect();
                buffer.insert(at, &text_string);
                model.insert(at, text);
            }
            Op::Delete { start, len } => {
                let start = (*start).min(model.live_len);
                let len = (*len).min(model.live_len - start);
                buffer.delete(start..start + len);
                model.delete(start, len);
            }
        }
    }

    type AnchorTrackCase = (Vec<char>, Vec<Op>, Vec<(usize, usize, bool)>);

    /// Random edit sequences with anchors created at random points in
    /// the history must resolve exactly as the identity model predicts.
    #[test]
    fn anchors_track_naive_model() {
        property(
            gens::tuple((
                gens::vec(small_char(), 0..20),
                gens::vec(op_strategy(), 0..40),
                gens::vec(
                    gens::tuple((
                        gens::usize_range(0..=44),
                        gens::usize_range(0..=29),
                        gens::bool(),
                    )),
                    0..10,
                ),
            )),
            |_cx, (initial, ops, specs): AnchorTrackCase| {
                let initial_text: String = initial.iter().collect();
                let mut buffer = Buffer::from_text(&initial_text);
                let mut model = NaiveModel::new(&initial);
                let mut created: Vec<(Anchor, ModelAnchor)> = Vec::new();

                let create_due =
                    |step: usize,
                     buffer: &Buffer,
                     model: &NaiveModel,
                     created: &mut Vec<(Anchor, ModelAnchor)>| {
                        for &(after, offset, right_bias) in &specs {
                            if after == step {
                                let bias = if right_bias { Bias::Right } else { Bias::Left };
                                let offset = offset.min(model.live_len);
                                created.push((
                                    buffer.anchor_at(offset, bias),
                                    model.anchor_at(offset, bias),
                                ));
                            }
                        }
                    };

                for (step, op) in ops.iter().enumerate() {
                    create_due(step, &buffer, &model, &mut created);
                    apply_op(&mut buffer, &mut model, op);
                    prop_assert_eq!(buffer.len_chars(), model.live_len);
                    prop_assert_eq!(buffer.text(), model.text());
                }
                // Anchors scheduled at or past the end are created at the end.
                for &(after, offset, right_bias) in &specs {
                    if after >= ops.len() {
                        let bias = if right_bias { Bias::Right } else { Bias::Left };
                        let offset = offset.min(model.live_len);
                        created.push((
                            buffer.anchor_at(offset, bias),
                            model.anchor_at(offset, bias),
                        ));
                    }
                }

                for (anchor, model_anchor) in &created {
                    prop_assert_eq!(anchor.resolve(&buffer), model.resolve(model_anchor));
                }
                prop_assert_eq!(buffer.text(), model.text());
            },
        )
        .example((
            Vec::<char>::new(),
            vec![
                Op::Insert {
                    at: 0,
                    text: vec!['a', 'a'],
                },
                Op::Insert {
                    at: 0,
                    text: vec!['a', 'a', 'a'],
                },
                Op::Insert {
                    at: 0,
                    text: vec!['a', 'a'],
                },
                Op::Insert {
                    at: 0,
                    text: vec![],
                },
                Op::Insert {
                    at: 0,
                    text: vec![],
                },
                Op::Delete { start: 7, len: 0 },
                Op::Delete { start: 0, len: 0 },
                Op::Delete { start: 0, len: 0 },
                Op::Insert {
                    at: 0,
                    text: vec![],
                },
                Op::Delete { start: 0, len: 7 },
                Op::Insert {
                    at: 0,
                    text: vec!['a'],
                },
                Op::Insert {
                    at: 1,
                    text: vec!['a'],
                },
            ],
            Vec::<(usize, usize, bool)>::new(),
        ))
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Resolution is monotone: anchors created at increasing offsets
    /// (same bias, same version) resolve to non-decreasing offsets and
    /// always stay in bounds, whatever edits follow.
    #[test]
    fn resolution_is_monotone_and_bounded() {
        property(
            gens::tuple((
                gens::vec(small_char(), 0..20),
                gens::vec(op_strategy(), 0..40),
            )),
            |_cx, (initial, ops): (Vec<char>, Vec<Op>)| {
                let initial_text: String = initial.iter().collect();
                let mut buffer = Buffer::from_text(&initial_text);
                let len = buffer.len_chars();
                let lefts: Vec<Anchor> =
                    (0..=len).map(|o| buffer.anchor_at(o, Bias::Left)).collect();
                let rights: Vec<Anchor> = (0..=len)
                    .map(|o| buffer.anchor_at(o, Bias::Right))
                    .collect();
                let mut model = NaiveModel::new(&initial);
                for op in &ops {
                    apply_op(&mut buffer, &mut model, op);
                }
                for anchors in [&lefts, &rights] {
                    let resolved: Vec<usize> = anchors.iter().map(|a| a.resolve(&buffer)).collect();
                    for pair in resolved.windows(2) {
                        prop_assert!(pair[0] <= pair[1]);
                    }
                    for &r in &resolved {
                        prop_assert!(r <= buffer.len_chars());
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Batch resolution must agree with per-anchor replay for
    /// every anchor, across mixed versions and biases. The
    /// anchor count (every offset, both biases, at two history
    /// points) exceeds the sweep threshold on most cases.
    #[test]
    fn batch_resolve_matches_individual_resolve() {
        property(
            gens::tuple((
                gens::vec(small_char(), 0..20),
                gens::vec(op_strategy(), 0..40),
            )),
            |_cx, (initial, ops): (Vec<char>, Vec<Op>)| {
                let initial_text: String = initial.iter().collect();
                let mut buffer = Buffer::from_text(&initial_text);
                let len0 = buffer.len_chars();
                // Repeat each anchor so both version groups clear the
                // batch sweep's size threshold and take the sweep path.
                let mut anchors: Vec<Anchor> = Vec::new();
                for _ in 0..4 {
                    for offset in 0..=len0 {
                        anchors.push(buffer.anchor_at(offset, Bias::Left));
                        anchors.push(buffer.anchor_at(offset, Bias::Right));
                    }
                }
                let half = ops.len() / 2;
                let mut model = NaiveModel::new(&initial);
                for op in &ops[..half] {
                    apply_op(&mut buffer, &mut model, op);
                }
                let len_mid = buffer.len_chars();
                for _ in 0..4 {
                    for offset in 0..=len_mid {
                        anchors.push(buffer.anchor_at(offset, Bias::Left));
                        anchors.push(buffer.anchor_at(offset, Bias::Right));
                    }
                }
                for op in &ops[half..] {
                    apply_op(&mut buffer, &mut model, op);
                }
                let expected: Vec<usize> = anchors.iter().map(|a| a.resolve(&buffer)).collect();
                prop_assert_eq!(buffer.resolve_anchors(&anchors), expected);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
