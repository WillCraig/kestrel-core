//! Fast line diff engine for the diff gutter.
//!
//! Computes line hunks between a base text (the `HEAD`/index blob) and the
//! live buffer quickly enough to update the gutter on every keystroke.
//!
//! # Tokenization
//!
//! A *line* is a slice of text including its terminator (`\n`, or `\r\n`)
//! when present; see [`split_lines`]. Keeping the terminator in the token
//! means adding or removing the trailing newline of the last line is
//! reported as a modification, exactly like `git diff` (`\ No newline at
//! end of file`). The empty text has zero lines.
//!
//! # Algorithm
//!
//! [`diff_lines`] walks both sequences once, consuming lines that are
//! exactly equal. At a mismatch it searches a bounded diagonal window for
//! a resync point — skipping `di` old lines and `dj` new lines, smallest
//! skip first — and accepts a candidate only when a run of [`CONFIRM_RUN`]
//! identical lines (or the end of both sequences) follows it. Equal lines
//! are therefore only ever reported equal after an exact content
//! comparison, so the returned hunks always transform the old lines into
//! the new lines exactly; the search only chooses *where* changes are
//! attributed. When no resync exists within the window (a large paste or
//! rewrite), the remainder is diffed with imara-diff's Histogram
//! algorithm ([`Algorithm::Histogram`]), which is also what resolves any
//! region the fast scan cannot resync. Line hashing/interning of the
//! whole file — the dominant cost of a plain histogram diff on a 100k-line
//! file — is thus paid only for hard regions, never on the typing path.
//!
//! # Incremental use
//!
//! [`LineDiffer`] caches the base text and the last diff. After each edit
//! the caller passes an [`EditWindow`] covering the changed lines and
//! [`LineDiffer::rediff`] reuses every hunk outside the window, diffing
//! only the window itself. A window may be larger than the actual change
//! (over-approximation stays correct, just less incremental); it must
//! never be smaller. See [`LineDiffer::rediff`] for the exact contract.

use crate::{gutter_for_hunk, GutterMark};
use imara_diff::{Algorithm, Diff, InternedInput};
use std::ops::Range;

/// Number of consecutive identical lines a resync candidate must be
/// followed by before the scan trusts it (end-of-input also confirms).
/// Three lines make a false resync in real code vanishingly unlikely;
/// candidates that fail simply fall through to the Histogram fallback,
/// so correctness never depends on this value.
const CONFIRM_RUN: usize = 3;

/// Maximum lines skipped on either side while searching for a resync
/// point. Covers typing, undo/redo and small pastes; anything larger
/// falls back to the Histogram engine for the remainder.
const MAX_RESYNC_SKIP: usize = 64;

/// A change to a contiguous block of lines.
///
/// Ranges are half-open line indices: `old_range` in the base text,
/// `new_range` in the live text. A hunk with an empty old range is a pure
/// insertion ([`GutterMark::Added`]), with an empty new range a pure
/// deletion ([`GutterMark::Deleted`]); otherwise lines were replaced
/// ([`GutterMark::Modified`]). Hunk sequences returned by this module are
/// sorted by both ranges, non-overlapping, and separated by at least one
/// unchanged line. Applying them to the old lines (keeping everything
/// outside hunks, substituting `new_range` lines) yields the new lines
/// exactly.
///
/// # Examples
///
/// ```
/// use kestrel_git::diff::Hunk;
/// use kestrel_git::GutterMark;
///
/// let hunk = Hunk { old_range: 1..2, new_range: 1..2 };
/// assert_eq!(hunk.mark(), GutterMark::Modified);
/// assert_eq!(hunk.old_len(), 1);
/// assert_eq!(hunk.new_len(), 1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hunk {
    /// Lines replaced in the base text.
    pub old_range: Range<usize>,
    /// Lines replacing them in the live text.
    pub new_range: Range<usize>,
}

impl Hunk {
    /// Number of base lines this hunk removes.
    pub fn old_len(&self) -> usize {
        self.old_range.len()
    }

    /// Number of live lines this hunk adds.
    pub fn new_len(&self) -> usize {
        self.new_range.len()
    }

    /// The gutter marker for this hunk: [`GutterMark::Added`] for a pure
    /// insertion, [`GutterMark::Deleted`] for a pure deletion and
    /// [`GutterMark::Modified`] when both sides are non-empty.
    pub fn mark(&self) -> GutterMark {
        gutter_for_hunk(self.old_len() as u32, self.new_len() as u32)
    }

