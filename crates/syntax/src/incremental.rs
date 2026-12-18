//! Incremental reparse and highlight maintenance while typing.
//!
//! [`IncrementalSession`] is the per-document owner of the syntax state
//! the editor displays: the last committed parse tree, the source
//! snapshot it was parsed from, and a [`HighlightCache`] of styled spans
//! for ranges already highlighted. Typing flows through it like this:
//!
//! 1. Foreground (per keystroke, [`IncrementalSession::apply_edit`]):
//!    translate the buffer edit into a [`ByteEdit`], apply its
//!    tree-sitter `InputEdit` to a clone of the current tree, invalidate
//!    the highlight cache around the edit, and hand back a
//!    [`ReparseJob`] carrying the edited tree and a snapshot of the new
//!    source. This is O(edit + cached spans), never a parse.
//! 2. Background ([`ReparseJob::run`], normally via
//!    [`ReparseJob::spawn`]): reparse on a worker thread with its own
//!    [`Parser`], honouring a [`CancellationToken`] (polled from
//!    tree-sitter's parse-progress callback) and an optional deadline,
//!    optionally highlight the viewport, and report the ranges to
//!    invalidate in the highlight cache. By default that is the whole
//!    source (conservative and cheap; the viewport refill on demand
//!    costs a fraction of a millisecond); requesting exact
//!    tree-to-tree changed ranges instead costs an O(tree) walk
//!    ([`ReparseJob::with_exact_changed_ranges`]). If the previous
//!    tree contains `ERROR` nodes the parse falls back to a full
//!    parse (see [`Parser::parse`] and issue #128), so results always
//!    equal a fresh parse.
//! 3. Foreground ([`IncrementalSession::commit`]): accept the result
//!    only if its version is newer than the committed version — older
//!    results are stale and dropped — then invalidate cached spans in
//!    the reported ranges so the viewport never shows styles from a
//!    superseded tree.
//!
//! Versions are the buffer's monotonic edit counter
//! (`kestrel_buffer::Buffer::version`): every edit the caller applies
//! to its buffer gets the next version, and jobs/results carry the
//! version of the source they describe. Rapid typing coalesces
//! naturally: each `apply_edit` chains its `InputEdit` onto the
//! previous job's edited tree, so a job issued later subsumes earlier
//! ones, whose results then commit as stale and are dropped.

use crate::highlight::{HighlightSpan, Highlighter};
use crate::parser::{advance_point, point_at, LanguageDefinition, Parser, SyntaxError, SyntaxTree};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A cloneable cancellation flag shared between the foreground (which
/// cancels superseded work) and background reparse jobs (which check
/// it). Cancellation is cooperative: a job checks before parsing and
/// tree-sitter polls it from its progress callback during the parse,
/// abandoning the parse when cancelled.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// A fresh token that has not been cancelled. Clones share the flag.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels all work sharing this token. Idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) has been called on this token
    /// or any of its clones.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// One buffer edit in byte coordinates: `range` of the old source was
/// replaced by `inserted` bytes, so the new source is
/// `old[..range.start] + inserted + old[range.end..]`.
///
/// This is the translation of a `kestrel-buffer` char-range edit into
/// the byte ranges tree-sitter works in; use
/// [`ByteEdit::from_char_edit`] when the caller has char offsets, or
/// build the byte range directly from a rope index (both ends via
/// `Buffer::char_to_byte`) to avoid rescanning the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteEdit {
    range: Range<usize>,
    inserted: Vec<u8>,
}

impl ByteEdit {
    /// An edit replacing `range` (old-source bytes) with `inserted`.
    pub fn new(range: Range<usize>, inserted: Vec<u8>) -> Self {
        Self { range, inserted }
    }

    /// Builds the byte edit for a char-range replacement on
    /// `old_source` (the source *before* the edit, e.g. a
    /// `kestrel-buffer` buffer about to be mutated): char offsets are
    /// converted to byte offsets by scanning `old_source`, clamping
    /// past-the-end offsets to the end and treating an inverted range
    /// as empty at its clamped start. Scans linearly; callers on the
    /// hot path with a rope index should convert offsets there and use
    /// [`ByteEdit::new`] instead.
    ///
    /// Whole-byte sources that are not valid UTF-8 are decoded lossily
    /// for offset purposes only; the edit itself stays byte-exact for
    /// ASCII-compatible ranges, which is all tree-sitter positions need.
    pub fn from_char_edit(old_source: &[u8], char_range: Range<usize>, inserted: &[u8]) -> Self {
        let text = String::from_utf8_lossy(old_source);
        let char_to_byte = |char_offset: usize| -> usize {
            text.char_indices()
                .nth(char_offset)
                .map(|(byte, _)| byte)
                .unwrap_or(text.len())
        };
        let start_byte = char_to_byte(char_range.start);
        let mut end_byte = char_to_byte(char_range.end);
        if end_byte < start_byte {
            end_byte = start_byte;
        }
        Self {
            range: start_byte..end_byte,
            inserted: inserted.to_vec(),
        }
    }

    /// The replaced range in old-source coordinates, as given (may
    /// exceed the source; [`input_edit`](Self::input_edit) clamps).
    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }

    /// The inserted replacement bytes.
    pub fn inserted(&self) -> &[u8] {
        &self.inserted
    }

    /// Length change this edit causes, in bytes (may be negative).
    pub fn delta_len(&self, old_len: usize) -> isize {
        let clamped = self.clamped_range(old_len);
        self.inserted.len() as isize - clamped.len() as isize
    }

    /// The replaced range clamped to an old source of `old_len` bytes
    /// (inverted ranges collapse to empty at the clamped start).
    pub fn clamped_range(&self, old_len: usize) -> Range<usize> {
        let start = self.range.start.min(old_len);
        let end = self.range.end.min(old_len).max(start);
        start..end
    }

    /// The range this edit occupies in the *new* source (for an old
    /// source of `old_len` bytes).
    pub fn new_range(&self, old_len: usize) -> Range<usize> {
        let start = self.clamped_range(old_len).start;
        start..start + self.inserted.len()
    }

    /// Applies this edit to `old_source`, returning the new source.
    pub fn apply_to(&self, old_source: &[u8]) -> Vec<u8> {
        let range = self.clamped_range(old_source.len());
        let mut new_source =
            Vec::with_capacity(old_source.len() - range.len() + self.inserted.len());
        new_source.extend_from_slice(&old_source[..range.start]);
        new_source.extend_from_slice(&self.inserted);
        new_source.extend_from_slice(&old_source[range.end..]);
        new_source
    }

    /// The tree-sitter [`tree_sitter::InputEdit`] for this edit against
    /// `old_source` (the source the old tree was parsed from). Ranges
    /// past the end clamp instead of panicking.
    pub fn input_edit(&self, old_source: &[u8]) -> tree_sitter::InputEdit {
        let range = self.clamped_range(old_source.len());
        let start_position = point_at(old_source, range.start);
        let old_end_position = point_at(old_source, range.end);
        let new_end_position = advance_point(start_position, &self.inserted);
        tree_sitter::InputEdit {
            start_byte: range.start,
            old_end_byte: range.end,
            new_end_byte: range.start + self.inserted.len(),
            start_position,
            old_end_position,
            new_end_position,
        }
    }
}

/// Sorted, disjoint highlight spans plus the byte ranges known to have
/// been highlighted ("coverage").
///
/// Invariants: spans are non-empty, sorted by start, disjoint, and
/// coalesced where adjacent with the same scope; coverage intervals
/// are sorted, disjoint, and merged. Edits invalidate conservatively:
/// any span or covered interval merely *touching* an edit range is
/// dropped, because the edit may extend the token it abuts; spans and
/// coverage entirely after the edit shift by the edit's length delta.
#[derive(Debug, Clone, Default)]
pub struct HighlightCache {
    spans: Vec<HighlightSpan>,
    covered: Vec<Range<usize>>,
}

impl HighlightCache {
    /// An empty cache (nothing highlighted yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops all spans and coverage.
    pub fn clear(&mut self) {
        self.spans.clear();
        self.covered.clear();
    }

    /// Whether no spans are cached.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Number of cached spans.
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// All cached spans, sorted and disjoint.
    pub fn all(&self) -> &[HighlightSpan] {
        &self.spans
    }

