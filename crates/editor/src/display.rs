//! Display-row mapping and additive frame metadata (issue #741, slice 3).
//!
//! The composed display-row space is logical lines filtered through fold
//! visibility and then expanded by [`WrapMap`] segments when soft wrap is
//! on (`docs/vim-folds.md` §1/§6). With no closed folds it is bit-identical
//! to the old row spaces: logical lines unwrapped, `WrapMap` rows wrapped.
//!
//! The wrapped display cache stores only the wrap-row totals of each
//! hidden range plus their prefix sums — O(#hidden ranges) work, built
//! only when the cache key `(FoldState::version, wrap_generation)` changes
//! and never keyed on `buffer.version()`. Ordinary visible-line edits
//! re-sync the wrap map in place without bumping `wrap_generation`, and
//! hidden lines are never edited (the §3.4 invariant opens their fold
//! first, which bumps the fold version), so the cached hidden row counts
//! stay valid across keystrokes.

use std::ops::Range;

use kestrel_text::wrap::{MonospaceWidth, WrapMap};

use crate::frame::Viewport;
use crate::view::Editor;

/// Fold summary attached to a produced row that is a closed fold's
/// header line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFoldInfo {
    /// Number of logical lines hidden by the fold.
    pub hidden_lines: usize,
    /// Nesting depth of the fold (1 = outermost).
    pub level: u32,
    /// Zero-based last logical line hidden by the fold (inclusive).
    pub end_line: usize,
}

/// Mapping for one display row produced by the last frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRowInfo {
    /// Display-row index in the composed space.
    pub display_row: usize,
    /// Logical line drawn on this row.
    pub logical_line: usize,
    /// Set when this row is a display row of a closed fold's header line.
    pub fold: Option<FrameFoldInfo>,
}

/// Additive metadata describing the frame just produced by
/// [`Editor::frame`](crate::Editor::frame): row mapping, fold headers,
/// viewport anchor and totals (`docs/vim-folds.md` §1.4).
///
/// The default value is the pre-frame shape: zeros, `None` lines and an
/// empty `rows` list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameInfo {
    /// Echoed viewport `first_row`, clamped to the display-row count.
    pub first_row: usize,
    /// Number of display rows actually produced.
    pub row_count: usize,
    /// Whole-buffer display rows in the composed space.
    pub total_display_rows: usize,
    /// Whole-buffer logical line count.
    pub total_logical_lines: usize,
    /// Logical line of the first produced row, if any.
    pub first_logical_line: Option<usize>,
    /// Logical line of the last produced row, if any.
    pub last_logical_line: Option<usize>,
    /// Stable viewport top after fold changes (§1.6).
    pub anchored_first_row: usize,
    /// One entry per produced display row, ascending by `display_row`.
    pub rows: Vec<FrameRowInfo>,
}

/// Cached hidden-range prefix sums for the display map. Rebuilt only when
/// `(fold_version, wrap_generation)` or the wrap/unwrap mode changes.
#[derive(Debug, Default)]
pub(crate) struct DisplayCache {
    key: Option<(u64, u64)>,
    wrapped: bool,
    /// `hidden_line_prefix[i]` = hidden logical lines in `hidden[..i]`.
    pub(crate) hidden_line_prefix: Vec<usize>,
    /// `hidden_row_prefix[i]` = hidden wrap rows in `hidden[..i]`.
    pub(crate) hidden_row_prefix: Vec<usize>,
    /// Number of times the cached prefixes were actually rebuilt
    /// (diagnostics/tests for the no-per-keystroke-rebuild rule).
    pub(crate) rebuilds: u64,
}

impl DisplayCache {
    pub(crate) fn ensure(
        &mut self,
        line_count: usize,
        fold_version: u64,
        wrap_generation: u64,
        hidden: &[Range<usize>],
        wrap: Option<&WrapMap<MonospaceWidth>>,
    ) {
        let wrapped = wrap.is_some();
        let key = (fold_version, wrap_generation);
        if self.key == Some(key) && self.wrapped == wrapped {
            debug_assert_eq!(self.hidden_line_prefix.len(), hidden.len() + 1);
            return;
        }
        self.key = Some(key);
        self.wrapped = wrapped;
        self.rebuilds = self.rebuilds.wrapping_add(1);

        self.hidden_line_prefix.clear();
        self.hidden_line_prefix.reserve(hidden.len() + 1);
        let mut lines = 0usize;
        self.hidden_line_prefix.push(0);
        for range in hidden {
            lines = lines.saturating_add(range.end.saturating_sub(range.start));
            self.hidden_line_prefix.push(lines);
        }

        self.hidden_row_prefix.clear();
        if let Some(map) = wrap {
            self.hidden_row_prefix.reserve(hidden.len() + 1);
            self.hidden_row_prefix.push(0);
            let mut rows = 0usize;
            for range in hidden {
                let start = range.start.min(line_count);
                let end = range.end.min(line_count);
                let hidden_rows = wrap_row_start(map, end, line_count)
                    .saturating_sub(wrap_row_start(map, start, line_count));
                rows = rows.saturating_add(hidden_rows);
                self.hidden_row_prefix.push(rows);
            }
        }
    }
}