    /// Line in the live text the gutter should mark for this hunk.
    ///
    /// Added and modified hunks mark their first new line. A deleted hunk
    /// has no new lines, so it marks the line above the deletion (or the
    /// first line when the deletion is at the top of the file). Returns
    /// `None` when the live text has no lines at all.
    pub fn gutter_line(&self, new_line_count: usize) -> Option<usize> {
        if new_line_count == 0 {
            return None;
        }
        let line = match self.mark() {
            GutterMark::Deleted => self.new_range.start.saturating_sub(1),
            GutterMark::Added | GutterMark::Modified => self.new_range.start,
        };
        Some(line.min(new_line_count - 1))
    }
}

/// The region of old/new lines that changed since the last diff, passed
/// to [`LineDiffer::rediff`] so only that region is re-diffed.
///
/// `old_range` is in base line coordinates and `new_range` in live line
/// coordinates. Lines before both ranges must be identical in both texts,
/// and lines after both ranges must be identical (shifted by the
/// difference in range lengths). The window may over-approximate the
/// change, but must cover all of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EditWindow {
    /// Changed lines in the base text.
    pub old_range: Range<usize>,
    /// Changed lines in the live text.
    pub new_range: Range<usize>,
}

impl EditWindow {
    /// Creates an edit window from an old range and a new range.
    pub fn new(old_range: Range<usize>, new_range: Range<usize>) -> Self {
        Self {
            old_range,
            new_range,
        }
    }
}

/// Splits `text` into lines *including* their terminators.
///
/// `"a\nb\n"` is `["a\n", "b\n"]`, `"a\nb"` is `["a\n", "b"]` and `""` is
/// `[]`. There is no phantom final empty line after a trailing newline;
/// this matches how `git` counts lines in a blob.
pub fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// Diffs two texts line by line and returns the hunks turning `old` into
/// `new` (see [`Hunk`]). Identical texts produce an empty vector.
///
/// # Examples
///
/// ```
/// use kestrel_git::diff::{diff_texts, Hunk};
/// use kestrel_git::GutterMark;
///
/// let hunks = diff_texts("a\nb\nc\n", "a\nB\nc\nd\n");
/// assert_eq!(hunks.len(), 2);
/// assert_eq!(hunks[0], Hunk { old_range: 1..2, new_range: 1..2 });
/// assert_eq!(hunks[0].mark(), GutterMark::Modified);
/// assert_eq!(hunks[1], Hunk { old_range: 3..3, new_range: 3..4 });
/// assert_eq!(hunks[1].mark(), GutterMark::Added);
/// ```
pub fn diff_texts(old: &str, new: &str) -> Vec<Hunk> {
    diff_lines(&split_lines(old), &split_lines(new))
}

/// Diffs two line slices and returns the hunks turning `old` into `new`.
///
/// The slices are the diff tokens: they should come from [`split_lines`]
/// (terminators included) so that a missing final newline is itself a
/// change. Lines are compared by exact content.
pub fn diff_lines(old: &[&str], new: &[&str]) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    scan_diff(old, new, 0, 0, &mut hunks);
    merge_adjacent(&mut hunks);
    hunks
}

/// Diffs only `window` of two line slices, assuming every line outside
/// the window is unchanged (the [`EditWindow`] contract).
///
/// Returns hunks in full-file coordinates, ready to splice into a hunk
/// set computed by an earlier [`diff_lines`]. Passing a window that
/// covers the whole file is equivalent to [`diff_lines`].
pub fn diff_window(old: &[&str], new: &[&str], window: &EditWindow) -> Vec<Hunk> {
    let old_range = clamp_range(&window.old_range, old.len());
    let new_range = clamp_range(&window.new_range, new.len());
    let mut hunks = diff_lines(&old[old_range.clone()], &new[new_range.clone()]);
    for hunk in &mut hunks {
        hunk.old_range =
            (hunk.old_range.start + old_range.start)..(hunk.old_range.end + old_range.start);
        hunk.new_range =
            (hunk.new_range.start + new_range.start)..(hunk.new_range.end + new_range.start);
    }
    hunks
}

/// Stateful differ for one file: caches the base (HEAD/index) text and
/// the latest hunks, and can incrementally update them per edit.
///
/// Create it when a file is opened or when HEAD moves, call [`diff`]
/// for the first gutter update, then [`rediff`] with an [`EditWindow`]
/// for every subsequent edit. Costs are proportional to the changed
/// region, not the file size, on the rediff path.
///
/// [`diff`]: LineDiffer::diff
/// [`rediff`]: LineDiffer::rediff
#[derive(Debug, Clone)]
pub struct LineDiffer {
    base_text: String,
    base_ranges: Vec<Range<usize>>,
    hunks: Vec<Hunk>,
    has_diff: bool,
}

