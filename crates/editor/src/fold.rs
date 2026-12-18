//! Pure editor-owned fold model (issue #741, slice 1).
//!
//! [`FoldState`] holds the installed, laminar fold ranges (byte anchors
//! plus inclusive line rows and nesting level), the `foldlevel`, and the
//! per-fold manual open/closed overrides keyed by [`FoldKey`]. Everything
//! here is pure over that state: no `Buffer` access, no frame rendering.
//! The editor owns the authoritative instance and drives it through
//! [`FoldState::apply_action`], [`FoldState::install`], and
//! [`FoldState::remap_edit`] (see `docs/vim-folds.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::ops::Range;

use kestrel_syntax::FoldRange;

/// Highest stored foldlevel: every realistic fold (level <= 99) is open.
/// Stored foldlevel is clamped to `0..=FOLD_LEVEL_ALL_OPEN`.
pub const FOLD_LEVEL_ALL_OPEN: i32 = 99;

/// A fold operation requested by a `z…` fold command (issue #741).
///
/// The Vim engine emits these as `VimEffect::Fold`; the definition lives
/// here so the shared pure transition lives in the editor, and
/// `kestrel_vim::state` re-exports it for every existing path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldAction {
    /// `zc`: close one fold under the cursor.
    Close,
    /// `zo`: open one fold under the cursor.
    Open,
    /// `za`: toggle the fold under the cursor.
    Toggle,
    /// `zC`: close all folds under the cursor, recursively.
    CloseRecursive,
    /// `zO`: open all folds under the cursor, recursively.
    OpenRecursive,
    /// `zA`: toggle the fold under the cursor, recursively.
    ToggleRecursive,
    /// `zv`: open just enough folds that the cursor line is not folded.
    OpenAtCursor,
    /// `zx`: re-apply `foldlevel` (undoing manual folds), then `zv`.
    Update,
    /// `zX`: re-apply `foldlevel` (undoing manual folds), without `zv`.
    Reset,
    /// `zm`: fold more — subtract from `foldlevel`.
    FoldMore,
    /// `zr`: fold less — add to `foldlevel` (reduce folding).
    FoldLess,
    /// `zM`: close all folds (`foldlevel` to 0); the `line` is unused.
    CloseAll,
    /// `zR`: open all folds (`foldlevel` to the highest level); the
    /// `line` is unused.
    OpenAll,
}

impl FoldAction {
    /// Stable snake_case spelling crossing the C boundary (the
    /// `action` field of the `fold` effect JSON, issue #741).
    pub fn as_str(&self) -> &'static str {
        match self {
            FoldAction::Close => "close",
            FoldAction::Open => "open",
            FoldAction::Toggle => "toggle",
            FoldAction::CloseRecursive => "close_recursive",
            FoldAction::OpenRecursive => "open_recursive",
            FoldAction::ToggleRecursive => "toggle_recursive",
            FoldAction::OpenAtCursor => "open_at_cursor",
            FoldAction::Update => "update",
            FoldAction::Reset => "reset",
            FoldAction::FoldMore => "fold_more",
            FoldAction::FoldLess => "fold_less",
            FoldAction::CloseAll => "close_all",
            FoldAction::OpenAll => "open_all",
        }
    }
}

/// A fold's identity across edits: its byte anchors in current buffer
/// coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FoldKey {
    /// Inclusive start byte offset of the fold.
    pub start_byte: usize,
    /// Exclusive end byte offset of the fold.
    pub end_byte: usize,
}

/// One installed fold range in normalized coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstalledFold {
    /// Byte anchor identity in current buffer coordinates.
    pub key: FoldKey,
    /// Zero-based first line (the visible header line).
    pub start_row: usize,
    /// Zero-based last line (inclusive, matching [`FoldRange`]).
    pub end_row: usize,
    /// Nesting depth among installed ranges; 1 is outermost.
    pub level: u32,
}

/// The editor-owned fold state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldState {
    /// Laminar, outermost-first installed folds.
    ranges: Vec<InstalledFold>,
    /// Key -> manual closed override (only keys matching installed folds).
    manual: BTreeMap<FoldKey, bool>,
    /// Folds with `level > foldlevel` are closed unless overridden.
    foldlevel: i32,
    /// `foldenable`; while false every fold is effectively open.
    enabled: bool,
    /// Bumps on any change to ranges, keys, levels, manual, foldlevel, or
    /// enabled.
    version: u64,
    /// Cached hidden line ranges derived from the state above.
    hidden: Vec<Range<usize>>,
}

impl Default for FoldState {
    fn default() -> Self {
        Self {
            ranges: Vec::new(),
            manual: BTreeMap::new(),
            foldlevel: FOLD_LEVEL_ALL_OPEN,
            enabled: true,
            version: 0,
            hidden: Vec::new(),
        }
    }
}

impl FoldState {
    /// Creates an empty fold state: all open (`foldlevel = 99`), enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs normalized fold ranges, reconciling manual overrides.
    ///
    /// Untrusted input is normalized: invalid byte spans and single-line
    /// spans are dropped, sorted by `(start_byte asc, end_byte desc)`,
    /// exact key duplicates removed, and crossing ranges dropped so the
    /// result is laminar. Levels are stack depth (outermost 1) capped at
    /// [`FOLD_LEVEL_ALL_OPEN`]. Manual overrides whose key does not match
    /// a new installed range are dropped; matching keys keep their state.
    pub fn install(&mut self, ranges: &[FoldRange]) {
        let mut candidates: Vec<FoldRange> = ranges
            .iter()
            .copied()
            .filter(|r| r.end_byte > r.start_byte && r.end_row > r.start_row)
            .collect();
        candidates.sort_by(|a, b| {
            a.start_byte
                .cmp(&b.start_byte)
                .then_with(|| b.end_byte.cmp(&a.end_byte))
        });
        candidates.dedup_by_key(|r| (r.start_byte, r.end_byte));

        let mut installed: Vec<InstalledFold> = Vec::with_capacity(candidates.len());
        let mut stack: Vec<usize> = Vec::new(); // end_byte of open ancestors
        for range in candidates {
            while stack.last().is_some_and(|&end| range.start_byte >= end) {
                stack.pop();
            }
            if let Some(&end) = stack.last() {
                if range.end_byte > end {
                    // Crosses the current stack top (starts inside it,
                    // ends outside it): drop the later range.
                    continue;
                }
            }
            let level = (stack.len() + 1).min(FOLD_LEVEL_ALL_OPEN as usize) as u32;
            stack.push(range.end_byte);
            installed.push(InstalledFold {
                key: FoldKey {
                    start_byte: range.start_byte,
                    end_byte: range.end_byte,
                },
                start_row: range.start_row,
                end_row: range.end_row,
                level,
            });
        }

        let installed_keys: BTreeSet<FoldKey> = installed.iter().map(|f| f.key).collect();
        let mut manual = std::mem::take(&mut self.manual);
        manual.retain(|key, _| installed_keys.contains(key));

        let changed = installed != self.ranges || manual != self.manual;
        if changed {
            self.ranges = installed;
            self.manual = manual;
            self.bump();
        }
    }