    /// Coverage intervals: ranges whose highlighting is complete in
    /// `spans` (ranges inside them may legitimately have no span where
    /// the text is unstyled).
    pub fn covered_ranges(&self) -> &[Range<usize>] {
        &self.covered
    }

    /// Whether `range` is fully covered by previously highlighted
    /// ranges (so its spans in the cache are complete).
    pub fn covers(&self, range: Range<usize>) -> bool {
        if range.is_empty() {
            return true;
        }
        self.covered
            .iter()
            .any(|interval| interval.start <= range.start && range.end <= interval.end)
    }

    /// The parts of `range` not yet covered, in order (empty when
    /// [`covers`](Self::covers) holds).
    pub fn uncovered(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let mut gaps = Vec::new();
        let mut cursor = range.start;
        for interval in &self.covered {
            if interval.end <= cursor {
                continue;
            }
            if interval.start >= range.end {
                break;
            }
            if interval.start > cursor {
                gaps.push(cursor..interval.start.min(range.end));
            }
            cursor = cursor.max(interval.end);
            if cursor >= range.end {
                return gaps;
            }
        }
        if cursor < range.end {
            gaps.push(cursor..range.end);
        }
        gaps
    }

    /// Cached spans intersecting `range`, clipped to it, in order.
    /// Ranges inside coverage gaps simply contribute no spans.
    pub fn spans_in(&self, range: Range<usize>) -> Vec<HighlightSpan> {
        let mut out = Vec::new();
        for span in &self.spans {
            if span.end_byte <= range.start {
                continue;
            }
            if span.start_byte >= range.end {
                break;
            }
            out.push(HighlightSpan::new(
                span.start_byte.max(range.start),
                span.end_byte.min(range.end),
                span.scope,
            ));
        }
        out
    }

    /// Marks `range` as highlighted and merges it into coverage.
    pub fn add_coverage(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let mut merged = Vec::with_capacity(self.covered.len() + 1);
        let mut start = range.start;
        let mut end = range.end;
        let mut placed = false;
        for interval in self.covered.drain(..) {
            if interval.end < start {
                merged.push(interval);
            } else if end < interval.start {
                if !placed {
                    merged.push(start..end);
                    placed = true;
                }
                merged.push(interval);
            } else {
                start = start.min(interval.start);
                end = end.max(interval.end);
            }
        }
        if !placed {
            merged.push(start..end);
        }
        self.covered = merged;
    }

    /// Inserts `new_spans` (sorted, disjoint, as produced by
    /// [`Highlighter`]), replacing any cached spans they overlap, and
    /// coalesces adjacent same-scope spans.
    pub fn insert_spans(&mut self, new_spans: &[HighlightSpan]) {
        if new_spans.is_empty() {
            return;
        }
        // Subtract each new span's range from the existing spans
        // (trimming or splitting overlapped ones), then merge-sort the
        // union and coalesce. Cache sizes are viewport-scale, so the
        // quadratic worst case is a few hundred spans at most.
        let mut kept: Vec<HighlightSpan> = Vec::with_capacity(self.spans.len());
        for span in self.spans.drain(..) {
            let mut pieces = vec![span];
            for new_span in new_spans {
                let mut next = Vec::new();
                for piece in pieces {
                    if piece.end_byte <= new_span.start_byte
                        || new_span.end_byte <= piece.start_byte
                    {
                        next.push(piece);
                        continue;
                    }
                    if piece.start_byte < new_span.start_byte {
                        next.push(HighlightSpan::new(
                            piece.start_byte,
                            new_span.start_byte,
                            piece.scope,
                        ));
                    }
                    if new_span.end_byte < piece.end_byte {
                        next.push(HighlightSpan::new(
                            new_span.end_byte,
                            piece.end_byte,
                            piece.scope,
                        ));
                    }
                }
                pieces = next;
                if pieces.is_empty() {
                    break;
                }
            }
            kept.extend(pieces);
        }
        kept.extend_from_slice(new_spans);
        kept.sort_by_key(|span| (span.start_byte, span.end_byte));
        let mut merged: Vec<HighlightSpan> = Vec::with_capacity(kept.len());
        for span in kept {
            if let Some(last) = merged.last_mut() {
                let last: &mut HighlightSpan = last;
                if last.scope == span.scope && last.end_byte == span.start_byte {
                    last.end_byte = span.end_byte;
                    continue;
                }
            }
            merged.push(span);
        }
        self.spans = merged;
    }

    /// Invalidates an edit in old-source coordinates (`old_len` is the
    /// old source length, `edit` replaces `old_range`): spans touching
    /// the edit are dropped, later spans shift by the length delta,
    /// and coverage is cut at the edit and shifted after it. Coverage
    /// is also cut over every dropped span's extent (transformed
    /// through the edit): coverage must never claim bytes whose span
    /// was dropped, or the viewport refill would trust it and the
    /// token would stay permanently unstyled.
    pub fn invalidate_for_edit(&mut self, old_range: Range<usize>, inserted_len: usize) {
        let delta = inserted_len as isize - old_range.len() as isize;
        let mut dropped: Vec<Range<usize>> = Vec::new();
        self.spans.retain_mut(|span| {
            // Touching counts as intersecting: the edit may extend the
            // token the span styles.
            if span.start_byte > old_range.end || span.end_byte < old_range.start {
                if span.start_byte >= old_range.end {
                    span.start_byte = (span.start_byte as isize + delta).max(0) as usize;
                    span.end_byte = (span.end_byte as isize + delta).max(0) as usize;
                }
                return true;
            }
            dropped.push(span.start_byte..span.end_byte);
            false
        });
        // Coverage: keep the part before the edit, drop the part the
        // edit replaces, shift the part after it.
        let mut covered = Vec::with_capacity(self.covered.len());
        for interval in self.covered.drain(..) {
            if interval.end <= old_range.start {
                covered.push(interval);
                continue;
            }
            if interval.start < old_range.start {
                covered.push(interval.start..old_range.start);
            }
            if interval.end > old_range.end {
                let start = (old_range.end as isize + delta).max(0) as usize;
                let end = (interval.end as isize + delta).max(0) as usize;
                if start < end {
                    covered.push(start..end);
                }
            }
        }
        self.covered = covered;
        // Cut coverage over dropped spans' extents, transformed
        // through the edit (the parts before/after the replaced
        // range shift exactly like kept spans/coverage do).
        for extent in dropped {
            let before_end = extent.end.min(old_range.start);
            if extent.start < before_end {
                self.covered =
                    subtract_range(std::mem::take(&mut self.covered), extent.start..before_end);
            }
            let after_start = (extent.start.max(old_range.end) as isize + delta).max(0) as usize;
            let after_end = (extent.end as isize + delta).max(0) as usize;
            if after_start < after_end {
                self.covered =
                    subtract_range(std::mem::take(&mut self.covered), after_start..after_end);
            }
        }
    }

    /// Drops cached spans intersecting any of `ranges` (new-source
    /// coordinates, e.g. a reparse's changed ranges) and cuts coverage
    /// intervals accordingly. Touching a range boundary counts as
    /// intersecting, matching [`invalidate_for_edit`](Self::invalidate_for_edit).
    pub fn invalidate_ranges(&mut self, ranges: &[Range<usize>]) {
        if ranges.is_empty() {
            return;
        }
        let hits = |start: usize, end: usize| {
            ranges
                .iter()
                .any(|range| start <= range.end && range.start <= end)
        };
        let mut dropped: Vec<Range<usize>> = Vec::new();
        self.spans.retain(|span| {
            if hits(span.start_byte, span.end_byte) {
                dropped.push(span.start_byte..span.end_byte);
                false
            } else {
                true
            }
        });
        let mut covered = Vec::with_capacity(self.covered.len());
        for interval in self.covered.drain(..) {
            // Subtract every invalidating range from this interval.
            let mut pieces = vec![interval];
            for range in ranges {
                let mut next = Vec::new();
                for piece in pieces {
                    if piece.end <= range.start || range.end <= piece.start {
                        next.push(piece);
                        continue;
                    }
                    if piece.start < range.start {
                        next.push(piece.start..range.start);
                    }
                    if range.end < piece.end {
                        next.push(range.end..piece.end);
                    }
                }
                pieces = next;
                if pieces.is_empty() {
                    break;
                }
            }
            covered.extend(pieces);
        }
        self.covered = covered;
        // Spans dropped for merely touching a range lose coverage
        // over their whole extent too (see `invalidate_for_edit`):
        // the half-open subtraction above only cuts the ranges
        // themselves, which would leave boundary-touching bytes
        // covered by no span.
        for extent in dropped {
            self.covered = subtract_range(std::mem::take(&mut self.covered), extent);
        }
    }
}