impl LineDiffer {
    /// Creates a differ for `base_text` with no computed hunks yet.
    pub fn new(base_text: &str) -> Self {
        Self {
            base_ranges: line_byte_ranges(base_text),
            base_text: base_text.to_owned(),
            hunks: Vec::new(),
            has_diff: false,
        }
    }

    /// The base text this differ compares against.
    pub fn base_text(&self) -> &str {
        &self.base_text
    }

    /// Number of lines in the base text.
    pub fn old_line_count(&self) -> usize {
        self.base_ranges.len()
    }

    /// Replaces the base text (e.g. HEAD moved), discarding current
    /// hunks; the next [`diff`](Self::diff) is a full diff.
    pub fn set_base(&mut self, base_text: &str) {
        self.base_ranges = line_byte_ranges(base_text);
        self.base_text = base_text.to_owned();
        self.hunks.clear();
        self.has_diff = false;
    }

    /// The hunks from the most recent [`diff`](Self::diff) or
    /// [`rediff`](Self::rediff) call (empty before the first call).
    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }

    /// Fully diffs the base text against `new` and caches the result.
    ///
    /// The scan fast path makes this linear-time for the common case of
    /// a file with scattered small edits; hard regions use Histogram.
    pub fn diff(&mut self, new: &str) -> &[Hunk] {
        self.diff_lines(&split_lines(new))
    }

    /// Like [`diff`](Self::diff) but takes pre-split lines, so a caller
    /// that already has line slices (e.g. from the rope) pays no
    /// tokenization cost.
    pub fn diff_lines(&mut self, new_lines: &[&str]) -> &[Hunk] {
        let base = self.base_lines();
        let hunks = diff_lines(&base, new_lines);
        self.hunks = hunks;
        self.has_diff = true;
        &self.hunks
    }

    /// Incrementally re-diffs after an edit confined to `window`.
    ///
    /// Hunks entirely before or after the window are reused (the ones
    /// after it are shifted by the window's length delta); only the
    /// window's old/new lines are diffed. The result is identical to a
    /// full [`diff`](Self::diff) of `new` provided the window satisfies
    /// the [`EditWindow`] contract: every line outside it matches the
    /// base line at the aligned position. Over-approximating the window
    /// is always safe. If no diff has been computed yet, this performs
    /// a full diff instead of trusting the window.
    pub fn rediff(&mut self, new: &str, window: &EditWindow) -> &[Hunk] {
        self.rediff_lines(&split_lines(new), window)
    }

    /// Like [`rediff`](Self::rediff) but takes pre-split lines; only
    /// the window's lines are inspected, so the cost is proportional
    /// to the edit size, not the file size.
    pub fn rediff_lines(&mut self, new_lines: &[&str], window: &EditWindow) -> &[Hunk] {
        if !self.has_diff {
            return self.diff_lines(new_lines);
        }
        let old_range = clamp_range(&window.old_range, self.base_ranges.len());
        let new_range = clamp_range(&window.new_range, new_lines.len());
        let delta = new_range.len() as i64 - old_range.len() as i64;
        // A hunk sitting exactly on the window's end boundary is kept
        // for interior windows (the window slice cannot see it), but
        // when the window reaches end-of-file the window diff already
        // includes an insertion there — keeping it would duplicate it.
        let reaches_eof =
            old_range.end == self.base_ranges.len() && new_range.end == new_lines.len();

        let mut out: Vec<Hunk> = Vec::with_capacity(self.hunks.len() + 1);
        let mut after: Vec<Hunk> = Vec::new();
        for hunk in &self.hunks {
            if hunk.old_range.end <= old_range.start && hunk.new_range.end <= new_range.start {
                out.push(hunk.clone());
            } else if hunk.old_range.start >= old_range.end
                && hunk.new_range.start >= new_range.end
                && !(reaches_eof
                    && hunk.old_range.start == old_range.end
                    && hunk.new_range.start == new_range.end)
            {
                after.push(Hunk {
                    old_range: hunk.old_range.clone(),
                    new_range: (hunk.new_range.start as i64 + delta) as usize
                        ..(hunk.new_range.end as i64 + delta) as usize,
                });
            }
            // Hunks overlapping the window are dropped and recomputed.
        }
        let base_window: Vec<&str> = self.base_ranges[old_range.clone()]
            .iter()
            .map(|range| &self.base_text[range.clone()])
            .collect();
        let mut window_hunks = diff_lines(&base_window, &new_lines[new_range.clone()]);
        for hunk in &mut window_hunks {
            hunk.old_range =
                (hunk.old_range.start + old_range.start)..(hunk.old_range.end + old_range.start);
            hunk.new_range =
                (hunk.new_range.start + new_range.start)..(hunk.new_range.end + new_range.start);
        }
        out.extend(window_hunks);
        out.extend(after);
        merge_adjacent(&mut out);
        self.hunks = out;
        &self.hunks
    }

    fn base_lines(&self) -> Vec<&str> {
        self.base_ranges
            .iter()
            .map(|range| &self.base_text[range.clone()])
            .collect()
    }
}