    /// Applies one `z…` fold action at `line`.
    ///
    /// The effective closed state of a fold is
    /// `enabled && manual[key].unwrap_or(level > foldlevel)`. Counts apply
    /// to `Close`, `Open`, `Toggle`, `FoldMore`, and `FoldLess`; recursive
    /// and global actions ignore them. Signal actions re-enable
    /// `foldenable` when they close or normalize state; opening actions
    /// leave `enabled` unchanged. State writes are recorded even while
    /// disabled. A cursor line in no fold is a no-op.
    pub fn apply_action(&mut self, action: FoldAction, line: usize, count: Option<NonZeroUsize>) {
        let count = count.map(NonZeroUsize::get).unwrap_or(1);
        let mut changed = false;

        match action {
            FoldAction::Close => {
                let targets: Vec<FoldKey> = {
                    let mut targets = Vec::new();
                    for fold in self.enclosing(line).rev() {
                        if !self.key_closed(fold.key, fold.level) {
                            targets.push(fold.key);
                            if targets.len() >= count {
                                break;
                            }
                        }
                    }
                    targets
                };
                if !targets.is_empty() {
                    for key in targets {
                        changed |= self.set_manual_entry(key, true);
                    }
                    changed |= self.set_enabled_entry(true);
                }
            }
            FoldAction::Open => {
                // Opening actions record state even while `foldenable` is
                // off, so target the *stored* closed folds rather than the
                // effective (all-open-while-disabled) state.
                let targets: Vec<FoldKey> = {
                    let mut targets = Vec::new();
                    for fold in self.enclosing(line) {
                        if self.stored_closed(fold.key, fold.level) {
                            targets.push(fold.key);
                            if targets.len() >= count {
                                break;
                            }
                        }
                    }
                    targets
                };
                for key in targets {
                    changed |= self.set_manual_entry(key, false);
                }
            }
            FoldAction::Toggle => {
                let innermost = self.enclosing(line).last().copied();
                if let Some(innermost) = innermost {
                    let closed = self.key_closed(innermost.key, innermost.level);
                    let targets: Vec<FoldKey> = {
                        let mut targets = Vec::new();
                        for fold in self.enclosing(line).rev() {
                            let is_closed = self.key_closed(fold.key, fold.level);
                            if is_closed == closed {
                                targets.push(fold.key);
                                if targets.len() >= count {
                                    break;
                                }
                            }
                        }
                        targets
                    };
                    for key in targets {
                        changed |= self.set_manual_entry(key, !closed);
                    }
                    if !closed {
                        changed |= self.set_enabled_entry(true);
                    }
                }
            }
            FoldAction::CloseRecursive => {
                let target = self.enclosing(line).next().copied();
                if let Some(target) = target {
                    let keys = self.subtree_keys(target.key);
                    for key in keys {
                        changed |= self.set_manual_entry(key, true);
                    }
                    changed |= self.set_enabled_entry(true);
                }
            }
            FoldAction::OpenRecursive => {
                let target = self.enclosing(line).next().copied();
                if let Some(target) = target {
                    let keys = self.subtree_keys(target.key);
                    for key in keys {
                        changed |= self.set_manual_entry(key, false);
                    }
                }
            }
            FoldAction::ToggleRecursive => {
                let target = self.enclosing(line).next().copied();
                if let Some(target) = target {
                    let was_closed = self.key_closed(target.key, target.level);
                    let new_closed = !was_closed;
                    let keys = self.subtree_keys(target.key);
                    for key in keys {
                        changed |= self.set_manual_entry(key, new_closed);
                    }
                    if new_closed {
                        changed |= self.set_enabled_entry(true);
                    }
                }
            }
            FoldAction::OpenAtCursor => {
                changed |= self.reveal_line_internal(line);
            }
            FoldAction::Update => {
                changed |= self.clear_manual_entry();
                changed |= self.set_enabled_entry(true);
                changed |= self.reveal_line_internal(line);
            }
            FoldAction::Reset => {
                changed |= self.clear_manual_entry();
                changed |= self.set_enabled_entry(true);
            }
            FoldAction::FoldMore => {
                let delta = i32::try_from(count).unwrap_or(i32::MAX);
                let level = self.foldlevel.saturating_sub(delta);
                changed |= self.set_foldlevel_entry(level);
                changed |= self.clear_manual_entry();
                changed |= self.set_enabled_entry(true);
            }
            FoldAction::FoldLess => {
                let delta = i32::try_from(count).unwrap_or(i32::MAX);
                let level = self.foldlevel.saturating_add(delta);
                changed |= self.set_foldlevel_entry(level);
                changed |= self.clear_manual_entry();
            }
            FoldAction::CloseAll => {
                changed |= self.set_foldlevel_entry(0);
                changed |= self.clear_manual_entry();
                changed |= self.set_enabled_entry(true);
            }
            FoldAction::OpenAll => {
                changed |= self.set_foldlevel_entry(FOLD_LEVEL_ALL_OPEN);
                changed |= self.clear_manual_entry();
            }
        }

        if changed {
            self.bump();
        }
    }

    /// Sorted, disjoint hidden line ranges contributed by closed folds.
    ///
    /// Only outermost closed folds contribute (their nested folds add
    /// nothing); while `enabled` is false the slice is empty. Cached and
    /// rebuilt when the state version changes.
    pub fn hidden_lines(&self) -> &[Range<usize>] {
        &self.hidden
    }

    /// The outermost closed fold whose header is `line`, if any.
    pub fn is_closed_header(&self, line: usize) -> Option<&InstalledFold> {
        self.ranges.iter().find(|fold| {
            fold.start_row == line
                && fold.end_row > fold.start_row
                && self.key_closed(fold.key, fold.level)
        })
    }