/// Subtracts `cut` from every interval in `intervals` (half-open),
/// preserving order. Used to stop coverage claiming bytes whose
/// span was just dropped.
fn subtract_range(intervals: Vec<Range<usize>>, cut: Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::with_capacity(intervals.len());
    for interval in intervals {
        if cut.end <= interval.start || interval.end <= cut.start {
            out.push(interval);
            continue;
        }
        if interval.start < cut.start {
            out.push(interval.start..cut.start);
        }
        if cut.end < interval.end {
            out.push(cut.end..interval.end);
        }
    }
    out
}

/// A unit of background reparse work produced by
/// [`IncrementalSession::apply_edit`]: the edited old tree to reparse
/// from, the new source snapshot, and the versions involved.
#[derive(Debug)]
pub struct ReparseJob {
    old_tree: Option<SyntaxTree>,
    source: Arc<[u8]>,
    base_version: u64,
    target_version: u64,
    /// Session incarnation this job belongs to (issue #640): bumped
    /// every time the session is reopened on a new document, whose
    /// version numbering restarts from 0.
    epoch: u64,
    viewport: Option<Range<usize>>,
    timeout: Option<Duration>,
    exact_changed_ranges: bool,
}

impl ReparseJob {
    /// The buffer version of the source this job reparses *from* (the
    /// previous committed/head version).
    pub fn base_version(&self) -> u64 {
        self.base_version
    }

    /// The buffer version of the source this job reparses *to*.
    pub fn target_version(&self) -> u64 {
        self.target_version
    }

    /// The source snapshot to parse.
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    /// The session incarnation this job belongs to. Jobs from an
    /// earlier incarnation (a previous document on the same session)
    /// commit as stale (issue #640).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Caps the parse at roughly `timeout` from when
    /// [`run`](Self::run) starts: the progress callback stops the
    /// parse past the deadline and `run` returns `None`. Returns
    /// `self` for chaining.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Requests exact tree-to-tree changed ranges in the result
    /// (tree-sitter's O(tree) changed-range walk), instead of the
    /// default conservative whole-source invalidation. Exact ranges
    /// preserve cached spans far from the edit; they cost roughly as
    /// much as the incremental reparse itself on large files, so the
    /// typing hot path should leave this off and let the viewport
    /// refill on demand. Returns `self` for chaining.
    pub fn with_exact_changed_ranges(mut self, exact: bool) -> Self {
        self.exact_changed_ranges = exact;
        self
    }

    /// Runs the reparse: checks `token` first, reparses incrementally
    /// (or in full when falling back, see [`Parser::parse`]), computes
    /// changed ranges against the edited old tree, and highlights the
    /// requested viewport if one was set. Returns `None` when the
    /// token was already cancelled or the parse was abandoned/failed;
    /// the caller keeps displaying the previous tree in that case.
    pub fn run(
        &self,
        parser: &mut Parser,
        highlighter: &Highlighter,
        token: &CancellationToken,
    ) -> Option<ReparseResult> {
        if token.is_cancelled() {
            return None;
        }
        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        let mut should_continue =
            || !token.is_cancelled() && deadline.is_none_or(|deadline| Instant::now() < deadline);
        let fell_back_full_parse = self
            .old_tree
            .as_ref()
            .map(|tree| tree.has_error())
            .unwrap_or(true);
        let tree = parser
            .parse_cancellable(&self.source, self.old_tree.as_ref(), &mut should_continue)
            .ok()?;
        let changed_ranges = match (&self.old_tree, self.exact_changed_ranges) {
            (Some(old_tree), true) => old_tree.changed_ranges(&tree),
            // Default: conservative whole-source invalidation. The
            // commit path drops cached spans in these ranges and the
            // viewport refills on demand, which is cheaper than the
            // O(tree) exact walk on every keystroke.
            _ => std::iter::once(0..self.source.len()).collect(),
        };
        let viewport_spans = self
            .viewport
            .clone()
            .map(|viewport| highlighter.highlight(&tree, &self.source, viewport));
        Some(ReparseResult {
            tree,
            source: Arc::clone(&self.source),
            base_version: self.base_version,
            target_version: self.target_version,
            epoch: self.epoch,
            changed_ranges,
            fell_back_full_parse,
            viewport: self.viewport.clone(),
            viewport_spans,
        })
    }

    /// Runs [`run`](Self::run) on a fresh background thread with its
    /// own [`Parser`] and [`Highlighter`] built from `definition`
    /// (both are per-thread objects; the tree and source snapshot move
    /// with the job). The shell's executor can instead keep worker
    /// threads with resident parsers and call `run` directly.
    pub fn spawn(
        self,
        definition: LanguageDefinition,
        token: CancellationToken,
    ) -> std::thread::JoinHandle<Option<ReparseResult>> {
        std::thread::spawn(move || {
            let mut parser = definition.parser().ok()?;
            let highlighter = definition.highlighter().ok()?;
            self.run(&mut parser, &highlighter, &token)
        })
    }
}

/// The outcome of a completed [`ReparseJob::run`], ready to be
/// committed (or dropped as stale) by [`IncrementalSession::commit`].
#[derive(Debug)]
pub struct ReparseResult {
    tree: SyntaxTree,
    source: Arc<[u8]>,
    base_version: u64,
    target_version: u64,
    epoch: u64,
    changed_ranges: Vec<Range<usize>>,
    fell_back_full_parse: bool,
    viewport: Option<Range<usize>>,
    viewport_spans: Option<Vec<HighlightSpan>>,
}

impl ReparseResult {
    /// The newly parsed tree.
    pub fn tree(&self) -> &SyntaxTree {
        &self.tree
    }

    /// The source snapshot this tree was parsed from.
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    /// Buffer version of the source before the job's edit(s).
    pub fn base_version(&self) -> u64 {
        self.base_version
    }

    /// Buffer version of the source this result describes.
    pub fn target_version(&self) -> u64 {
        self.target_version
    }

    /// The session incarnation this result belongs to (see
    /// [`ReparseJob::epoch`]).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Byte ranges (new-source coordinates) to invalidate in the
    /// highlight cache: the exact tree-to-tree changed ranges when
    /// the job requested them, otherwise the whole source
    /// (conservative). Cached spans inside them must not be shown.
    pub fn changed_ranges(&self) -> &[Range<usize>] {
        &self.changed_ranges
    }

    /// Whether the parse fell back to a full parse because there was
    /// no reusable error-free old tree (issue #128).
    pub fn fell_back_full_parse(&self) -> bool {
        self.fell_back_full_parse
    }

    /// Highlight spans for the job's viewport, if one was requested.
    pub fn viewport_spans(&self) -> Option<&[HighlightSpan]> {
        self.viewport_spans.as_deref()
    }
}

/// Whether [`IncrementalSession::commit`] accepted a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The result was newer than the committed tree and is now the
    /// displayed tree; cache invalidation was applied.
    Applied,
    /// The result was not newer than the committed tree (a later
    /// version already committed, or the same version committed
    /// twice), or it belongs to an earlier session incarnation
    /// (issue #640), and was dropped without touching session state.
    StaleDropped,
}

/// Per-document syntax state: committed tree + edited head tree +
/// highlight cache, with version-tagged background reparses.
///
/// Create with [`new`](Self::new), seed with
/// [`parse_initial`](Self::parse_initial) (small documents / first
/// paint) or an initial job from [`initial_job`](Self::initial_job)
/// (background), then drive the edit → job → commit loop described in
/// the module docs. Not `Sync`: like [`Parser`], a session is used
/// from the foreground thread; background work happens inside jobs.
#[derive(Clone)]
pub struct IncrementalSession {
    highlighter: Arc<Highlighter>,
    committed_tree: Option<SyntaxTree>,
    committed_source: Option<Arc<[u8]>>,
    committed_version: Option<u64>,
    // Head = committed state with every issued edit's InputEdit
    // applied (but not yet reparsed). Jobs chain onto it so rapid
    // typing builds one cumulative edited tree.
    head_tree: Option<SyntaxTree>,
    head_source: Option<Arc<[u8]>>,
    head_version: Option<u64>,
    cache: HighlightCache,
    /// Incarnation counter, bumped by every reopen
    /// ([`initial_job`](Self::initial_job) /
    /// [`parse_initial`](Self::parse_initial)): a reopened document's
    /// versions restart at 0, so version numbers alone cannot reject
    /// a previous document's held result (issue #640).
    epoch: u64,
}