/// Byte range of every line (terminator included) in `text`.
fn line_byte_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    for line in split_lines(text) {
        ranges.push(start..start + line.len());
        start += line.len();
    }
    ranges
}

fn clamp_range(range: &Range<usize>, len: usize) -> Range<usize> {
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    start..end
}

/// Merges neighbouring hunks with no unchanged line between them into
/// one. Needed when a change is discovered in pieces (e.g. a modified
/// last line followed by an insertion at end-of-file).
fn merge_adjacent(hunks: &mut Vec<Hunk>) {
    let mut merged: Vec<Hunk> = Vec::with_capacity(hunks.len());
    for hunk in hunks.drain(..) {
        match merged.last_mut() {
            Some(last)
                if last.old_range.end == hunk.old_range.start
                    && last.new_range.end == hunk.new_range.start =>
            {
                last.old_range.end = hunk.old_range.end;
                last.new_range.end = hunk.new_range.end;
            }
            _ => merged.push(hunk),
        }
    }
    *hunks = merged;
}

/// Linear scan: consumes equal lines, resyncs at mismatches, and hands
/// unresyncable remainders to the Histogram engine. `old_offset` and
/// `new_offset` are added to every emitted range (0 for a full diff).
fn scan_diff(
    old: &[&str],
    new: &[&str],
    old_offset: usize,
    new_offset: usize,
    hunks: &mut Vec<Hunk>,
) {
    let (mut i, mut j) = (0usize, 0usize);
    loop {
        while i < old.len() && j < new.len() && old[i] == new[j] {
            i += 1;
            j += 1;
        }
        if i == old.len() && j == new.len() {
            break;
        }
        if i == old.len() {
            hunks.push(Hunk {
                old_range: old_offset + i..old_offset + i,
                new_range: new_offset + j..new_offset + new.len(),
            });
            break;
        }
        if j == new.len() {
            hunks.push(Hunk {
                old_range: old_offset + i..old_offset + old.len(),
                new_range: new_offset + j..new_offset + j,
            });
            break;
        }
        match find_resync(old, new, i, j) {
            Some((di, dj)) => {
                hunks.push(Hunk {
                    old_range: old_offset + i..old_offset + i + di,
                    new_range: new_offset + j..new_offset + j + dj,
                });
                i += di;
                j += dj;
            }
            None => {
                // No resync within the lookahead: Histogram is the
                // authority for the whole remainder.
                let mut rest = histogram_hunks(&old[i..], &new[j..]);
                for hunk in &mut rest {
                    hunk.old_range = (hunk.old_range.start + old_offset + i)
                        ..(hunk.old_range.end + old_offset + i);
                    hunk.new_range = (hunk.new_range.start + new_offset + j)
                        ..(hunk.new_range.end + new_offset + j);
                }
                hunks.extend(rest);
                break;
            }
        }
    }
}

/// Finds the smallest skip `(di, dj)` — fewest total lines, insertions
/// preferred on ties — after which the sequences realign, confirmed by
/// [`CONFIRM_RUN`] identical lines or by reaching the end. Bounded by
/// [`MAX_RESYNC_SKIP`] lines skipped per side.
fn find_resync(old: &[&str], new: &[&str], i: usize, j: usize) -> Option<(usize, usize)> {
    for total in 1..=(2 * MAX_RESYNC_SKIP) {
        let di_lo = total.saturating_sub(MAX_RESYNC_SKIP);
        let di_hi = total.min(MAX_RESYNC_SKIP);
        for di in di_lo..=di_hi {
            let dj = total - di;
            if i + di > old.len() || j + dj > new.len() {
                continue;
            }
            if confirms_resync(old, new, i + di, j + dj) {
                return Some((di, dj));
            }
        }
    }
    None
}

/// Whether aligning `old[a..]` with `new[b..]` is a believable resync:
/// a run of identical lines, or running out of lines on either side
/// after at least one match (or both sides at once).
fn confirms_resync(old: &[&str], new: &[&str], a: usize, b: usize) -> bool {
    let (mut x, mut y) = (a, b);
    let mut matched = 0;
    while x < old.len() && y < new.len() && old[x] == new[y] {
        x += 1;
        y += 1;
        matched += 1;
        if matched >= CONFIRM_RUN {
            return true;
        }
    }
    (x == old.len() && y == new.len()) || (matched >= 1 && (x == old.len() || y == new.len()))
}