    /// Installed folds enclosing `line`, outermost-first. A fold whose
    /// header line is `line` counts as enclosing it.
    pub fn enclosing(&self, line: usize) -> impl DoubleEndedIterator<Item = &InstalledFold> + '_ {
        self.ranges
            .iter()
            .filter(move |fold| fold.start_row <= line && line <= fold.end_row)
    }

    /// Whether `fold` is effectively closed.
    pub fn is_effective_closed(&self, fold: &InstalledFold) -> bool {
        self.key_closed(fold.key, fold.level)
    }

    /// Remaps byte anchors and rows through one replacement hunk.
    ///
    /// The hunk replaces the byte span `replaced_bytes` (old coordinates)
    /// with `new_byte_len` bytes. `line_delta` is the hunk's line-count
    /// change; rows of folds strictly after the hunk shift by it, while
    /// intersecting folds recompute their rows from the remapped keys via
    /// `line_of_byte` (called with post-edit byte coordinates). Endpoint
    /// affinity is the §3.2 table in `docs/vim-folds.md`: pure insertions
    /// at a fold start/end move that endpoint past the inserted text;
    /// replacements join the fold at its start and include the
    /// replacement at its end; interior endpoints collapse to the
    /// replacement bounds; a fully deleted span collapses to an empty
    /// key (`start_byte == end_byte`) that the next [`Self::install`]
    /// reconcile drops.
    pub fn remap_edit(
        &mut self,
        replaced_bytes: Range<usize>,
        new_byte_len: usize,
        line_delta: isize,
        line_of_byte: &dyn Fn(usize) -> usize,
    ) {
        let a = replaced_bytes.start.min(replaced_bytes.end);
        let b = replaced_bytes.start.max(replaced_bytes.end);

        let new_ranges: Vec<InstalledFold> = self
            .ranges
            .iter()
            .map(|fold| {
                let start_byte = map_start(fold.key.start_byte, a, b, new_byte_len);
                let end_byte = map_end(fold.key.end_byte, a, b, new_byte_len);
                let key = FoldKey {
                    start_byte,
                    end_byte,
                };
                let strictly_before = fold.key.end_byte < a || (fold.key.end_byte == a && a < b);
                let strictly_after = fold.key.start_byte >= b;
                let (start_row, end_row) = if strictly_before {
                    (fold.start_row, fold.end_row)
                } else if strictly_after {
                    (
                        shift_row(fold.start_row, line_delta),
                        shift_row(fold.end_row, line_delta),
                    )
                } else {
                    (line_of_byte(start_byte), line_of_byte(end_byte))
                };
                InstalledFold {
                    key,
                    start_row,
                    end_row,
                    level: fold.level,
                }
            })
            .collect();

        let mut new_manual = BTreeMap::new();
        for (&key, &closed) in &self.manual {
            let mapped = FoldKey {
                start_byte: map_start(key.start_byte, a, b, new_byte_len),
                end_byte: map_end(key.end_byte, a, b, new_byte_len),
            };
            new_manual.insert(mapped, closed);
        }

        if new_ranges != self.ranges || new_manual != self.manual {
            self.ranges = new_ranges;
            self.manual = new_manual;
            self.bump();
        }
    }

    /// Manual-opens every closed fold enclosing `line` (`zv` at a line).
    pub fn reveal_line(&mut self, line: usize) {
        if self.reveal_line_internal(line) {
            self.bump();
        }
    }

    fn reveal_line_internal(&mut self, line: usize) -> bool {
        let targets: Vec<FoldKey> = self
            .enclosing(line)
            .filter(|fold| self.key_closed(fold.key, fold.level))
            .map(|fold| fold.key)
            .collect();
        let mut changed = false;
        for key in targets {
            changed |= self.set_manual_entry(key, false);
        }
        changed
    }

    /// Bridge write-back: intersects incoming manual state with installed
    /// keys, then applies `foldlevel` (clamped) and `enabled`.
    pub fn adopt_fold_closed_state(
        &mut self,
        manual: BTreeMap<FoldKey, bool>,
        foldlevel: i32,
        enabled: bool,
    ) {
        let installed_keys: BTreeSet<FoldKey> = self.ranges.iter().map(|f| f.key).collect();
        let new_manual: BTreeMap<FoldKey, bool> = manual
            .into_iter()
            .filter(|(key, _)| installed_keys.contains(key))
            .collect();
        let new_level = foldlevel.clamp(0, FOLD_LEVEL_ALL_OPEN);
        let changed =
            new_manual != self.manual || new_level != self.foldlevel || enabled != self.enabled;
        if changed {
            self.manual = new_manual;
            self.foldlevel = new_level;
            self.enabled = enabled;
            self.bump();
        }
    }

    /// Stored foldlevel, `0..=FOLD_LEVEL_ALL_OPEN`.
    pub fn foldlevel(&self) -> i32 {
        self.foldlevel
    }

    /// Sets `foldlevel`, clamped to `0..=FOLD_LEVEL_ALL_OPEN`; keeps
    /// manual overrides. Use [`Self::set_foldlevel_clear_manual`] for the
    /// `:set foldlevel` semantics required by `Editor::set_foldlevel`.
    pub fn set_foldlevel(&mut self, level: i32) {
        if self.set_foldlevel_entry(level) {
            self.bump();
        }
    }

    /// Sets `foldlevel` (clamped) and clears every manual override, as
    /// `:set foldlevel` does.
    pub fn set_foldlevel_clear_manual(&mut self, level: i32) {
        let changed = self.set_foldlevel_entry(level) | self.clear_manual_entry();
        if changed {
            self.bump();
        }
    }

    /// Whether folds are visible (`foldenable`).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Sets `foldenable`; while false hidden-line ranges are empty but
    /// stored manual/level state is retained.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.set_enabled_entry(enabled) {
            self.bump();
        }
    }

    /// Monotonic state version bumped on every effective change.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Highest installed fold level, or 0 when no folds are installed.
    pub fn max_level(&self) -> u32 {
        self.ranges.iter().map(|fold| fold.level).max().unwrap_or(0)
    }

    /// Installed folds, laminar and outermost-first.
    pub fn ranges(&self) -> &[InstalledFold] {
        &self.ranges
    }

    /// Manual open/closed overrides keyed by fold identity.
    pub fn manual(&self) -> &BTreeMap<FoldKey, bool> {
        &self.manual
    }

    /// Clears installed ranges and manual overrides, preserving the
    /// `foldlevel` and `foldenable` options.
    pub fn clear_ranges(&mut self) {
        let changed = !self.ranges.is_empty() || !self.manual.is_empty();
        if changed {
            self.ranges.clear();
            self.manual.clear();
            self.bump();
        }
    }

    /// Resets the fold state to the defaults of a freshly opened buffer:
    /// no ranges or manual overrides, `foldlevel = 99`, enabled.
    pub fn clear(&mut self) {
        let changed = !self.ranges.is_empty()
            || !self.manual.is_empty()
            || self.foldlevel != FOLD_LEVEL_ALL_OPEN
            || !self.enabled;
        if changed {
            self.ranges.clear();
            self.manual.clear();
            self.foldlevel = FOLD_LEVEL_ALL_OPEN;
            self.enabled = true;
            self.bump();
        }
    }

    fn key_closed(&self, key: FoldKey, level: u32) -> bool {
        self.enabled && self.stored_closed(key, level)
    }

    /// Stored closed state ignoring `foldenable`; used by opening actions
    /// that must record state even while folds are disabled.
    fn stored_closed(&self, key: FoldKey, level: u32) -> bool {
        self.manual
            .get(&key)
            .copied()
            .unwrap_or(i64::from(level) > i64::from(self.foldlevel))
    }

    fn subtree_keys(&self, outer: FoldKey) -> Vec<FoldKey> {
        self.ranges
            .iter()
            .filter(|fold| {
                fold.key.start_byte >= outer.start_byte && fold.key.end_byte <= outer.end_byte
            })
            .map(|fold| fold.key)
            .collect()
    }

    fn set_manual_entry(&mut self, key: FoldKey, closed: bool) -> bool {
        let previous = self.manual.insert(key, closed);
        previous != Some(closed)
    }

    fn clear_manual_entry(&mut self) -> bool {
        let changed = !self.manual.is_empty();
        self.manual.clear();
        changed
    }

    fn set_enabled_entry(&mut self, enabled: bool) -> bool {
        if self.enabled != enabled {
            self.enabled = enabled;
            true
        } else {
            false
        }
    }

    fn set_foldlevel_entry(&mut self, level: i32) -> bool {
        let level = level.clamp(0, FOLD_LEVEL_ALL_OPEN);
        if self.foldlevel != level {
            self.foldlevel = level;
            true
        } else {
            false
        }
    }

    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.rebuild_hidden();
    }

    fn rebuild_hidden(&mut self) {
        let mut intervals: Vec<Range<usize>> = Vec::new();
        if self.enabled {
            for fold in &self.ranges {
                if fold.end_row > fold.start_row && self.key_closed(fold.key, fold.level) {
                    let start = fold.start_row.saturating_add(1);
                    let end = fold.end_row.saturating_add(1);
                    if start < end {
                        intervals.push(start..end);
                    }
                }
            }
        }
        intervals.sort_by_key(|range| (range.start, range.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(intervals.len());
        for range in intervals {
            if let Some(last) = merged.last_mut() {
                if range.start <= last.end {
                    last.end = last.end.max(range.end);
                    continue;
                }
            }
            merged.push(range);
        }
        self.hidden = merged;
    }
}

fn map_start(p: usize, a: usize, b: usize, new_len: usize) -> usize {
    if p < a {
        p
    } else if p == a {
        if a == b {
            a.saturating_add(new_len)
        } else {
            a
        }
    } else if p < b {
        a
    } else if p == b {
        a.saturating_add(new_len)
    } else {
        p.saturating_sub(b - a).saturating_add(new_len)
    }
}

fn map_end(p: usize, a: usize, b: usize, new_len: usize) -> usize {
    if p < a {
        p
    } else if p == a {
        if a == b {
            a.saturating_add(new_len)
        } else {
            a
        }
    } else if p <= b {
        a.saturating_add(new_len)
    } else {
        p.saturating_sub(b - a).saturating_add(new_len)
    }
}

fn shift_row(row: usize, delta: isize) -> usize {
    if delta >= 0 {
        row.saturating_add(delta as usize)
    } else {
        row.saturating_sub(delta.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fr(start_byte: usize, end_byte: usize, start_row: usize, end_row: usize) -> FoldRange {
        FoldRange {
            start_byte,
            end_byte,
            start_row,
            end_row,
        }
    }

    fn nz(n: usize) -> Option<NonZeroUsize> {
        NonZeroUsize::new(n)
    }

    fn hr(start: usize, end: usize) -> Range<usize> {
        start..end
    }

    fn state_with(ranges: &[FoldRange]) -> FoldState {
        let mut state = FoldState::new();
        state.install(ranges);
        state
    }

    /// Outer (rows 0..=9), inner (2..=5), deeper (3..=4), disjoint
    /// (11..=13), with byte anchors nested/disjoint in the same order.
    fn nested_state() -> FoldState {
        state_with(&[
            fr(0, 100, 0, 9),
            fr(20, 50, 2, 5),
            fr(25, 40, 3, 4),
            fr(200, 250, 11, 13),
        ])
    }

    fn line_of_ascii(text: &str, byte: usize) -> usize {
        let byte = byte.min(text.len());
        text.as_bytes()[..byte]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    }

    fn make_fold(text: &str, start_byte: usize, end_byte: usize) -> FoldRange {
        fr(
            start_byte,
            end_byte,
            line_of_ascii(text, start_byte),
            line_of_ascii(text, end_byte),
        )
    }

    // ---- FoldAction spellings -------------------------------------

    #[test]
    fn fold_action_spellings_are_stable() {
        let cases = [
            (FoldAction::Close, "close"),
            (FoldAction::Open, "open"),
            (FoldAction::Toggle, "toggle"),
            (FoldAction::CloseRecursive, "close_recursive"),
            (FoldAction::OpenRecursive, "open_recursive"),
            (FoldAction::ToggleRecursive, "toggle_recursive"),
            (FoldAction::OpenAtCursor, "open_at_cursor"),
            (FoldAction::Update, "update"),
            (FoldAction::Reset, "reset"),
            (FoldAction::FoldMore, "fold_more"),
            (FoldAction::FoldLess, "fold_less"),
            (FoldAction::CloseAll, "close_all"),
            (FoldAction::OpenAll, "open_all"),
        ];
        for (action, spelling) in cases {
            assert_eq!(action.as_str(), spelling);
        }
    }

    // ---- Install normalization ------------------------------------

    #[test]
    fn install_drops_invalid_sorts_dedups_laminarizes_and_labels_levels() {
        let mut state = FoldState::new();
        state.install(&[
            fr(0, 100, 0, 10),
            fr(0, 100, 0, 10),    // exact duplicate
            fr(20, 120, 2, 12),   // crosses outer -> dropped
            fr(10, 80, 1, 8),     // nested
            fr(15, 50, 1, 5),     // nested deeper
            fr(100, 140, 10, 14), // disjoint, touches at boundary
            fr(5, 5, 1, 2),       // empty byte span -> dropped
            fr(8, 4, 1, 2),       // reversed byte span -> dropped
            fr(30, 40, 3, 3),     // single-line -> dropped
            fr(30, 40, 5, 4),     // reversed rows -> dropped
            fr(80, 90, 6, 9),     // sibling inside outer after inner
            fr(85, 90, 7, 9),     // nested inside that sibling
        ]);
        let keys: Vec<(usize, usize, usize, u32)> = state
            .ranges()
            .iter()
            .map(|f| (f.key.start_byte, f.key.end_byte, f.start_row, f.level))
            .collect();
        assert_eq!(
            keys,
            vec![
                (0, 100, 0, 1),
                (10, 80, 1, 2),
                (15, 50, 1, 3),
                (80, 90, 6, 2),
                (85, 90, 7, 3),
                (100, 140, 10, 1),
            ]
        );
        assert_eq!(state.max_level(), 3);
        assert_eq!(state.version(), 1);
    }

    #[test]
    fn install_caps_level_at_fold_level_all_open() {
        let mut state = FoldState::new();
        let mut ranges = Vec::new();
        for i in 0..110usize {
            ranges.push(fr(i, 1000 - i, i, 500 + i));
        }
        state.install(&ranges);
        assert_eq!(state.ranges().len(), 110);
        assert_eq!(state.ranges().last().unwrap().level, 99);
        assert_eq!(state.max_level(), 99);
        assert!(state.ranges().iter().all(|f| f.level <= 99));
    }

    #[test]
    fn install_reconciles_manual_by_exact_key_only() {
        let mut state = state_with(&[fr(0, 10, 0, 5), fr(20, 30, 7, 9)]);
        state.apply_action(FoldAction::Close, 0, None);
        state.apply_action(FoldAction::Close, 8, None);
        assert_eq!(state.manual().len(), 2);

        // Same outer key survives (keeping its closed state); changed
        // second key is dropped.
        let key_outer = FoldKey {
            start_byte: 0,
            end_byte: 10,
        };
        state.install(&[fr(0, 10, 0, 5), fr(21, 30, 7, 9)]);
        assert_eq!(state.manual().len(), 1);
        assert_eq!(state.manual().get(&key_outer), Some(&true));
        assert!(state.is_closed_header(0).is_some());

        // Dropping the outer range drops its override too.
        state.install(&[fr(21, 30, 7, 9)]);
        assert!(state.manual().is_empty());
        assert!(state.is_closed_header(0).is_none());
    }

    #[test]
    fn install_identical_ranges_do_not_bump_version() {
        let mut state = state_with(&[fr(0, 10, 0, 5)]);
        let version = state.version();
        state.install(&[fr(0, 10, 0, 5)]);
        assert_eq!(state.version(), version);
    }

    // ---- Hidden lines / enclosing --------------------------------

    #[test]
    fn hidden_lines_are_outermost_disjoint_sorted_and_disabled_empty() {
        let mut state = nested_state();
        assert!(state.hidden_lines().is_empty());

        state.apply_action(FoldAction::Close, 3, None); // inner/deeper
        state.apply_action(FoldAction::Close, 4, None); // next open outward
        state.apply_action(FoldAction::Close, 12, None); // disjoint fold
        let hidden = state.hidden_lines();
        assert_eq!(hidden, &[hr(3, 6), hr(12, 14)]);

        // Close the outer fold too: its hidden span absorbs nested folds.
        state.apply_action(FoldAction::Close, 0, nz(5));
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);

        state.set_enabled(false);
        assert!(state.hidden_lines().is_empty());
        assert_eq!(state.version(), 6);

        state.set_enabled(true);
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);
    }

    #[test]
    fn enclosing_includes_header_and_is_outermost_first() {
        let state = nested_state();
        let keys: Vec<(usize, usize)> = state
            .enclosing(3)
            .map(|f| (f.key.start_byte, f.key.end_byte))
            .collect();
        assert_eq!(keys, vec![(0, 100), (20, 50), (25, 40)]);
        let header: Vec<(usize, usize)> = state
            .enclosing(2)
            .map(|f| (f.key.start_byte, f.key.end_byte))
            .collect();
        assert_eq!(header, vec![(0, 100), (20, 50)]);
        assert_eq!(state.enclosing(10).count(), 0);
        assert_eq!(state.enclosing(11).count(), 1);
    }

    #[test]
    fn is_closed_header_returns_closed_header_fold() {
        let mut state = nested_state();
        assert!(state.is_closed_header(0).is_none());
        state.apply_action(FoldAction::Close, 0, None);
        let fold = state.is_closed_header(0).unwrap();
        assert_eq!(fold.key.start_byte, 0);
        assert!(state.is_closed_header(3).is_none());
    }

    // ---- apply_action: close/open/toggle -------------------------

    #[test]
    fn close_closes_innermost_open_fold_then_outward_with_count() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, None);
        assert_eq!(state.manual().len(), 1);
        assert_eq!(state.hidden_lines(), &[hr(4, 5)]);
        let innermost = state.enclosing(3).last().unwrap().key;
        assert_eq!(state.manual().get(&innermost), Some(&true));

        // count 2 closes the innermost open and the next open outward.
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, nz(2));
        assert_eq!(state.manual().len(), 2);
        // inner (2..=5) is closed, hiding 3..=5.
        assert_eq!(state.hidden_lines(), &[hr(3, 6)]);

        // Count larger than depth closes every open enclosing fold.
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, nz(99));
        assert_eq!(state.manual().len(), 3);
        assert_eq!(state.hidden_lines(), &[hr(1, 10)]);
    }

    #[test]
    fn close_on_header_line_counts_as_enclosing() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 2, None);
        assert_eq!(state.hidden_lines(), &[hr(3, 6)]);
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 0, None);
        assert_eq!(state.hidden_lines(), &[hr(1, 10)]);
    }

    #[test]
    fn open_opens_outermost_closed_then_inward_with_count() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, nz(3));
        assert_eq!(state.hidden_lines(), &[hr(1, 10)]);

        // Opening outermost leaves still-closed inner folds hidden.
        state.apply_action(FoldAction::Open, 3, None);
        assert_eq!(state.hidden_lines(), &[hr(3, 6)]);
        assert_eq!(
            state.manual().get(&FoldKey {
                start_byte: 0,
                end_byte: 100
            }),
            Some(&false)
        );

        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, nz(3));
        state.apply_action(FoldAction::Open, 3, nz(2));
        assert_eq!(state.manual().len(), 3);
        // Outer and inner opened; deepest still closed.
        assert_eq!(state.hidden_lines(), &[hr(4, 5)]);
    }

    #[test]
    fn cursor_in_no_fold_is_a_noop() {
        let mut state = nested_state();
        let version = state.version();
        for action in [
            FoldAction::Close,
            FoldAction::Open,
            FoldAction::Toggle,
            FoldAction::CloseRecursive,
            FoldAction::OpenRecursive,
            FoldAction::ToggleRecursive,
            FoldAction::OpenAtCursor,
        ] {
            state.apply_action(action, 10, nz(2));
            assert_eq!(state.version(), version, "{action:?} must be a no-op");
            assert!(state.manual().is_empty());
        }
    }

    #[test]
    fn toggle_decision_is_made_once_and_two_za_toggles_two_folds() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Toggle, 3, nz(2));
        assert_eq!(state.manual().len(), 2);
        assert_eq!(state.hidden_lines(), &[hr(3, 6)]);

        // Second 2za sees the innermost fold closed once and opens two.
        state.apply_action(FoldAction::Toggle, 3, nz(2));
        assert_eq!(state.manual().len(), 2);
        assert!(state.hidden_lines().is_empty());
        let keys: Vec<bool> = state.manual().values().copied().collect();
        assert_eq!(keys, vec![false, false]);
    }

    #[test]
    fn toggle_opens_only_when_innermost_is_closed_else_closes() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Toggle, 3, None);
        let deepest = FoldKey {
            start_byte: 25,
            end_byte: 40,
        };
        assert_eq!(state.manual().get(&deepest), Some(&true));
        assert_eq!(state.hidden_lines(), &[hr(4, 5)]);

        state.apply_action(FoldAction::Toggle, 3, None);
        assert_eq!(state.manual().get(&deepest), Some(&false));
        assert!(state.hidden_lines().is_empty());
    }

    // ---- apply_action: recursive ---------------------------------

    #[test]
    fn close_recursive_closes_all_enclosing_and_nested_inside_outermost() {
        let mut state = nested_state();
        // Line 0 is the outer header: only outer encloses it, but zC
        // also closes nested folds inside the outer target.
        state.apply_action(FoldAction::CloseRecursive, 0, nz(1));
        let closed: Vec<FoldKey> = state
            .manual()
            .iter()
            .filter(|(_, &closed)| closed)
            .map(|(&key, _)| key)
            .collect();
        assert_eq!(
            closed,
            vec![
                FoldKey {
                    start_byte: 0,
                    end_byte: 100
                },
                FoldKey {
                    start_byte: 20,
                    end_byte: 50
                },
                FoldKey {
                    start_byte: 25,
                    end_byte: 40
                },
            ]
        );
        assert_eq!(state.hidden_lines(), &[hr(1, 10)]);
        // Disjoint fold is untouched.
        assert_eq!(
            state.manual().get(&FoldKey {
                start_byte: 200,
                end_byte: 250
            }),
            None
        );
    }

    #[test]
    fn open_recursive_opens_enclosing_and_nested_and_ignores_count() {
        let mut state = nested_state();
        state.apply_action(FoldAction::CloseRecursive, 0, None);
        state.apply_action(FoldAction::Close, 12, None);
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);

        state.apply_action(FoldAction::OpenRecursive, 3, nz(1));
        // Disjoint fold remains closed.
        assert_eq!(state.hidden_lines(), &[hr(12, 14)]);
        let outer = FoldKey {
            start_byte: 0,
            end_byte: 100,
        };
        assert_eq!(state.manual().get(&outer), Some(&false));
    }

    #[test]
    fn toggle_recursive_toggles_outermost_and_applies_to_nested() {
        let mut state = nested_state();
        state.apply_action(FoldAction::ToggleRecursive, 3, nz(2));
        assert_eq!(state.hidden_lines(), &[hr(1, 10)]);
        let values: Vec<bool> = state.manual().values().copied().collect();
        assert_eq!(values, vec![true, true, true]);

        state.apply_action(FoldAction::ToggleRecursive, 3, None);
        assert!(state.hidden_lines().is_empty());
        let values: Vec<bool> = state.manual().values().copied().collect();
        assert_eq!(values, vec![false, false, false]);
    }

    // ---- apply_action: foldlevel and update/reset ----------------

    #[test]
    fn zm_zr_adjust_count_clamp_and_clear_manual() {
        let mut state = nested_state();
        state.set_foldlevel(50);
        state.apply_action(FoldAction::Close, 3, None);
        assert_eq!(state.manual().len(), 1);

        state.apply_action(FoldAction::FoldMore, 0, None);
        assert_eq!(state.foldlevel(), 49);
        assert!(state.manual().is_empty());
        state.apply_action(FoldAction::FoldMore, 0, nz(10));
        assert_eq!(state.foldlevel(), 39);
        state.apply_action(FoldAction::FoldMore, 0, nz(100));
        assert_eq!(state.foldlevel(), 0);

        state.apply_action(FoldAction::FoldLess, 0, None);
        assert_eq!(state.foldlevel(), 1);
        state.apply_action(FoldAction::FoldLess, 0, nz(5));
        assert_eq!(state.foldlevel(), 6);
        state.apply_action(FoldAction::FoldLess, 0, nz(1000));
        assert_eq!(state.foldlevel(), FOLD_LEVEL_ALL_OPEN);

        // Clamping at 0 and 99 does not bump when unchanged.
        let version = state.version();
        state.apply_action(FoldAction::FoldLess, 0, None);
        assert_eq!(state.foldlevel(), 99);
        assert_eq!(state.version(), version);
    }

    #[test]
    fn z_m_z_r_set_foldlevel_and_ignore_count() {
        let mut state = nested_state();
        state.set_foldlevel(42);
        state.apply_action(FoldAction::Close, 12, None);
        state.apply_action(FoldAction::CloseAll, 0, nz(7));
        assert_eq!(state.foldlevel(), 0);
        assert!(state.manual().is_empty());
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);

        state.apply_action(FoldAction::OpenAll, 0, nz(7));
        assert_eq!(state.foldlevel(), FOLD_LEVEL_ALL_OPEN);
        assert!(state.manual().is_empty());
        assert!(state.hidden_lines().is_empty());
    }

    #[test]
    fn update_clears_manual_enables_and_reveals_cursor_line() {
        let mut state = nested_state();
        state.set_foldlevel(0);
        state.apply_action(FoldAction::Close, 12, None);
        // Make one enclosing fold manually open: zx clears it then
        // re-closes by level before revealing.
        let outer = FoldKey {
            start_byte: 0,
            end_byte: 100,
        };
        state.manual.insert(outer, false);

        state.apply_action(FoldAction::Update, 3, nz(9));
        assert_eq!(state.foldlevel(), 0);
        assert!(state.enabled());
        // Enclosing outer + inner opened manually; deepest and disjoint
        // remain closed by level.
        assert_eq!(state.manual().get(&outer), Some(&false));
        let inner = FoldKey {
            start_byte: 20,
            end_byte: 50,
        };
        assert_eq!(state.manual().get(&inner), Some(&false));
        assert!(state.hidden_lines().contains(&(12..14)));
        assert!(!state.hidden_lines().contains(&(1..10)));
    }

    #[test]
    fn reset_clears_manual_and_enables_without_reveal() {
        let mut state = nested_state();
        state.set_foldlevel(0);
        let outer = FoldKey {
            start_byte: 0,
            end_byte: 100,
        };
        state.manual.insert(outer, false);
        state.apply_action(FoldAction::Reset, 3, nz(9));
        assert!(state.enabled());
        assert!(state.manual().is_empty());
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);
    }

    #[test]
    fn open_at_cursor_reveals_all_enclosing_closed_folds_and_ignores_count() {
        let mut state = nested_state();
        state.set_foldlevel(0);
        state.apply_action(FoldAction::OpenAtCursor, 3, nz(1));
        // Every closed enclosing fold opens (outer, inner, deepest);
        // only the disjoint fold remains level-closed.
        assert_eq!(state.manual().len(), 3);
        assert_eq!(state.hidden_lines(), &[hr(12, 14)]);
        assert!(state.enabled());
    }

    #[test]
    fn reveal_line_opens_only_closed_enclosing_folds() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, nz(3));
        state.reveal_line(3);
        assert!(state.hidden_lines().is_empty());
        // Revealing a line in no fold is a no-op.
        let version = state.version();
        state.reveal_line(10);
        assert_eq!(state.version(), version);
    }

    // ---- foldenable semantics ------------------------------------

    #[test]
    fn disabled_hides_nothing_and_actions_follow_enable_rules() {
        // Closing actions re-enable.
        for (action, line) in [
            (FoldAction::Close, 3),
            (FoldAction::CloseRecursive, 3),
            (FoldAction::Toggle, 3),
            (FoldAction::ToggleRecursive, 3),
            (FoldAction::FoldMore, 0),
            (FoldAction::CloseAll, 0),
            (FoldAction::Update, 3),
            (FoldAction::Reset, 0),
        ] {
            let mut state = nested_state();
            state.set_enabled(false);
            assert!(state.hidden_lines().is_empty());
            state.apply_action(action, line, None);
            assert!(state.enabled(), "{action:?} must re-enable foldenable");
        }

        // Opening actions leave enabled unchanged.
        for (action, line) in [
            (FoldAction::Open, 3),
            (FoldAction::OpenRecursive, 3),
            (FoldAction::OpenAtCursor, 3),
            (FoldAction::FoldLess, 0),
            (FoldAction::OpenAll, 0),
        ] {
            let mut state = nested_state();
            state.set_enabled(false);
            state.apply_action(action, line, None);
            assert!(!state.enabled(), "{action:?} must not change foldenable");
            assert!(state.hidden_lines().is_empty());
        }
    }

    #[test]
    fn manual_state_is_retained_while_disabled_and_applies_on_reenable() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, None);
        assert_eq!(state.hidden_lines(), &[hr(4, 5)]);
        state.set_enabled(false);
        assert!(state.hidden_lines().is_empty());

        // zX records clear while disabled; re-enabling restores level
        // default (all open at foldlevel 99).
        state.apply_action(FoldAction::Reset, 3, None);
        assert!(state.manual().is_empty());
        state.set_enabled(true);
        assert!(state.hidden_lines().is_empty());

        // zO records manual open while disabled even though visibility
        // was already open; re-enable does not resurrect closed state.
        let mut state = nested_state();
        state.set_foldlevel(0);
        state.set_enabled(false);
        state.apply_action(FoldAction::OpenRecursive, 3, None);
        assert!(state.manual().values().all(|&closed| !closed));
        state.set_enabled(true);
        // The whole outer subtree opened; only the disjoint fold stays
        // closed by level.
        assert_eq!(state.hidden_lines(), &[hr(12, 14)]);

        // zo records manual open while disabled for stored level-closed
        // folds; re-enabling keeps them open.
        let mut state = nested_state();
        state.set_foldlevel(0);
        state.set_enabled(false);
        state.apply_action(FoldAction::Open, 3, None);
        let outer = FoldKey {
            start_byte: 0,
            end_byte: 100,
        };
        assert_eq!(state.manual().get(&outer), Some(&false));
        assert!(!state.enabled());
        state.set_enabled(true);
        // Outer opened; nested + disjoint folds remain level-closed.
        assert_eq!(state.hidden_lines(), &[hr(3, 6), hr(12, 14)]);

        // zo records manual open while disabled for a manually closed fold.
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, None);
        state.set_enabled(false);
        state.apply_action(FoldAction::Open, 3, None);
        assert!(!state.enabled());
        state.set_enabled(true);
        assert!(state.hidden_lines().is_empty());

        // zc while disabled closes and enables.
        let mut state = nested_state();
        state.set_enabled(false);
        state.apply_action(FoldAction::Close, 3, None);
        assert!(state.enabled());
        assert_eq!(state.hidden_lines(), &[hr(4, 5)]);
    }

    #[test]
    fn no_ranges_visibility_is_noop_but_global_state_records() {
        let mut state = FoldState::new();
        state.apply_action(FoldAction::Close, 0, None);
        state.apply_action(FoldAction::Open, 0, None);
        state.apply_action(FoldAction::Toggle, 0, None);
        state.apply_action(FoldAction::CloseRecursive, 0, None);
        state.apply_action(FoldAction::OpenRecursive, 0, None);
        state.apply_action(FoldAction::ToggleRecursive, 0, None);
        state.apply_action(FoldAction::OpenAtCursor, 0, None);
        assert!(state.hidden_lines().is_empty());
        assert!(state.manual().is_empty());
        assert_eq!(state.version(), 0);

        state.apply_action(FoldAction::FoldMore, 0, None);
        assert_eq!(state.foldlevel(), 98);
        state.apply_action(FoldAction::FoldLess, 0, None);
        assert_eq!(state.foldlevel(), 99);
        state.apply_action(FoldAction::CloseAll, 0, None);
        assert_eq!(state.foldlevel(), 0);
        state.apply_action(FoldAction::OpenAll, 0, None);
        assert_eq!(state.foldlevel(), 99);
        state.apply_action(FoldAction::Reset, 0, None);
        assert!(state.hidden_lines().is_empty());
    }

    // ---- adopt / accessors ---------------------------------------

    #[test]
    fn adopt_fold_closed_state_intersects_manual_and_clamps_level() {
        let mut state = nested_state();
        let outer = FoldKey {
            start_byte: 0,
            end_byte: 100,
        };
        let stale = FoldKey {
            start_byte: 7,
            end_byte: 8,
        };
        let mut incoming = BTreeMap::new();
        incoming.insert(outer, true);
        incoming.insert(stale, true);
        state.adopt_fold_closed_state(incoming, 500, false);
        assert_eq!(state.manual().len(), 1);
        assert_eq!(state.manual().get(&outer), Some(&true));
        assert_eq!(state.foldlevel(), FOLD_LEVEL_ALL_OPEN);
        assert!(!state.enabled());
        assert!(state.hidden_lines().is_empty());

        state.adopt_fold_closed_state(BTreeMap::new(), -3, true);
        assert!(state.manual().is_empty());
        assert_eq!(state.foldlevel(), 0);
        assert!(state.enabled());
        assert_eq!(state.hidden_lines(), &[hr(1, 10), hr(12, 14)]);
    }

    #[test]
    fn set_foldlevel_clear_manual_and_clear_behavior() {
        let mut state = nested_state();
        state.apply_action(FoldAction::Close, 3, None);
        state.set_foldlevel(1);
        assert_eq!(state.foldlevel(), 1);
        assert!(!state.manual().is_empty());

        state.set_foldlevel_clear_manual(-10);
        assert_eq!(state.foldlevel(), 0);
        assert!(state.manual().is_empty());

        let mut state = nested_state();
        state.set_foldlevel(5);
        state.set_enabled(false);
        state.clear_ranges();
        assert!(state.ranges().is_empty());
        assert!(state.manual().is_empty());
        assert_eq!(state.foldlevel(), 5);
        assert!(!state.enabled());

        state.clear();
        assert!(state.ranges().is_empty());
        assert!(state.manual().is_empty());
        assert_eq!(state.foldlevel(), FOLD_LEVEL_ALL_OPEN);
        assert!(state.enabled());
    }

    #[test]
    fn version_bumps_on_effective_changes_only() {
        let mut state = FoldState::new();
        assert_eq!(state.version(), 0);
        state.set_foldlevel(99);
        state.set_enabled(true);
        assert_eq!(state.version(), 0);
        state.set_foldlevel(50);
        assert_eq!(state.version(), 1);
        state.set_enabled(false);
        assert_eq!(state.version(), 2);
        state.set_enabled(false);
        assert_eq!(state.version(), 2);
        state.install(&[]);
        assert_eq!(state.version(), 2);
    }

    // ---- remap_edit affinity table -------------------------------

    #[test]
    fn remap_pure_insertion_start_end_and_interior() {
        let text = "aa\nbb\ncc\ndd\n";
        let a = 3; // start of "bb"
        let inserted = "X\n"; // two bytes, one line
        let new_text = format!("{}X\n{}", &text[..a], &text[a..]);
        let line_delta = 1isize;

        // Fold starting at insertion point moves start and end after
        // the inserted text (typed text precedes the fold start).
        let mut state = state_with(&[make_fold(text, 3, 8)]); // "bb\ncc"
        state.remap_edit(a..a, inserted.len(), line_delta, &|b| {
            line_of_ascii(&new_text, b)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, a + inserted.len());
        assert_eq!(fold.key.end_byte, 8 + inserted.len());
        assert_eq!(fold.start_row, 2);
        assert_eq!(fold.end_row, 3);

        // Fold ending at insertion point includes the typed text.
        let mut state = state_with(&[make_fold(text, 0, 3)]); // "aa\n"
        state.remap_edit(a..a, inserted.len(), line_delta, &|b| {
            line_of_ascii(&new_text, b)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, 0);
        assert_eq!(fold.key.end_byte, a + inserted.len());
        assert_eq!(fold.start_row, 0);
        assert_eq!(fold.end_row, 2);

        // Fold strictly before is unchanged.
        let mut state = state_with(&[fr(0, 2, 0, 1)]);
        state.remap_edit(a..a, inserted.len(), line_delta, &|b| {
            line_of_ascii(&new_text, b)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, 0);
        assert_eq!(fold.key.end_byte, 2);
        assert_eq!(fold.start_row, 0);
        assert_eq!(fold.end_row, 1);

        // Fold strictly after shifts both bytes and rows.
        let mut state = state_with(&[make_fold(text, 6, 11)]);
        state.remap_edit(a..a, inserted.len(), line_delta, &|b| {
            line_of_ascii(&new_text, b)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, 6 + inserted.len());
        assert_eq!(fold.key.end_byte, 11 + inserted.len());
        assert_eq!(fold.start_row, 3);
        assert_eq!(fold.end_row, 4);
    }

    #[test]
    fn remap_replacement_boundaries_and_interior_affinity() {
        let text = "aaaa\nbbbb\ncccc\ndddd\n";
        let a = 5; // start of line 2 ("bbbb")
        let b = 9; // end of "bbbb" content (before newline)
        let inserted = "ZZ";
        let new_text = format!("{}{}{}", &text[..a], inserted, &text[b..]);
        let line_delta = 0isize; // newline count unchanged for this replacement

        // start == a < b: replacement joins the fold (start stays a).
        let mut state = state_with(&[make_fold(text, a, 14)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, a);
        assert_eq!(fold.key.end_byte, 14 - (b - a) + inserted.len());

        // end == a < b: edit starts at fold end, outside it.
        let mut state = state_with(&[make_fold(text, 0, a)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        assert_eq!(state.ranges()[0].key.end_byte, a);

        // start == b > a: shifts to a + n.
        let mut state = state_with(&[make_fold(text, b, 14)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        assert_eq!(state.ranges()[0].key.start_byte, a + inserted.len());

        // end == b > a: maps to a + n.
        let mut state = state_with(&[make_fold(text, 0, b)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        assert_eq!(state.ranges()[0].key.end_byte, a + inserted.len());

        // Endpoints strictly inside (a < p < b): start -> a,
        // end -> a + n.
        let mut state = state_with(&[fr(6, 8, 1, 2)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, a);
        assert_eq!(fold.key.end_byte, a + inserted.len());
        assert_eq!(fold.start_row, 1);
        assert_eq!(fold.end_row, 1);

        // Straddling fold [start < a, end > b] keeps start and shifts end.
        let mut state = state_with(&[make_fold(text, 0, 14)]);
        state.remap_edit(a..b, inserted.len(), line_delta, &|byte| {
            line_of_ascii(&new_text, byte)
        });
        let fold = state.ranges()[0];
        assert_eq!(fold.key.start_byte, 0);
        assert_eq!(fold.key.end_byte, 14 - (b - a) + inserted.len());
    }

    #[test]
    fn remap_delete_whole_fold_collapses_to_empty_key_and_reconciles_away() {
        let text = "aaaa\nbbbb\ncccc\ndddd\n";
        let a = 5;
        let b = 14; // after "cccc", before newline
        let new_text = format!("{}{}", &text[..a], &text[b..]);
        let line_delta = -1; // removed "bbbb\ncccc" (one newline)

        let mut state = state_with(&[make_fold(text, a, b)]);
        state.apply_action(FoldAction::Close, 1, None);
        // Delete the fold's whole byte span [a, b).
        state.remap_edit(a..b, 0, line_delta, &|byte| line_of_ascii(&new_text, byte));
        let deleted = state.ranges()[0];
        assert_eq!(deleted.key.start_byte, a);
        assert_eq!(deleted.key.end_byte, a);
        assert_eq!(deleted.start_row, 1);
        assert_eq!(deleted.end_row, 1);
        assert!(state.hidden_lines().is_empty());
        assert_eq!(state.manual().len(), 1);

        // Next reconcile drops both the empty range and its manual key.
        state.install(&[]);
        assert!(state.ranges().is_empty());
        assert!(state.manual().is_empty());
        assert!(state.hidden_lines().is_empty());
    }

    #[test]
    fn remap_shifts_rows_for_folds_after_and_recomputes_intersecting() {
        let text = "l0\nl1\nl2\nl3\nl4\n";
        let a = 3; // start of "l1"
        let b = 5; // end of "l1" content (before newline)
        let new_text = format!("{}l1a\nl1b{}", &text[..a], &text[b..]);
        // Replacing "l1" with "l1a\nl1b" adds one line.
        let line_delta = 1isize;

        let mut state = state_with(&[
            make_fold(text, 0, b),      // rows 0..=1, ends at hunk end
            make_fold(text, b + 1, 12), // rows 2..=4, after hunk
        ]);
        state.remap_edit(a..b, 8, line_delta, &|byte| line_of_ascii(&new_text, byte));
        let folds = state.ranges();
        assert_eq!(folds.len(), 2);
        // Intersecting fold recomputed from remapped keys.
        assert_eq!(folds[0].key.start_byte, 0);
        assert_eq!(folds[0].key.end_byte, a + 8);
        assert_eq!(folds[0].start_row, 0);
        assert_eq!(folds[0].end_row, line_of_ascii(&new_text, a + 8));
        // After fold shifted by line_delta and bytes by delta.
        let byte_delta = 8isize - (b as isize - a as isize);
        assert_eq!(folds[1].key.start_byte, (b + 1) + byte_delta as usize);
        assert_eq!(folds[1].key.end_byte, 12 + byte_delta as usize);
        assert_eq!(folds[1].start_row, 3);
        assert_eq!(folds[1].end_row, 5);
    }

    #[test]
    fn remap_maps_manual_keys_with_same_affinity() {
        let mut state = state_with(&[fr(5, 15, 1, 3)]);
        state.apply_action(FoldAction::Close, 2, None);
        let old_key = *state.manual().keys().next().unwrap();
        assert_eq!(
            old_key,
            FoldKey {
                start_byte: 5,
                end_byte: 15
            }
        );

        // Insert 2 bytes at fold start: both endpoints shift by 2.
        state.remap_edit(5..5, 2, 0, &|byte| byte / 5);
        let new_key = *state.manual().keys().next().unwrap();
        assert_eq!(
            new_key,
            FoldKey {
                start_byte: 7,
                end_byte: 17
            }
        );
        assert_eq!(state.manual().get(&new_key), Some(&true));
        assert_eq!(state.ranges()[0].key, new_key);
    }

    // ---- Property tests ------------------------------------------

    mod proptest_model {
        use super::*;
        use tear_pbt::prelude::*;

        type RawRanges = Vec<(usize, usize, usize, usize)>;
        type ActionCases = Vec<(FoldAction, usize, usize)>;

        fn gen_text() -> Gen<String> {
            let line = gens::string_of(gens::char_range('a'..='z'), 1..=8);
            gens::vec(line, 1..7).map(|lines| format!("{}\n", lines.join("\n")))
        }

        fn gen_range() -> Gen<(usize, usize, usize, usize)> {
            gens::tuple((
                gens::usize_range(0..=499),
                gens::usize_range(0..=499),
                gens::usize_range(0..=49),
                gens::usize_range(0..=59),
            ))
        }

        fn gen_action() -> Gen<FoldAction> {
            gens::constant_from(vec![
                FoldAction::Close,
                FoldAction::Open,
                FoldAction::Toggle,
                FoldAction::CloseRecursive,
                FoldAction::OpenRecursive,
                FoldAction::ToggleRecursive,
                FoldAction::OpenAtCursor,
                FoldAction::Update,
                FoldAction::Reset,
                FoldAction::FoldMore,
                FoldAction::FoldLess,
                FoldAction::CloseAll,
                FoldAction::OpenAll,
            ])
        }

        fn assert_install_invariants(state: &FoldState) {
            let ranges = state.ranges();
            // Valid spans and sorted (start asc, end desc).
            for fold in ranges {
                assert!(fold.key.start_byte < fold.key.end_byte);
                assert!(fold.end_row > fold.start_row);
                assert!((1..=FOLD_LEVEL_ALL_OPEN as u32).contains(&fold.level));
            }
            for pair in ranges.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                assert!(
                    (a.key.start_byte, std::cmp::Reverse(a.key.end_byte))
                        <= (b.key.start_byte, std::cmp::Reverse(b.key.end_byte))
                );
                assert_ne!(a.key, b.key, "no duplicate keys");
            }
            // Laminar: every pair is disjoint or nested.
            for i in 0..ranges.len() {
                for j in (i + 1)..ranges.len() {
                    let a = ranges[i].key;
                    let b = ranges[j].key;
                    let disjoint = a.end_byte <= b.start_byte || b.end_byte <= a.start_byte;
                    let a_contains_b = a.start_byte <= b.start_byte && b.end_byte <= a.end_byte;
                    let b_contains_a = b.start_byte <= a.start_byte && a.end_byte <= b.end_byte;
                    assert!(disjoint || a_contains_b || b_contains_a);
                }
            }
            // Levels equal capped stack depth.
            let mut stack: Vec<usize> = Vec::new();
            for fold in ranges {
                while stack.last().is_some_and(|&end| fold.key.start_byte >= end) {
                    stack.pop();
                }
                if let Some(&end) = stack.last() {
                    assert!(fold.key.end_byte <= end);
                }
                let expected = (stack.len() + 1).min(FOLD_LEVEL_ALL_OPEN as usize) as u32;
                assert_eq!(fold.level, expected);
                stack.push(fold.key.end_byte);
            }
            // Hidden ranges are sorted, disjoint and non-empty.
            let hidden = state.hidden_lines();
            for range in hidden {
                assert!(range.start < range.end);
            }
            for pair in hidden.windows(2) {
                assert!(pair[0].end <= pair[1].start);
            }
        }

        #[test]
        fn install_always_yields_laminar_sorted_leveled_folds() {
            property(
                gens::tuple((
                    gens::vec(gen_range(), 0..40),
                    gens::usize_range(0..=59),
                    gens::usize_range(0..=4),
                )),
                |_cx, (raw, close_line, count): (RawRanges, usize, usize)| {
                    let ranges: Vec<FoldRange> = raw
                        .into_iter()
                        .map(|(s, e, sr, er)| fr(s, e, sr, er))
                        .collect();
                    let mut state = FoldState::new();
                    state.install(&ranges);
                    assert_install_invariants(&state);

                    // Close everything at foldlevel 0 / enabled true and
                    // check hidden lines stay sorted and disjoint.
                    state.set_foldlevel(0);
                    state.set_enabled(true);
                    assert_install_invariants(&state);

                    // Closing/revealing arbitrary lines preserves invariants.
                    state.apply_action(FoldAction::Close, close_line, NonZeroUsize::new(count));
                    assert_install_invariants(&state);
                    state.apply_action(FoldAction::OpenAtCursor, close_line, None);
                    assert_install_invariants(&state);
                    state.set_enabled(false);
                    assert!(state.hidden_lines().is_empty());
                    state.set_enabled(true);
                    assert_install_invariants(&state);
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn arbitrary_actions_keep_hidden_disjoint_and_deterministic() {
            property(
                gens::tuple((
                    gens::vec(gen_range(), 0..20),
                    gens::vec(
                        gens::tuple((
                            gen_action(),
                            gens::usize_range(0..=49),
                            gens::usize_range(0..=3),
                        )),
                        0..30,
                    ),
                )),
                |_cx, (raw, actions): (RawRanges, ActionCases)| {
                    let ranges: Vec<FoldRange> = raw
                        .into_iter()
                        .map(|(s, e, sr, er)| fr(s, e, sr, er))
                        .collect();
                    let mut state = FoldState::new();
                    state.install(&ranges);
                    for (action, line, count) in actions {
                        state.apply_action(action, line, NonZeroUsize::new(count));
                        let hidden = state.hidden_lines();
                        for range in hidden {
                            assert!(range.start < range.end);
                        }
                        for pair in hidden.windows(2) {
                            assert!(pair[0].end <= pair[1].start);
                        }
                        if !state.enabled() {
                            assert!(hidden.is_empty());
                        }
                    }
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn remap_matches_independent_model_on_ascii() {
            let inserted_gen = gens::string_of(
                gens::constant_from(vec![
                    'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p',
                    'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', '\n',
                ]),
                0..=6,
            );
            property(
                gens::tuple((
                    gen_text(),
                    gens::usize_range(0..=79),
                    gens::usize_range(0..=79),
                    inserted_gen,
                    gens::vec(
                        gens::tuple((gens::usize_range(0..=79), gens::usize_range(0..=79))),
                        0..8,
                    ),
                    gens::bool(),
                )),
                |_cx,
                 (text, edit_start, edit_end, inserted, raw_folds, manual_bit): (
                    String,
                    usize,
                    usize,
                    String,
                    Vec<(usize, usize)>,
                    bool,
                )| {
                    let a = edit_start.min(text.len());
                    let b = edit_end.min(text.len());
                    let (a, b) = (a.min(b), a.max(b));
                    let new_text = format!("{}{}{}", &text[..a], inserted, &text[b..]);
                    let removed_newlines = text[a..b].bytes().filter(|&c| c == b'\n').count();
                    let inserted_newlines = inserted.bytes().filter(|&c| c == b'\n').count();
                    let line_delta = inserted_newlines as isize - removed_newlines as isize;

                    let old_line = |byte: usize| line_of_ascii(&text, byte);
                    let new_line = |byte: usize| line_of_ascii(&new_text, byte);
                    let ranges: Vec<FoldRange> = raw_folds
                        .into_iter()
                        .filter_map(|(s, e)| {
                            let s = s.min(text.len());
                            let e = e.min(text.len());
                            if s >= e {
                                return None;
                            }
                            let fold = fr(s, e, old_line(s), old_line(e));
                            (fold.end_row > fold.start_row).then_some(fold)
                        })
                        .collect();
                    let mut state = FoldState::new();
                    state.install(&ranges);
                    if let Some(fold) = state.ranges().first().copied() {
                        if manual_bit {
                            state.apply_action(FoldAction::Close, fold.start_row, None);
                        } else {
                            state.apply_action(FoldAction::Open, fold.start_row, None);
                        }
                    }

                    let old_ranges = state.ranges().to_vec();
                    let old_manual = state.manual().clone();
                    state.remap_edit(a..b, inserted.len(), line_delta, &new_line);

                    // Independent reference: endpoint affinity table plus
                    // post-edit line lookup for rows.
                    let ref_start = |p: usize| -> usize {
                        if p < a {
                            p
                        } else if p == a {
                            if a == b {
                                a + inserted.len()
                            } else {
                                a
                            }
                        } else if p < b {
                            a
                        } else if p == b {
                            a + inserted.len()
                        } else {
                            p - (b - a) + inserted.len()
                        }
                    };
                    let ref_end = |p: usize| -> usize {
                        if p < a {
                            p
                        } else if p == a {
                            if a == b {
                                a + inserted.len()
                            } else {
                                a
                            }
                        } else if p <= b {
                            a + inserted.len()
                        } else {
                            p - (b - a) + inserted.len()
                        }
                    };

                    let expected_ranges: Vec<InstalledFold> = old_ranges
                        .iter()
                        .map(|fold| {
                            let start_byte = ref_start(fold.key.start_byte);
                            let end_byte = ref_end(fold.key.end_byte);
                            InstalledFold {
                                key: FoldKey {
                                    start_byte,
                                    end_byte,
                                },
                                start_row: new_line(start_byte),
                                end_row: new_line(end_byte),
                                level: fold.level,
                            }
                        })
                        .collect();
                    assert_eq!(state.ranges(), expected_ranges.as_slice());

                    let mut expected_manual = BTreeMap::new();
                    for (&key, &closed) in &old_manual {
                        expected_manual.insert(
                            FoldKey {
                                start_byte: ref_start(key.start_byte),
                                end_byte: ref_end(key.end_byte),
                            },
                            closed,
                        );
                    }
                    assert_eq!(state.manual(), &expected_manual);

                    // Hidden lines remain sorted and disjoint.
                    let hidden = state.hidden_lines();
                    for range in hidden {
                        assert!(range.start < range.end);
                    }
                    for pair in hidden.windows(2) {
                        assert!(pair[0].end <= pair[1].start);
                    }
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }
    }
}