impl IncrementalSession {
    /// Creates an empty session for `definition`'s grammar, compiling
    /// its highlight query.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if the highlight query does not compile.
    pub fn new(definition: LanguageDefinition) -> Result<Self, SyntaxError> {
        Ok(Self {
            highlighter: Arc::new(definition.highlighter()?),
            committed_tree: None,
            committed_source: None,
            committed_version: None,
            head_tree: None,
            head_source: None,
            head_version: None,
            cache: HighlightCache::new(),
            epoch: 0,
        })
    }

    /// The compiled [`Highlighter`] this session highlights with.
    pub fn highlighter(&self) -> &Highlighter {
        &self.highlighter
    }

    /// The last committed tree: the one highlighting and display use.
    pub fn committed_tree(&self) -> Option<&SyntaxTree> {
        self.committed_tree.as_ref()
    }

    /// The source snapshot the committed tree was parsed from.
    pub fn committed_source(&self) -> Option<&[u8]> {
        self.committed_source.as_deref()
    }

    /// Buffer version of the committed tree, if any.
    pub fn committed_version(&self) -> Option<u64> {
        self.committed_version
    }

    /// Newest buffer version an edit has been issued for, if any.
    pub fn latest_version(&self) -> Option<u64> {
        self.head_version
    }

    /// The current session incarnation: bumped on every reopen
    /// ([`initial_job`](Self::initial_job)). Results carrying any
    /// other epoch commit as stale (issue #640).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The highlight cache (spans + coverage for the committed tree).
    pub fn cache(&self) -> &HighlightCache {
        &self.cache
    }

    /// Parses `source` in full on the caller's thread and commits it
    /// as both the committed tree and the edit head. For opening a
    /// document on the foreground path; large documents should use
    /// [`initial_job`](Self::initial_job) on a background thread via
    /// [`ReparseJob::spawn`] instead. Resets the highlight cache.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::ParseFailed`] if tree-sitter produces no
    /// tree (does not happen for a successfully built parser).
    pub fn parse_initial(
        &mut self,
        parser: &mut Parser,
        source: Arc<[u8]>,
        version: u64,
    ) -> Result<(), SyntaxError> {
        let job = self.initial_job(source, version);
        let token = CancellationToken::new();
        let result = job
            .run(parser, &self.highlighter, &token)
            .ok_or(SyntaxError::ParseFailed)?;
        self.committed_version = None;
        self.cache.clear();
        self.commit(result);
        Ok(())
    }

    /// A full-parse job for opening a document (no old tree to reuse).
    /// Records `source` as the edit head so edits issued before the
    /// job commits still chain correctly. Commit its result like any
    /// other job.
    ///
    /// Opening a document resets the session's committed/head tree
    /// state: edits must never chain onto a previous document's
    /// tree (its `InputEdit` coordinates belong to the new source),
    /// and a reopened document's version numbering starts fresh.
    pub fn initial_job(&mut self, source: Arc<[u8]>, version: u64) -> ReparseJob {
        self.head_tree = None;
        // The previous document's committed tree/source must go too
        // (issue #638): leaving them in place made `committed_tree()`
        // hand back the old document (with `committed_version() ==
        // None`) and `highlight_viewport` fill the new document's
        // cache from the old tree before the initial job commits.
        self.committed_tree = None;
        self.committed_source = None;
        self.committed_version = None;
        self.cache.clear();
        self.head_source = Some(Arc::clone(&source));
        self.head_version = Some(version);
        self.epoch = self.epoch.wrapping_add(1);
        ReparseJob {
            old_tree: None,
            source,
            base_version: version,
            target_version: version,
            epoch: self.epoch,
            viewport: None,
            timeout: None,
            exact_changed_ranges: false,
        }
    }

    /// Records one buffer edit and returns its background reparse job.
    ///
    /// `edit` is expressed against the source at
    /// [`latest_version`](Self::latest_version) (chaining onto any
    /// still-uncommitted jobs), `new_source` is the full source after
    /// the edit at buffer version `new_version`, and `viewport` is the
    /// byte range to highlight in the job (typically the visible
    /// lines). The highlight cache is invalidated around the edit
    /// immediately, so spans served before the reparse lands are never
    /// styled from the pre-edit text at post-edit offsets.
    ///
    /// The caller guarantees `new_source ==
    /// edit.apply_to(previous_source)`; checking that here would cost
    /// an O(source) pass per keystroke.
    pub fn apply_edit(
        &mut self,
        edit: ByteEdit,
        new_source: Arc<[u8]>,
        new_version: u64,
        viewport: Option<Range<usize>>,
    ) -> ReparseJob {
        let old_tree = self.head_tree.clone();
        let old_source: Arc<[u8]> = self
            .head_source
            .clone()
            .unwrap_or_else(|| Arc::from(&[][..]));
        let base_version = self.head_version.unwrap_or(new_version);
        let old_len = old_source.len();
        // Apply the edit to the head tree clone so the job's reparse
        // can reuse everything outside the edit (unless the head tree
        // is broken, in which case Parser::parse falls back).
        let edited_tree = old_tree.map(|mut tree| {
            let input_edit = edit.input_edit(&old_source);
            tree.edit(&input_edit);
            tree
        });
        self.cache
            .invalidate_for_edit(edit.clamped_range(old_len), edit.inserted().len());
        self.head_tree = edited_tree.clone();
        self.head_source = Some(Arc::clone(&new_source));
        self.head_version = Some(new_version);
        ReparseJob {
            old_tree: edited_tree,
            source: new_source,
            base_version,
            target_version: new_version,
            epoch: self.epoch,
            viewport,
            timeout: None,
            exact_changed_ranges: false,
        }
    }

    /// Commits a finished reparse if it is newer than the committed
    /// tree. Stale results (older than, or equal to, the committed
    /// version) are dropped untouched. On commit, cached spans in the
    /// result's changed ranges are invalidated and viewport spans from
    /// the job replace whatever was cached there.
    pub fn commit(&mut self, result: ReparseResult) -> CommitOutcome {
        if result.epoch != self.epoch {
            // Produced for a previous document on this session
            // (issue #640): its version numbers restart-collide with
            // the current document's, so only the epoch separates them.
            return CommitOutcome::StaleDropped;
        }
        if let Some(committed) = self.committed_version {
            if result.target_version <= committed {
                return CommitOutcome::StaleDropped;
            }
        }
        if matches!(self.head_version, Some(head) if head != result.target_version) {
            // Newer edits already issued: the cache is in head
            // coordinates (apply_edit shifted it for serving before
            // the reparse lands), while this result's changed ranges
            // and viewport spans are in committed-source coordinates.
            // Mixing the two corrupts offsets — a later apply_edit
            // would shift committed spans by a head delta. Clear the
            // cache instead; highlight_viewport refills from the
            // committed tree on demand (issue #499).
            self.cache.clear();
        } else {
            self.cache.invalidate_ranges(&result.changed_ranges);
            if let (Some(viewport), Some(spans)) =
                (result.viewport, result.viewport_spans.as_deref())
            {
                self.cache.insert_spans(spans);
                self.cache.add_coverage(viewport);
            }
        }
        // If this result is the edit head, rebase the head onto the
        // clean committed tree so the next edit chains from here.
        if self.head_version == Some(result.target_version) {
            self.head_tree = Some(result.tree.clone());
            self.head_source = Some(Arc::clone(&result.source));
        }
        self.committed_tree = Some(result.tree);
        self.committed_source = Some(result.source);
        self.committed_version = Some(result.target_version);
        CommitOutcome::Applied
    }