/// Display-map cache and last-frame metadata owned by [`Editor`].
#[derive(Debug, Default)]
pub(crate) struct DisplayState {
    pub(crate) cache: DisplayCache,
    pub(crate) last_frame_info: Option<FrameInfo>,
    pub(crate) last_frame_anchor_line: Option<usize>,
    pub(crate) last_frame_fold_version: Option<u64>,
}

fn wrap_row_start(map: &WrapMap<MonospaceWidth>, line: usize, line_count: usize) -> usize {
    if line >= line_count {
        map.row_count()
    } else {
        map.row_range_for_line(line)
            .map_or(map.row_count(), |r| r.start)
    }
}

/// Read-only view over the composed display-row map for one width/fold
/// state. Constructed only after [`DisplayCache::ensure`].
pub(crate) struct DisplayMap<'a> {
    line_count: usize,
    pub(crate) hidden: &'a [Range<usize>],
    wrap: Option<&'a WrapMap<MonospaceWidth>>,
    hidden_line_prefix: &'a [usize],
    hidden_row_prefix: &'a [usize],
}

impl<'a> DisplayMap<'a> {
    /// Index of the hidden range containing `line`, if any.
    pub(crate) fn hidden_range_index(&self, line: usize) -> Option<usize> {
        let index = self.hidden.partition_point(|range| range.end <= line);
        self.hidden
            .get(index)
            .filter(|range| range.start <= line && line < range.end)
            .map(|_| index)
    }

    fn hidden_lines_before(&self, line: usize) -> usize {
        let index = self.hidden.partition_point(|range| range.end <= line);
        self.hidden_line_prefix[index]
    }

    fn hidden_rows_before(&self, line: usize) -> usize {
        let index = self.hidden.partition_point(|range| range.end <= line);
        self.hidden_row_prefix[index]
    }

    /// Visible logical-line index of `line` (hidden lines map to their
    /// enclosing closed fold's header), used for relative line numbers.
    pub(crate) fn visible_line_index(&self, line: usize) -> usize {
        if let Some(index) = self.hidden_range_index(line) {
            let header = self.hidden[index].start.saturating_sub(1);
            return header.saturating_sub(self.hidden_lines_before(header));
        }
        line.saturating_sub(self.hidden_lines_before(line))
    }

    fn display_row_of_visible_line(&self, line: usize) -> usize {
        match self.wrap {
            None => line.saturating_sub(self.hidden_lines_before(line)),
            Some(_) => {
                let raw = wrap_row_start(
                    self.wrap.expect("wrapped display map"),
                    line,
                    self.line_count,
                );
                raw.saturating_sub(self.hidden_rows_before(line))
            }
        }
    }

    /// Whole-buffer display-row count.
    pub(crate) fn total_display_rows(&self) -> usize {
        match self.wrap {
            None => {
                let hidden = self.hidden_line_prefix.last().copied().unwrap_or(0);
                self.line_count.saturating_sub(hidden)
            }
            Some(map) => {
                let hidden = self.hidden_row_prefix.last().copied().unwrap_or(0);
                map.row_count().saturating_sub(hidden)
            }
        }
    }

    /// Display row for `line`; out-of-bounds lines return `None`. A hidden
    /// line maps to its enclosing closed fold's header row.
    pub(crate) fn display_row_for_line(&self, line: usize) -> Option<usize> {
        if line >= self.line_count {
            return None;
        }
        if let Some(index) = self.hidden_range_index(line) {
            let header = self.hidden[index].start.saturating_sub(1);
            debug_assert_eq!(self.hidden_range_index(header), None);
            return Some(self.display_row_of_visible_line(header));
        }
        Some(self.display_row_of_visible_line(line))
    }