/// Diffs with imara-diff's Histogram algorithm (with line post-processing
/// so ambiguous hunks slide to git-like positions). Ranges are relative
/// to the given slices. Common prefixes/suffixes are trimmed first so
/// only the changed middle is interned.
fn histogram_hunks(old: &[&str], new: &[&str]) -> Vec<Hunk> {
    let prefix = old
        .iter()
        .zip(new.iter())
        .take_while(|(o, n)| o == n)
        .count();
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let mut suffix = 0;
    while suffix < max_suffix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];
    if old_mid.is_empty() && new_mid.is_empty() {
        return Vec::new();
    }
    if old_mid.is_empty() || new_mid.is_empty() {
        return vec![Hunk {
            old_range: prefix..prefix + old_mid.len(),
            new_range: prefix..prefix + new_mid.len(),
        }];
    }

    let mut input: InternedInput<&str> = InternedInput::default();
    input.reserve(old_mid.len() as u32, new_mid.len() as u32);
    input.update_before(old_mid.iter().copied());
    input.update_after(new_mid.iter().copied());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    // Rebuild hunks from the removed/added flags with our own walk so
    // remove+insert pairs at one position always merge into one hunk.
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old_mid.len() || j < new_mid.len() {
        if i < old_mid.len()
            && j < new_mid.len()
            && !diff.is_removed(i as u32)
            && !diff.is_added(j as u32)
        {
            i += 1;
            j += 1;
            continue;
        }
        let (start_old, start_new) = (i + prefix, j + prefix);
        while (i < old_mid.len() && diff.is_removed(i as u32))
            || (j < new_mid.len() && diff.is_added(j as u32))
        {
            if i < old_mid.len() && diff.is_removed(i as u32) {
                i += 1;
            }
            if j < new_mid.len() && diff.is_added(j as u32) {
                j += 1;
            }
        }
        if i + prefix == start_old && j + prefix == start_new {
            // Unreachable for a valid edit script (kept lines pair up);
            // bail out rather than spin forever on a library bug.
            break;
        }
        hunks.push(Hunk {
            old_range: start_old..i + prefix,
            new_range: start_new..j + prefix,
        });
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn numbered_lines(prefix: &str, count: usize) -> String {
        let mut out = String::new();
        for i in 0..count {
            let _ = writeln!(out, "{prefix}_{i}");
        }
        out
    }

    fn h(old: Range<usize>, new: Range<usize>) -> Hunk {
        Hunk {
            old_range: old,
            new_range: new,
        }
    }

    /// Applies hunks to `old` and asserts the result is exactly `new`;
    /// also asserts hunks are sorted, in bounds and non-overlapping.
    fn apply_ok(old: &[&str], new: &[&str], hunks: &[Hunk]) {
        let mut out: Vec<&str> = Vec::new();
        let (mut oi, mut ni) = (0usize, 0usize);
        for hunk in hunks {
            assert!(hunk.old_range.start >= oi, "old ranges overlap: {hunks:?}");
            assert!(hunk.new_range.start >= ni, "new ranges overlap: {hunks:?}");
            assert!(hunk.old_range.end <= old.len());
            assert!(hunk.new_range.end <= new.len());
            assert!(hunk.old_range.start <= hunk.old_range.end);
            assert!(hunk.new_range.start <= hunk.new_range.end);
            // Unchanged lines between hunks must match pairwise.
            let gap_old = &old[oi..hunk.old_range.start];
            let gap_new = &new[ni..hunk.new_range.start];
            assert_eq!(gap_old.len(), gap_new.len(), "unaligned gap: {hunks:?}");
            assert_eq!(gap_old, gap_new, "gap lines differ: {hunks:?}");
            out.extend_from_slice(gap_old);
            out.extend_from_slice(&new[hunk.new_range.clone()]);
            oi = hunk.old_range.end;
            ni = hunk.new_range.end;
        }
        assert_eq!(&old[oi..], &new[ni..], "tail lines differ: {hunks:?}");
        out.extend_from_slice(&old[oi..]);
        assert_eq!(out, new, "applying hunks must reconstruct new");
    }

    fn check(old: &str, new: &str) -> Vec<Hunk> {
        let hunks = diff_texts(old, new);
        apply_ok(&split_lines(old), &split_lines(new), &hunks);
        hunks
    }

    #[test]
    fn add_at_start_middle_and_end() {
        assert_eq!(check("b\nc\n", "a\nb\nc\n"), vec![h(0..0, 0..1)]);
        assert_eq!(check("a\nc\n", "a\nb\nc\n"), vec![h(1..1, 1..2)]);
        assert_eq!(check("a\nb\n", "a\nb\nc\n"), vec![h(2..2, 2..3)]);
        assert_eq!(check("b\nc\n", "a\nb\nc\n")[0].mark(), GutterMark::Added);
    }

    #[test]
    fn modify_at_start_middle_and_end() {
        assert_eq!(check("a\nb\nc\n", "A\nb\nc\n"), vec![h(0..1, 0..1)]);
        assert_eq!(check("a\nb\nc\n", "a\nB\nc\n"), vec![h(1..2, 1..2)]);
        assert_eq!(check("a\nb\nc\n", "a\nb\nC\n"), vec![h(2..3, 2..3)]);
        assert_eq!(
            check("a\nb\nc\n", "a\nB\nc\n")[0].mark(),
            GutterMark::Modified
        );
        // Multi-line replacement stays one hunk.
        assert_eq!(check("a\nb\nc\nd\n", "a\nX\nY\nd\n"), vec![h(1..3, 1..3)]);
    }

    #[test]
    fn delete_at_start_middle_and_end() {
        assert_eq!(check("a\nb\nc\n", "b\nc\n"), vec![h(0..1, 0..0)]);
        assert_eq!(check("a\nb\nc\n", "a\nc\n"), vec![h(1..2, 1..1)]);
        assert_eq!(check("a\nb\nc\n", "a\nb\n"), vec![h(2..3, 2..2)]);
        assert_eq!(check("a\nb\nc\n", "a\nc\n")[0].mark(), GutterMark::Deleted);
    }

    #[test]
    fn no_trailing_newline_is_significant() {
        // Last line modified, no trailing newline on either side.
        assert_eq!(check("a\nb", "a\nc"), vec![h(1..2, 1..2)]);
        // Adding the trailing newline modifies the last line (git-like).
        assert_eq!(check("a\nb", "a\nb\n"), vec![h(1..2, 1..2)]);
        // Removing it likewise.
        assert_eq!(check("a\nb\n", "a\nb"), vec![h(1..2, 1..2)]);
        // Appending a line after an unterminated last line also
        // terminates that line, so it is part of the hunk.
        assert_eq!(check("a\nb", "a\nb\nc"), vec![h(1..2, 1..3)]);
        // Deleting an unterminated last line.
        assert_eq!(check("a\nb", "a\n"), vec![h(1..2, 1..1)]);
        // Identical unterminated texts: no hunks.
        assert!(check("a\nb", "a\nb").is_empty());
    }

    #[test]
    fn empty_and_identical_texts() {
        assert!(check("", "").is_empty());
        assert_eq!(check("", "a\nb\n"), vec![h(0..0, 0..2)]);
        assert_eq!(check("a\nb\n", ""), vec![h(0..2, 0..0)]);
        assert!(check("a\nb\n", "a\nb\n").is_empty());
        assert!(check("\n", "\n").is_empty());
        assert_eq!(check("", "\n"), vec![h(0..0, 0..1)]);
    }

    #[test]
    fn crlf_difference_is_detected() {
        // Line terminators are part of the token: CRLF -> LF is a change
        // to every line, like git diff with core.autocrlf off.
        let hunks = check("a\r\nb\r\n", "a\nb\n");
        assert_eq!(hunks, vec![h(0..2, 0..2)]);
    }

    #[test]
    fn scattered_changes_and_repeated_lines_reconstruct() {
        // Repeated lines make attribution ambiguous; validity (exact
        // reconstruction) is the contract, not the exact hunk shapes.
        check("}\n}\n}\n", "}\nX\n}\n}\n");
        check("\n\n\na\n\n\n", "\n\na\n\n\n\n");
        check("a\nb\na\nb\na\n", "b\na\nb\na\nb\n");
        let hunks = check(
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n",
            "1\nX\n3\n4\n5\n6\n7\nY\n9\n",
        );
        // "8"->"Y" is modified, "9" is unchanged, "10" is deleted.
        assert_eq!(hunks, vec![h(1..2, 1..2), h(7..8, 7..8), h(9..10, 9..9)]);
        assert_eq!(hunks[1].mark(), GutterMark::Modified);
        assert_eq!(hunks[2].mark(), GutterMark::Deleted);
    }

    #[test]
    fn large_replacement_falls_back_and_reconstructs() {
        // A rewrite larger than the resync lookahead exercises the
        // Histogram fallback.
        let old = numbered_lines("old", 500);
        let new = numbered_lines("new", 500);
        let hunks = check(&old, &new);
        assert_eq!(hunks, vec![h(0..500, 0..500)]);
        // Large insertion at the top, likewise.
        let inserted = numbered_lines("ins", 300);
        let with_ins = format!("{inserted}{old}");
        let hunks = check(&old, &with_ins);
        assert_eq!(hunks, vec![h(0..0, 0..300)]);
    }

    #[test]
    fn gutter_line_anchors() {
        // Added/modified mark their first new line.
        assert_eq!(h(1..1, 1..2).gutter_line(5), Some(1));
        assert_eq!(h(1..2, 1..3).gutter_line(5), Some(1));
        // Deleted marks the line above the gap.
        assert_eq!(h(2..3, 2..2).gutter_line(5), Some(1));
        // Deleted at the top marks line 0.
        assert_eq!(h(0..2, 0..0).gutter_line(5), Some(0));
        // Everything deleted: no line to mark.
        assert_eq!(h(0..2, 0..0).gutter_line(0), None);
        // Out-of-range counts clamp instead of panicking.
        assert_eq!(h(4..5, 4..5).gutter_line(3), Some(2));
    }

    #[test]
    fn diff_window_matches_full_diff_when_covering_change() {
        let old = split_lines("a\nb\nc\nd\ne\n");
        let new = split_lines("a\nB\nC\nd\ne\n");
        let window = EditWindow::new(1..3, 1..3);
        assert_eq!(diff_window(&old, &new, &window), diff_lines(&old, &new));
        // Whole-file window is exactly a full diff.
        let whole = EditWindow::new(0..old.len(), 0..new.len());
        assert_eq!(diff_window(&old, &new, &whole), diff_lines(&old, &new));
    }

    /// Smallest window covering every difference between two texts:
    /// common prefix .. common suffix. Always a valid `EditWindow`.
    pub(super) fn changed_span(old: &[&str], new: &[&str]) -> EditWindow {
        let prefix = old
            .iter()
            .zip(new.iter())
            .take_while(|(o, n)| o == n)
            .count();
        let max_suffix = (old.len() - prefix).min(new.len() - prefix);
        let mut suffix = 0;
        while suffix < max_suffix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
            suffix += 1;
        }
        EditWindow::new(prefix..old.len() - suffix, prefix..new.len() - suffix)
    }

    #[test]
    fn line_differ_rediff_matches_full_diff() {
        let base = "a\nb\nc\nd\ne\nf\ng\n";
        let mut differ = LineDiffer::new(base);
        let steps = [
            "a\nb\nC\nd\ne\nf\ng\n",       // modify middle
            "a\nb\nC\nd\ne\nf\ng\nh\n",    // append (shift-free)
            "x\na\nb\nC\nd\ne\nf\ng\nh\n", // prepend (shifts all after)
            "x\na\nb\nC\ne\nf\ng\nh\n",    // delete a line
            "x\na\nb\nC\ne\nf\nG\nH\nh\n", // modify + insert near end
            "a\nb\nC\ne\nf\nG\nH\nh\n",    // delete at start
        ];
        for new in steps {
            let expected = diff_texts(base, new);
            let window = changed_span(&split_lines(base), &split_lines(new));
            let got = differ.rediff(new, &window).to_vec();
            assert_eq!(got, expected, "rediff mismatch for {new:?}");
            assert_eq!(differ.hunks(), expected.as_slice());
        }
    }

    #[test]
    fn line_differ_rediff_without_prior_diff_is_full() {
        let mut differ = LineDiffer::new("a\nb\nc\n");
        let window = EditWindow::new(1..2, 1..2);
        let got = differ.rediff("a\nX\nc\n", &window).to_vec();
        assert_eq!(got, vec![h(1..2, 1..2)]);
    }

    #[test]
    fn rediff_window_reaching_eof_does_not_duplicate_append() {
        // Regression: an append hunk at EOF sits exactly on the end
        // boundary of a whole-file window; it must be recomputed by
        // the window diff, not kept *and* recomputed.
        let mut differ = LineDiffer::new("a\nb\nc\n");
        assert_eq!(differ.diff("a\nb\nc\nd\n"), &[h(3..3, 3..4)]);
        let whole = EditWindow::new(0..3, 0..4);
        assert_eq!(
            differ.rediff("B\nb\nc\nd\n", &whole),
            &[h(0..1, 0..1), h(3..3, 3..4)]
        );
    }

    #[test]
    fn line_differ_set_base_resets() {
        let mut differ = LineDiffer::new("a\nb\n");
        assert_eq!(differ.diff("a\nB\n"), &[h(1..2, 1..2)]);
        differ.set_base("a\nB\n");
        assert_eq!(differ.old_line_count(), 2);
        assert_eq!(differ.base_text(), "a\nB\n");
        assert!(differ.hunks().is_empty());
        assert!(differ.diff("a\nB\n").is_empty());
        // A deliberately wrong-but-covering window still works after reset.
        let window = EditWindow::new(0..2, 0..2);
        assert_eq!(differ.rediff("a\nC\n", &window), &[h(1..2, 1..2)]);
    }

    #[test]
    fn split_lines_tokenization() {
        assert_eq!(split_lines(""), Vec::<&str>::new());
        assert_eq!(split_lines("a\n"), vec!["a\n"]);
        assert_eq!(split_lines("a\nb"), vec!["a\n", "b"]);
        assert_eq!(split_lines("\n"), vec!["\n"]);
        assert_eq!(split_lines("a\r\nb"), vec!["a\r\n", "b"]);
        // Round-trips.
        for text in ["", "a", "a\n", "\n\n", "a\n\nb\n"] {
            assert_eq!(split_lines(text).concat(), text);
        }
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use tear_pbt::prelude::*;

    const LINE_POOL: [&str; 6] = ["a\n", "b\n", "c\n", "\n", "}\n", "let x = 1;\n"];

    fn line_vec_strategy() -> Gen<Vec<&'static str>> {
        gens::vec(gens::usize_range(0..=LINE_POOL.len() - 1), 0..24)
            .map(|indices| indices.into_iter().map(|i| LINE_POOL[i]).collect())
    }

    fn apply_ok(old: &[&str], new: &[&str], hunks: &[Hunk]) {
        // Mirror of the unit-test helper (kept local for property-test output).
        let mut out: Vec<&str> = Vec::new();
        let (mut oi, mut ni) = (0usize, 0usize);
        for hunk in hunks {
            assert!(hunk.old_range.start >= oi && hunk.new_range.start >= ni);
            assert!(hunk.old_range.end <= old.len() && hunk.new_range.end <= new.len());
            let gap_old = &old[oi..hunk.old_range.start];
            let gap_new = &new[ni..hunk.new_range.start];
            assert_eq!(gap_old, gap_new);
            out.extend_from_slice(gap_old);
            out.extend_from_slice(&new[hunk.new_range.clone()]);
            oi = hunk.old_range.end;
            ni = hunk.new_range.end;
        }
        assert_eq!(&old[oi..], &new[ni..]);
        out.extend_from_slice(&old[oi..]);
        assert_eq!(out, new);
    }

    #[test]
    fn hunks_reconstruct_new_from_old() {
        property(
            gens::tuple((line_vec_strategy(), line_vec_strategy())),
            |_cx, (old_lines, new_lines): (Vec<&'static str>, Vec<&'static str>)| {
                let old = old_lines.concat();
                let new = new_lines.concat();
                let hunks = diff_texts(&old, &new);
                apply_ok(&split_lines(&old), &split_lines(&new), &hunks);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn identical_texts_have_no_hunks() {
        property(line_vec_strategy(), |_cx, lines: Vec<&'static str>| {
            let text = lines.concat();
            prop_assert!(diff_texts(&text, &text).is_empty());
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn reversed_hunks_reconstruct_old() {
        property(
            gens::tuple((line_vec_strategy(), line_vec_strategy())),
            |_cx, (old_lines, new_lines): (Vec<&'static str>, Vec<&'static str>)| {
                let old = old_lines.concat();
                let new = new_lines.concat();
                let forward = diff_texts(&old, &new);
                let swapped: Vec<Hunk> = forward
                    .iter()
                    .map(|h| Hunk {
                        old_range: h.new_range.clone(),
                        new_range: h.old_range.clone(),
                    })
                    .collect();
                apply_ok(&split_lines(&new), &split_lines(&old), &swapped);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn edits_of_a_text_reconstruct() {
        property(line_vec_strategy(), |_cx, lines: Vec<&'static str>| {
            // new = old with one contiguous slice replaced.
            let start = lines.len() / 3;
            let end = (start + lines.len() / 2).min(lines.len());
            let replacement: Vec<&str> = vec!["edited\n", "also edited\n"];
            let mut new_lines: Vec<&str> = lines[..start].to_vec();
            new_lines.extend_from_slice(&replacement);
            new_lines.extend_from_slice(&lines[end..]);
            let old = lines.concat();
            let new = new_lines.concat();
            let hunks = diff_texts(&old, &new);
            apply_ok(&split_lines(&old), &split_lines(&new), &hunks);
            // The changed span must be an equivalent window for rediff.
            let window = super::tests::changed_span(&split_lines(&old), &split_lines(&new));
            let mut differ = LineDiffer::new(&old);
            prop_assert_eq!(differ.rediff(&new, &window).to_vec(), hunks);
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