    /// Highlights `range` of the committed source, filling cache gaps
    /// from the committed tree and serving the rest from the cache.
    /// Returns clipped, sorted spans. Empty when nothing has been
    /// committed yet. Ranges clamp to the committed source.
    ///
    /// While an edit is uncommitted (`head_version !=
    /// committed_version`) the cache lives in head coordinates —
    /// `apply_edit` shifted it for serving the current buffer — so
    /// this method bypasses it entirely and highlights the committed
    /// range fresh from the committed tree, leaving the cache
    /// untouched (issue #641). Inserting committed-coordinate spans
    /// into the head cache (or serving head-shifted spans as
    /// committed) would poison both coordinate systems; the same
    /// applies right after a behind-head commit cleared the cache.
    pub fn highlight_viewport(&mut self, range: Range<usize>) -> Vec<HighlightSpan> {
        let (Some(tree), Some(source)) = (&self.committed_tree, &self.committed_source) else {
            return Vec::new();
        };
        let start = range.start.min(source.len());
        let end = range.end.min(source.len());
        if start >= end {
            return Vec::new();
        }
        if self.head_version != self.committed_version {
            return self.highlighter.highlight(tree, source, start..end);
        }
        let gaps = self.cache.uncovered(start..end);
        for gap in gaps {
            let spans = self.highlighter.highlight(tree, source, gap.clone());
            self.cache.insert_spans(&spans);
            self.cache.add_coverage(gap);
        }
        self.cache.spans_in(start..end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageRegistry;
    use crate::Language;

    fn rust_definition() -> LanguageDefinition {
        LanguageRegistry::builtin()
            .get(Language::Rust)
            .copied()
            .unwrap()
    }

    fn fresh_parser() -> Parser {
        rust_definition().parser().unwrap()
    }

    fn session_with(source: &str) -> (IncrementalSession, Parser) {
        let mut session = IncrementalSession::new(rust_definition()).unwrap();
        let mut parser = fresh_parser();
        session
            .parse_initial(&mut parser, Arc::from(source.as_bytes()), 0)
            .unwrap();
        (session, parser)
    }

    fn invariants(cache: &HighlightCache) {
        let mut previous_end = 0usize;
        for span in cache.all() {
            assert!(
                span.start_byte >= previous_end,
                "overlap/unsorted: {span:?}"
            );
            assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
            previous_end = span.end_byte;
        }
        let mut previous_end = 0usize;
        for interval in cache.covered_ranges() {
            assert!(
                interval.start >= previous_end,
                "coverage overlap: {interval:?}"
            );
            assert!(
                interval.start < interval.end,
                "empty coverage: {interval:?}"
            );
            previous_end = interval.end;
        }
    }

    #[test]
    fn byte_edit_applies_and_builds_input_edit() {
        // Single-line replacement ("1" is at byte 20).
        let old = b"fn main() { let x = 1; }";
        let edit = ByteEdit::new(20..21, b"2".to_vec());
        assert_eq!(edit.apply_to(old), b"fn main() { let x = 2; }");
        let input = edit.input_edit(old);
        assert_eq!(input.start_byte, 20);
        assert_eq!(input.old_end_byte, 21);
        assert_eq!(input.new_end_byte, 21);
        assert_eq!(input.start_position, tree_sitter::Point::new(0, 20));
        assert_eq!(input.new_end_position, tree_sitter::Point::new(0, 21));

        // Multi-line insertion: rows/columns track \n bytes.
        let old = b"a\nb";
        let edit = ByteEdit::new(2..2, b"x\ny".to_vec());
        let input = edit.input_edit(old);
        assert_eq!(input.start_position, tree_sitter::Point::new(1, 0));
        assert_eq!(input.old_end_position, tree_sitter::Point::new(1, 0));
        assert_eq!(input.new_end_position, tree_sitter::Point::new(2, 1));
        assert_eq!(edit.new_range(old.len()), 2..5);
        assert_eq!(edit.delta_len(old.len()), 3);

        // Deletion and clamping past EOF (never panics).
        let edit = ByteEdit::new(1..999, Vec::new());
        assert_eq!(edit.apply_to(b"abc"), b"a");
        assert_eq!(edit.clamped_range(3), 1..3);
        assert_eq!(edit.delta_len(3), -2);
    }

    #[test]
    fn byte_edit_from_char_edit_matches_buffer_edits() {
        // Drive a real kestrel-buffer through the same edit the shell
        // would, and check the char->byte translation agrees with the
        // buffer's own index, including multi-byte characters.
        let mut buffer = kestrel_buffer::Buffer::from_text("let café = 1;\nlet x = 2;");
        let old_source = buffer.text();
        let expected_byte_start = buffer.char_to_byte(9);
        let edit = ByteEdit::from_char_edit(old_source.as_bytes(), 9..10, b"42");
        buffer.replace(9..10, "42");
        assert_eq!(
            edit.apply_to(old_source.as_bytes()),
            buffer.text().as_bytes()
        );
        assert_eq!(edit.range().start, expected_byte_start);
    }

    #[test]
    fn cancellation_token_is_shared_and_idempotent() {
        let token = CancellationToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        clone.cancel();
        clone.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn apply_edit_then_run_matches_fresh_parse_and_highlight() {
        let source = "fn main() { let x = 1; }";
        let (mut session, mut parser) = session_with(source);
        let edit = ByteEdit::new(20..21, b"2".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&new_source), 1, Some(0..new_source.len()));
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert!(
            !result.fell_back_full_parse(),
            "clean old tree must stay incremental"
        );
        let fresh = parser.parse(&new_source, None).unwrap();
        assert_eq!(result.tree().to_sexp(), fresh.to_sexp());
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        assert_eq!(session.committed_version(), Some(1));
        invariants(session.cache());
        // Viewport spans committed by the job equal a fresh highlight.
        let expected = session.highlighter().highlight_all(
            session.committed_tree().unwrap(),
            session.committed_source().unwrap(),
        );
        assert_eq!(session.cache().spans_in(0..new_source.len()), expected);
    }

    #[test]
    fn commit_behind_head_clears_cache_instead_of_mixing_coordinates() {
        // Issue #499: committing job A while edit B is already issued
        // (head ahead) must not leave A-coordinate viewport spans —
        // or B-coordinate survivors past A's length — in the cache:
        // the next apply_edit would shift them by a head-coordinate
        // delta and serve them at wrong offsets.
        let source = "fn alpha() {} fn beta() {}";
        let (mut session, mut parser) = session_with(source);
        let filled = session.highlight_viewport(0..source.len());
        assert!(!filled.is_empty());

        // Edit A: insert "x" at 0. Run its job (viewport = whole A
        // source so the result carries viewport spans) but do not
        // commit yet.
        let src_a = format!("x{source}");
        let job_a = session.apply_edit(
            ByteEdit::new(0..0, b"x".to_vec()),
            Arc::from(src_a.as_bytes()),
            1,
            Some(0..src_a.len()),
        );
        let token = CancellationToken::new();
        let result_a = job_a
            .run(&mut parser, session.highlighter(), &token)
            .unwrap();

        // Edit B issued before A commits: insert "yy" at 0.
        let src_b = format!("yy{src_a}");
        let _job_b = session.apply_edit(
            ByteEdit::new(0..0, b"yy".to_vec()),
            Arc::from(src_b.as_bytes()),
            2,
            None,
        );

        // Commit A while head (B) is ahead: applied as the committed
        // tree, but the cache must be cleared — neither coordinate
        // system's spans are sound in the other.
        assert_eq!(session.commit(result_a), CommitOutcome::Applied);
        assert_eq!(session.committed_version(), Some(1));
        assert!(
            session.cache().all().is_empty() && session.cache().covered_ranges().is_empty(),
            "commit behind head must clear the cache, got spans {:?} covered {:?}",
            session.cache().all(),
            session.cache().covered_ranges()
        );

        // A further edit C must not resurrect wrong-coordinate spans:
        // the cache stays empty until a head commit refills it.
        let src_c = format!("zzz{src_b}");
        let _job_c = session.apply_edit(
            ByteEdit::new(0..0, b"zzz".to_vec()),
            Arc::from(src_c.as_bytes()),
            3,
            None,
        );
        assert!(session.cache().all().is_empty());
        invariants(session.cache());
    }

    #[test]
    fn broken_old_tree_falls_back_but_matches_fresh() {
        // The #128 minimized case driven through a session.
        let source = "\"\"[0[\"f]] (";
        let (mut session, mut parser) = session_with(source);
        assert!(session.committed_tree().unwrap().has_error());
        let edit = ByteEdit::new(10..11, b"\"".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&new_source), 1, None);
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert!(result.fell_back_full_parse());
        let fresh = parser.parse(&new_source, None).unwrap();
        assert_eq!(result.tree().to_sexp(), fresh.to_sexp());
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        assert_eq!(session.committed_source().unwrap(), &new_source[..]);
    }

    #[test]
    fn stale_results_are_dropped_newer_ones_applied() {
        let source = "let a = 1;";
        let (mut session, mut parser) = session_with(source);
        // Two jobs in flight: v1 then v2 (chained edits).
        let edit1 = ByteEdit::new(8..9, b"2".to_vec());
        let src1: Arc<[u8]> = Arc::from(edit1.apply_to(source.as_bytes()).as_slice());
        let job1 = session.apply_edit(edit1, Arc::clone(&src1), 1, None);
        let edit2 = ByteEdit::new(8..9, b"3".to_vec());
        let src2: Arc<[u8]> = Arc::from(edit2.apply_to(&src1).as_slice());
        let job2 = session.apply_edit(edit2, Arc::clone(&src2), 2, None);
        let token = CancellationToken::new();
        let result2 = job2
            .run(&mut parser, session.highlighter(), &token)
            .unwrap();
        let result1 = job1
            .run(&mut parser, session.highlighter(), &token)
            .unwrap();
        // Newer commits first; the older result arriving later is stale.
        assert_eq!(session.commit(result2), CommitOutcome::Applied);
        assert_eq!(session.commit(result1), CommitOutcome::StaleDropped);
        assert_eq!(session.committed_version(), Some(2));
        assert_eq!(session.committed_source().unwrap(), &src2[..]);
        let fresh = parser.parse(&src2, None).unwrap();
        assert_eq!(session.committed_tree().unwrap().to_sexp(), fresh.to_sexp());
    }

    #[test]
    fn reused_session_initial_job_does_not_chain_onto_foreign_tree() {
        // Regression: initial_job used to leave the previous
        // document's head tree in place, so an edit issued before
        // the initial job committed applied its InputEdit (computed
        // against the new source) to the old document's clean tree
        // and committed a tree that dropped declarations.
        let (mut session, mut parser) = session_with("fn a() { let x = 1; }");
        let doc_b = "fn bbbbb() { let yyyyy = \"hello\"; let z = 2; }";
        let source_b: Arc<[u8]> = Arc::from(doc_b.as_bytes());
        let _initial = session.initial_job(Arc::clone(&source_b), 0);
        let at = doc_b.find("hello").unwrap();
        let edit = ByteEdit::new(at..at + 5, b"world".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(doc_b.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&new_source), 1, None);
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        assert_eq!(session.committed_version(), Some(1));
        let fresh = parser.parse(&new_source, None).unwrap();
        assert_eq!(session.committed_tree().unwrap().to_sexp(), fresh.to_sexp());
    }

    #[test]
    fn held_result_from_previous_document_cannot_commit_over_new_one() {
        // Regression (issue #640): versions restart at 0 for a reopened
        // document, so a result produced for document A (target
        // version 1) held across the reopen would otherwise commit
        // over document B (version 0) and wedge it — B's own edits at
        // version <= A's would all drop as stale.
        let doc_a = "fn a() { let x = 1; }";
        let (mut session, mut parser) = session_with(doc_a);
        let edit = ByteEdit::new(17..18, b"2".to_vec());
        let src_a: Arc<[u8]> = Arc::from(edit.apply_to(doc_a.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&src_a), 1, None);
        let token = CancellationToken::new();
        let held_a = job.run(&mut parser, session.highlighter(), &token).unwrap();

        let doc_b = "fn bbbbb() { let yyyyy = \"hello\"; }";
        session
            .parse_initial(&mut parser, Arc::from(doc_b.as_bytes()), 0)
            .unwrap();

        assert_eq!(session.commit(held_a), CommitOutcome::StaleDropped);
        assert_eq!(session.committed_version(), Some(0));
        assert_eq!(session.committed_source().unwrap(), doc_b.as_bytes());
        let fresh_b = parser.parse_str(doc_b, None).unwrap();
        assert_eq!(
            session.committed_tree().unwrap().to_sexp(),
            fresh_b.to_sexp()
        );

        // And the same hold across an uncommitted initial_job(B):
        // nothing from A may land while B has no committed tree.
        let (mut session, mut parser) = session_with(doc_a);
        let edit = ByteEdit::new(17..18, b"2".to_vec());
        let src_a: Arc<[u8]> = Arc::from(edit.apply_to(doc_a.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&src_a), 1, None);
        let held_a = job.run(&mut parser, session.highlighter(), &token).unwrap();
        let _initial_b = session.initial_job(Arc::from(doc_b.as_bytes()), 0);
        assert_eq!(session.commit(held_a), CommitOutcome::StaleDropped);
        assert_eq!(session.committed_version(), None);
        assert!(session.committed_tree().is_none());
    }

    #[test]
    fn initial_job_drops_previous_committed_tree_and_source() {
        // Regression (issue #638): `initial_job` reset the version
        // and head tree but left the previous document's committed
        // tree/source installed, so between issuing the initial job
        // and committing it, `highlight_viewport` filled the new
        // document's cache from the old document's tree.
        let doc_a = "fn a() { let x = 1; }";
        let (mut session, _parser) = session_with(doc_a);
        let filled = session.highlight_viewport(0..doc_a.len());
        assert!(!filled.is_empty(), "fixture: doc A highlights");

        let doc_b = "fn bbbbb() { let yyyyy = \"hello\"; let z = 2; }";
        let _initial = session.initial_job(Arc::from(doc_b.as_bytes()), 0);
        assert_eq!(session.committed_version(), None);
        assert!(
            session.committed_tree().is_none(),
            "doc A's tree must not survive initial_job for doc B"
        );
        assert!(
            session.committed_source().is_none(),
            "doc A's source must not survive initial_job for doc B"
        );
        assert!(
            session.highlight_viewport(0..doc_b.len()).is_empty(),
            "nothing committed for doc B yet: no spans may be served from doc A"
        );
        assert!(session.cache().all().is_empty());
    }

    #[test]
    fn exact_changed_ranges_are_opt_in_and_cover_the_edit() {
        let source = "fn main() { let x = 1; }";
        let (mut session, mut parser) = session_with(source);
        // Structure-changing edit (literal -> call): exact changed
        // ranges are structural, so a same-shape 1 -> 2 edit would
        // legitimately report none.
        let edit = ByteEdit::new(20..21, b"foo(2)".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let token = CancellationToken::new();
        // Default: conservative whole-source invalidation.
        let job = session.apply_edit(edit.clone(), Arc::clone(&new_source), 1, None);
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert_eq!(result.changed_ranges().len(), 1);
        assert_eq!(result.changed_ranges()[0], 0..new_source.len());
        // Opt-in exact ranges on a fresh session: non-empty, covering
        // the edit, and not the whole source for this localized edit.
        let (mut session, mut parser) = session_with(source);
        let job = session
            .apply_edit(edit, Arc::clone(&new_source), 1, None)
            .with_exact_changed_ranges(true);
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert!(!result.changed_ranges().is_empty());
        assert!(result
            .changed_ranges()
            .iter()
            .any(|range| range.start <= 20 && 26 <= range.end));
        assert!(
            !(result.changed_ranges().len() == 1
                && result.changed_ranges()[0] == (0..new_source.len()))
        );
    }

    #[test]
    fn cancelled_job_produces_no_result() {
        let source = "let a = 1;";
        let (mut session, mut parser) = session_with(source);
        let edit = ByteEdit::new(8..9, b"2".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session.apply_edit(edit, new_source, 1, None);
        let token = CancellationToken::new();
        token.cancel();
        assert!(job
            .run(&mut parser, session.highlighter(), &token)
            .is_none());
        assert_eq!(session.committed_version(), Some(0), "nothing committed");
    }

    #[test]
    fn spawn_runs_the_job_on_a_background_thread() {
        let source = "fn f() { let x = 1; }";
        let (mut session, mut parser) = session_with(source);
        let edit = ByteEdit::new(17..18, b"2".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&new_source), 1, Some(0..5));
        let handle = job.spawn(rust_definition(), CancellationToken::new());
        let result = handle
            .join()
            .unwrap()
            .expect("background reparse must succeed");
        let fresh = parser.parse(&new_source, None).unwrap();
        assert_eq!(result.tree().to_sexp(), fresh.to_sexp());
        assert_eq!(session.commit(result), CommitOutcome::Applied);
    }

    #[test]
    fn highlight_viewport_while_edit_pending_serves_committed_without_poisoning_cache() {
        // Regression (issue #641): after apply_edit the cache lives
        // in head coordinates (invalidated/shifted for serving), but
        // highlight_viewport speaks committed coordinates. While an
        // edit is uncommitted it must serve committed spans WITHOUT
        // inserting them into the head-coordinate cache (or serving
        // head-shifted spans as committed ones).
        let source = "fn main() { let x = 1; }";
        let (mut session, mut parser) = session_with(source);
        let committed_spans = session.highlight_viewport(0..source.len());
        assert!(!committed_spans.is_empty());

        // Edit issued, reparse not yet run/committed: insert at 0.
        let edit = ByteEdit::new(0..0, b"zz".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let _job = session.apply_edit(edit, Arc::clone(&new_source), 1, None);
        let cache_after_edit: Vec<HighlightSpan> = session.cache().all().to_vec();
        let coverage_after_edit: Vec<Range<usize>> = session.cache().covered_ranges().to_vec();

        // Documented contract: highlight_viewport highlights the
        // committed source. The answer must equal a fresh highlight
        // of the committed tree/source…
        let served = session.highlight_viewport(0..source.len());
        let expected = session
            .highlighter()
            .highlight_all(session.committed_tree().unwrap(), source.as_bytes());
        assert_eq!(served, expected);
        assert_eq!(served, committed_spans);
        // …and the head-coordinate cache must be byte-identical:
        // nothing committed-coordinate was inserted, nothing shifted.
        assert_eq!(session.cache().all(), cache_after_edit.as_slice());
        assert_eq!(
            session.cache().covered_ranges(),
            coverage_after_edit.as_slice()
        );
        invariants(session.cache());

        // Once the pending edit commits, the cache path resumes and
        // serves the new source's spans exactly.
        let job = {
            // Re-issue a job for the same head state is not possible
            // (apply_edit already consumed it), so drive a fresh
            // edit + job + commit instead.
            let edit = ByteEdit::new(0..0, b"q".to_vec());
            let src2: Arc<[u8]> = Arc::from(edit.apply_to(&new_source).as_slice());
            session.apply_edit(edit, Arc::clone(&src2), 2, None)
        };
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        let committed_now = session.committed_source().unwrap().to_vec();
        let served = session.highlight_viewport(0..committed_now.len());
        let expected = session
            .highlighter()
            .highlight_all(session.committed_tree().unwrap(), &committed_now);
        assert_eq!(served, expected);
        invariants(session.cache());
    }

    #[test]
    fn highlight_viewport_after_behind_head_commit_does_not_refill_cache() {
        // Issue #641, second half: committing job A while edit B is
        // already issued clears the cache (#499). The next
        // highlight_viewport must serve A's committed spans fresh
        // WITHOUT refilling the (head-coordinate) cache with them —
        // head (B) != committed (A) still holds.
        let source = "fn alpha() {} fn beta() {}";
        let (mut session, mut parser) = session_with(source);
        assert!(!session.highlight_viewport(0..source.len()).is_empty());

        let src_a = format!("x{source}");
        let job_a = session.apply_edit(
            ByteEdit::new(0..0, b"x".to_vec()),
            Arc::from(src_a.as_bytes()),
            1,
            Some(0..src_a.len()),
        );
        let token = CancellationToken::new();
        let result_a = job_a
            .run(&mut parser, session.highlighter(), &token)
            .unwrap();
        let src_b = format!("yy{src_a}");
        let _job_b = session.apply_edit(
            ByteEdit::new(0..0, b"yy".to_vec()),
            Arc::from(src_b.as_bytes()),
            2,
            None,
        );
        assert_eq!(session.commit(result_a), CommitOutcome::Applied);
        assert_eq!(session.committed_version(), Some(1));
        assert!(session.cache().all().is_empty());

        let served = session.highlight_viewport(0..src_a.len());
        let expected = session
            .highlighter()
            .highlight_all(session.committed_tree().unwrap(), src_a.as_bytes());
        assert_eq!(served, expected);
        assert!(
            session.cache().all().is_empty() && session.cache().covered_ranges().is_empty(),
            "committed spans must not refill the head-coordinate cache"
        );
        invariants(session.cache());
    }

    #[test]
    fn highlight_viewport_fills_gaps_and_survives_edits() {
        let source = "fn main() { let x = 1; let y = \"s\"; }";
        let (mut session, mut parser) = session_with(source);
        let spans = session.highlight_viewport(0..source.len());
        assert!(!spans.is_empty());
        assert!(session.cache().covers(0..source.len()));
        invariants(session.cache());

        // Edit the literal 1 -> 42; cached spans before the edit stay,
        // the edited span is invalidated and rehighlighted correctly.
        let at = source.find("= 1").unwrap() + 2;
        let edit = ByteEdit::new(at..at + 1, b"42".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session.apply_edit(edit, Arc::clone(&new_source), 1, None);
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        let spans = session.highlight_viewport(0..new_source.len());
        let fresh_tree = parser.parse(&new_source, None).unwrap();
        let expected = session
            .highlighter()
            .highlight_all(&fresh_tree, &new_source);
        assert_eq!(spans, expected);
        let number = spans
            .iter()
            .find(|span| {
                span.contains_byte(new_source.windows(2).position(|w| w == b"42").unwrap())
            })
            .expect("edited number must be highlighted");
        assert_eq!(number.scope, crate::Scope::Number);
        invariants(session.cache());
    }

    #[test]
    fn cache_edit_invalidation_shifts_and_drops() {
        use crate::Scope;
        let mut cache = HighlightCache::new();
        cache.insert_spans(&[
            HighlightSpan::new(0, 3, Scope::Keyword),
            HighlightSpan::new(4, 5, Scope::Number),
            HighlightSpan::new(10, 14, Scope::String),
        ]);
        cache.add_coverage(0..20);
        // Replace byte 4..5 ("1") with "42": number span touching the
        // edit drops, string span after it shifts by +1, keyword stays.
        cache.invalidate_for_edit(4..5, 2);
        let spans: Vec<(usize, usize, Scope)> = cache
            .all()
            .iter()
            .map(|s| (s.start_byte, s.end_byte, s.scope))
            .collect();
        assert_eq!(spans, vec![(0, 3, Scope::Keyword), (11, 15, Scope::String)]);
        // Coverage keeps [0,4) and the shifted tail [6,21).
        assert_eq!(cache.covered_ranges(), &[0..4, 6..21]);
        assert!(cache.covers(0..4));
        assert!(!cache.covers(0..20));
        assert_eq!(cache.uncovered(0..20), vec![4..6]);
        invariants(&cache);
    }

    #[test]
    fn cache_changed_range_invalidation_cuts_spans_and_coverage() {
        use crate::Scope;
        let mut cache = HighlightCache::new();
        cache.insert_spans(&[
            HighlightSpan::new(0, 3, Scope::Keyword),
            HighlightSpan::new(4, 5, Scope::Number),
            HighlightSpan::new(10, 14, Scope::String),
        ]);
        cache.add_coverage(0..20);
        cache.invalidate_ranges(&std::iter::once(3..10).collect::<Vec<_>>());
        // Keyword ends at the range start (touching) and drops; the
        // string starts at the range end (touching) and drops too.
        // Dropped spans also lose coverage over their extents, so
        // only the never-styled tail [14, 20) stays covered.
        assert!(cache.is_empty());
        assert_eq!(cache.covered_ranges().len(), 1);
        assert_eq!(cache.covered_ranges()[0], 14..20);
        invariants(&cache);
    }

    #[test]
    fn cache_edit_invalidation_touching_span_loses_coverage() {
        use crate::Scope;
        // Regression: a span starting exactly at the edit's end
        // (the `+` in `1+2` when `1` is edited) is dropped as
        // touching, but its bytes stayed covered — and the
        // viewport refill trusts coverage, so it never came back.
        let mut cache = HighlightCache::new();
        cache.insert_spans(&[
            HighlightSpan::new(0, 3, Scope::Keyword),
            HighlightSpan::new(18, 19, Scope::Operator),
        ]);
        cache.add_coverage(0..20);
        cache.invalidate_for_edit(17..18, 1);
        let spans: Vec<(usize, usize, Scope)> = cache
            .all()
            .iter()
            .map(|s| (s.start_byte, s.end_byte, s.scope))
            .collect();
        assert_eq!(spans, vec![(0, 3, Scope::Keyword)]);
        assert_eq!(cache.covered_ranges(), &[0..17, 19..20]);
        assert_eq!(cache.uncovered(0..20), vec![17..19]);
        invariants(&cache);
    }

    #[test]
    fn exact_ranges_edit_keeps_adjacent_token_highlighted() {
        // Session-level repro of the cache bug above: same-shape
        // edit (tree-sitter reports no changed ranges), exact-ranges
        // mode, token adjacent to the edit.
        let source = "fn f() { let x = 1+2; }";
        let (mut session, mut parser) = session_with(source);
        let before = session.highlight_viewport(0..source.len());
        assert!(before.iter().any(|s| s.scope == crate::Scope::Operator));
        let at = source.find("1+2").unwrap();
        let edit = ByteEdit::new(at..at + 1, b"9".to_vec());
        let new_source: Arc<[u8]> = Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let job = session
            .apply_edit(edit, Arc::clone(&new_source), 1, None)
            .with_exact_changed_ranges(true);
        let token = CancellationToken::new();
        let result = job.run(&mut parser, session.highlighter(), &token).unwrap();
        assert_eq!(session.commit(result), CommitOutcome::Applied);
        let spans = session.highlight_viewport(0..new_source.len());
        let fresh_tree = parser.parse(&new_source, None).unwrap();
        let expected = session
            .highlighter()
            .highlight_all(&fresh_tree, &new_source);
        assert_eq!(spans, expected);
        invariants(session.cache());
    }

    #[test]
    fn cache_insert_replaces_overlaps_and_coalesces() {
        use crate::Scope;
        let mut cache = HighlightCache::new();
        cache.insert_spans(&[HighlightSpan::new(0, 10, Scope::String)]);
        cache.insert_spans(&[HighlightSpan::new(3, 5, Scope::StringEscape)]);
        let spans: Vec<(usize, usize, Scope)> = cache
            .all()
            .iter()
            .map(|s| (s.start_byte, s.end_byte, s.scope))
            .collect();
        assert_eq!(
            spans,
            vec![
                (0, 3, Scope::String),
                (3, 5, Scope::StringEscape),
                (5, 10, Scope::String),
            ]
        );
        // Adjacent same-scope spans coalesce.
        cache.insert_spans(&[HighlightSpan::new(10, 12, Scope::String)]);
        assert_eq!(cache.all().last().unwrap().end_byte, 12);
        invariants(&cache);
    }

    mod proptest_cases {
        use super::*;
        use std::time::{Duration, Instant};
        use tear_pbt::prelude::*;

        /// Hard per-parse deadline for generated inputs (issue #809);
        /// see the same guard in `parser::tests::proptest_cases`.
        /// Reparse jobs get it via `ReparseJob::with_timeout`; the
        /// initial and fresh parses go through `parse_bounded`.
        const PARSE_DEADLINE: Duration = Duration::from_secs(5);

        fn parse_bounded(parser: &mut Parser, source: &str) -> Result<SyntaxTree, SyntaxError> {
            let deadline = Instant::now() + PARSE_DEADLINE;
            let mut should_continue = || Instant::now() < deadline;
            parser.parse_cancellable(source.as_bytes(), None, &mut should_continue)
        }

        fn soup() -> Gen<Vec<u8>> {
            // Bounded at 0..40 bytes (was 0..80; issue #809). The
            // edit sequence stays at most 5 edits of at most 5
            // inserted bytes each, so texts stay under ~65 bytes;
            // the deadline above is the hard guard.
            gens::vec(
                gens::constant_from(vec![
                    b'f', b'n', b'l', b'e', b't', b' ', b'(', b')', b'{', b'}', b';', b'"', b'0',
                    b'1', b'\n', b'x', b'=', b'/', b'#', b'[', b']',
                ]),
                0..40,
            )
        }

        /// A sequence of edits driven through the session (each
        /// job run and committed in version order) must end at
        /// exactly the fresh-parse tree and highlighting of the
        /// final text — the session-level form of the #128
        /// invariant, including fallback behaviour.
        #[test]
        fn edit_sequence_matches_fresh() {
            property(
                gens::tuple((
                    soup(),
                    gens::vec(
                        gens::tuple((
                            gens::usize_range(0..=39),
                            gens::usize_range(0..=3),
                            gens::usize_range(0..=9),
                        )),
                        0..5,
                    ),
                )),
                |_cx, (seed_text, edits): (Vec<u8>, Vec<(usize, usize, usize)>)| {
                    let initial = String::from_utf8(seed_text).unwrap();
                    // Pre-flight the initial parse under the deadline:
                    // `session_with` re-parses the same bytes, which is
                    // then known to complete quickly (issue #809).
                    {
                        let mut probe = fresh_parser();
                        let probed = parse_bounded(&mut probe, &initial);
                        prop_assert!(
                            probed.is_ok(),
                            "initial parse exceeded {PARSE_DEADLINE:?} deadline \
                             (issue #809 pathological parse?): initial={initial:?}"
                        );
                    }
                    let (mut session, mut parser) = session_with(&initial);
                    let token = CancellationToken::new();
                    let mut current = initial.clone();
                    for (version, (start_seed, remove_len, ins_seed)) in edits.iter().enumerate() {
                        if current.is_empty() {
                            break;
                        }
                        let start = start_seed % (current.len() + 1);
                        let end = (start + (remove_len % 5)).min(current.len());
                        if !current.is_char_boundary(start) || !current.is_char_boundary(end) {
                            continue;
                        }
                        const INSERT_ALPHABET: &[u8] = b"fnletx01\"()[] \n";
                        let inserted: Vec<u8> = (0..(ins_seed % 6))
                            .map(|i| INSERT_ALPHABET[(ins_seed + i * 7) % INSERT_ALPHABET.len()])
                            .collect();
                        let edit = ByteEdit::new(start..end, inserted);
                        let new_bytes = edit.apply_to(current.as_bytes());
                        let new_source: Arc<[u8]> = Arc::from(new_bytes.as_slice());
                        let job = session
                            .apply_edit(edit, Arc::clone(&new_source), (version + 1) as u64, None)
                            .with_timeout(PARSE_DEADLINE);
                        let result = job.run(&mut parser, session.highlighter(), &token);
                        prop_assert!(
                            result.is_some(),
                            "reparse exceeded {PARSE_DEADLINE:?} deadline \
                             (issue #809 pathological parse?): new={:?}",
                            String::from_utf8_lossy(&new_bytes)
                        );
                        let result = result.unwrap();
                        prop_assert_eq!(session.commit(result), CommitOutcome::Applied);
                        current = String::from_utf8(new_bytes).unwrap();
                    }
                    let fresh_parse = parse_bounded(&mut parser, &current);
                    prop_assert!(
                        fresh_parse.is_ok(),
                        "fresh parse exceeded {PARSE_DEADLINE:?} deadline \
                         (issue #809 pathological parse?): current={current:?}"
                    );
                    let fresh = fresh_parse.unwrap();
                    let committed = session.committed_tree().expect("initial parse commits");
                    prop_assert_eq!(committed.to_sexp(), fresh.to_sexp());
                    prop_assert_eq!(
                        session
                            .highlighter()
                            .highlight_all(committed, current.as_bytes()),
                        session
                            .highlighter()
                            .highlight_all(&fresh, current.as_bytes())
                    );
                    // Viewport highlighting through the cache agrees too.
                    let via_cache = session.highlight_viewport(0..current.len());
                    prop_assert_eq!(
                        via_cache,
                        session
                            .highlighter()
                            .highlight_all(&fresh, current.as_bytes())
                    );
                },
            )
            .example((
                vec![
                    41u8, 32, 34, 34, 102, 48, 110, 108, 123, 40, 120, 61, 120, 48, 93, 61, 10, 32,
                    116, 34, 10, 123, 93, 41, 59, 101, 91, 35, 101, 32, 116, 41,
                ],
                vec![(18usize, 3usize, 8usize)],
            ))
            .runs(24)
            .max_shrink_trials(512)
            .failure_dir("none")
            .check();
        }
    }
}