    fn gap_index_for_display_row(&self, row: usize) -> usize {
        let mut lo = 0usize;
        let mut hi = self.hidden.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let boundary = match self.wrap {
                None => self.hidden[mid].start - self.hidden_line_prefix[mid],
                Some(_) => {
                    wrap_row_start(
                        self.wrap.expect("wrapped display map"),
                        self.hidden[mid].start,
                        self.line_count,
                    ) - self.hidden_row_prefix[mid]
                }
            };
            if boundary <= row {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Raw wrap row for a composed display row (wrapped mode only).
    pub(crate) fn raw_wrap_row_for_display_row(&self, row: usize) -> Option<usize> {
        let map = self.wrap?;
        if row >= self.total_display_rows() {
            return None;
        }
        let gap = self.gap_index_for_display_row(row);
        let raw = row.checked_add(self.hidden_row_prefix[gap])?;
        (raw < map.row_count()).then_some(raw)
    }

    /// Logical line drawn on composed display row `row`.
    pub(crate) fn logical_line_for_display_row(&self, row: usize) -> Option<usize> {
        if row >= self.total_display_rows() {
            return None;
        }
        match self.wrap {
            None => {
                let gap = self.gap_index_for_display_row(row);
                let line = row.checked_add(self.hidden_line_prefix[gap])?;
                (line < self.line_count).then_some(line)
            }
            Some(map) => {
                let raw = self.raw_wrap_row_for_display_row(row)?;
                map.line_for_row(raw)
            }
        }
    }
}

fn sanitize_width(width: f32) -> f32 {
    if width.is_finite() && width > 0.0 {
        width
    } else {
        0.0
    }
}

impl Editor {
    /// Ensures the wrap map for `width_points` (sanitized like
    /// [`Editor::frame`]) and refreshes the display-map cache.
    fn ensure_display_at(&mut self, width_points: f32) {
        let width = sanitize_width(width_points);
        let gutter_w = self.gutter_width();
        let text_width = (width - gutter_w).max(0.0);
        self.ensure_wrap_map(text_width);
        self.refresh_display_cache();
    }

    /// Rebuilds the display cache if `(FoldState::version,
    /// wrap_generation)` or the wrap mode changed. O(#hidden ranges).
    pub(crate) fn refresh_display_cache(&mut self) {
        let line_count = self.buffer.line_count();
        let fold_version = self.fold_state.version();
        let hidden = self.fold_state.hidden_lines();
        let wrap = self.wrap_map.as_ref();
        self.display
            .cache
            .ensure(line_count, fold_version, self.wrap_generation, hidden, wrap);
    }

    /// Read-only display map for the current fold/wrap state. Call
    /// [`Self::refresh_display_cache`] first.
    pub(crate) fn display_map(&self) -> DisplayMap<'_> {
        DisplayMap {
            line_count: self.buffer.line_count(),
            hidden: self.fold_state.hidden_lines(),
            wrap: self.wrap_map.as_ref(),
            hidden_line_prefix: &self.display.cache.hidden_line_prefix,
            hidden_row_prefix: &self.display.cache.hidden_row_prefix,
        }
    }

    /// `FrameInfo` recorded for the most recent [`Editor::frame`] /
    /// [`Editor::encode_frame`] call; `None` before the first frame.
    pub fn last_frame_info(&self) -> Option<&FrameInfo> {
        self.display.last_frame_info.as_ref()
    }

    /// Whole-buffer display-row count at `width_points` (full viewport
    /// width including the gutter). Ensures the wrap/display map at that
    /// width like [`Editor::frame`].
    pub fn display_row_count(&mut self, width_points: f32) -> usize {
        self.ensure_display_at(width_points);
        self.display_map().total_display_rows()
    }

    /// Logical line shown on display row `row` at `width_points`;
    /// out-of-bounds rows return `None`.
    pub fn logical_line_for_display_row(&mut self, row: usize, width_points: f32) -> Option<usize> {
        self.ensure_display_at(width_points);
        self.display_map().logical_line_for_display_row(row)
    }

    /// Display row for logical line `line` at `width_points`;
    /// out-of-bounds lines return `None`, and a hidden line maps to its
    /// enclosing closed fold's header row.
    pub fn display_row_for_logical_line(
        &mut self,
        line: usize,
        width_points: f32,
    ) -> Option<usize> {
        self.ensure_display_at(width_points);
        self.display_map().display_row_for_line(line)
    }

    /// Logical-line range covered by the display rows [`Editor::frame`]
    /// would produce for `viewport`, at the viewport's width. Returns
    /// `0..0` when the viewport produces no rows.
    pub fn viewport_logical_lines(&mut self, viewport: &Viewport) -> Range<usize> {
        self.ensure_display_at(viewport.width_points);
        let map = self.display_map();
        let total = map.total_display_rows();
        let first = viewport.first_row.min(total);
        let produced = viewport.row_count.min(total.saturating_sub(first));
        if produced == 0 {
            return 0..0;
        }
        let Some(first_line) = map.logical_line_for_display_row(first) else {
            return 0..0;
        };
        let Some(last_line) = map.logical_line_for_display_row(first + produced - 1) else {
            return 0..0;
        };
        first_line..last_line.saturating_add(1)
    }

    /// Folded visible logical-line index of `line` (hidden lines map to
    /// their enclosing closed fold's header), used for relative gutter
    /// numbers.
    pub(crate) fn visible_logical_index(&mut self, line: usize) -> usize {
        let line = line.min(self.buffer.line_count().saturating_sub(1));
        if self.fold_state.hidden_lines().is_empty() {
            return line;
        }
        self.refresh_display_cache();
        self.display_map().visible_line_index(line)
    }
}
