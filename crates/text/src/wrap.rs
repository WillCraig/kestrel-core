//! Soft wrapping: turn logical lines into display rows.
//!
//! A [`WrapMap`] owns no text. The caller (the editor, on top of its rope)
//! supplies one logical line at a time — without its terminator, or with a
//! trailing `\n`/`\r\n` that is stripped — and the map stores, per line, the
//! display-row segments the line wraps into. Rebuilding after an edit only
//! re-wraps the lines the edit touched; the segments of untouched lines are
//! spliced, never recomputed, so an incremental update after one edit in a
//! 100k-line file costs a memmove of the suffix rather than a full rewrap.
//!
//! # Wrapping rules
//!
//! - Greedy word wrap. The only break opportunities are runs of space/tab.
//! - A word that does not fit on a row with earlier words moves whole to the
//!   next row. A word (or leading whitespace) that does not fit on an
//!   otherwise empty row is hard-broken at the width boundary.
//! - Breaks only ever land on extended grapheme cluster boundaries, and
//!   widths are measured per cluster (see [`WidthProvider`]), so segment
//!   byte ranges always align with the caret/render model's clusters. A
//!   single cluster wider than a whole row is placed anyway (its row
//!   overflows whole) so wrapping always makes progress.
//! - Continuation rows preserve the leading indentation of the logical line:
//!   they start at the indent width instead of column 0. If the indent is at
//!   least the wrap width, or preservation is disabled, the continuation
//!   indent is 0. A whitespace-only line has no continuation indent.
//! - Segments partition their line: ranges are contiguous, cover the whole
//!   (stripped) line, and are in order. Whitespace consumed by a word break
//!   is included in the preceding segment's range but excluded from its
//!   [`Segment::width`], since it is not rendered.
//!
//! # Widths
//!
//! Widths are abstract units supplied by a [`WidthProvider`]: columns for
//! [`ColumnWidth`], pixels/points for [`MonospaceWidth`], or real measured
//! advances from the platform shell (CoreText on iPad) via a custom provider.
//! `WrapConfig::width` is a maximum row width in the same units; a
//! non-positive or NaN width is treated as unbounded (no wrapping).

use std::ops::Range;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;

/// Supplies the advance width of characters in wrap units.
///
/// Wrapping measures and breaks per *extended grapheme cluster*, never
/// per scalar, so a provider that can measure a whole cluster (a ZWJ
/// emoji sequence is one glyph, a base plus combining marks is one
/// glyph) should override [`WidthProvider::cluster_width_of`]. The
/// required [`WidthProvider::advance`] is the per-scalar fallback the
/// default cluster measurement sums over.
///
/// Implementations must be pure functions of the character/cluster (and,
/// for tab stops, the current pen position). The wrapping code sanitizes
/// results: a non-finite or non-positive advance is treated as 0, so a
/// misbehaving provider degrades to "everything fits" instead of hanging
/// or panicking.
pub trait WidthProvider {
    /// Advance width of `ch` when the pen is at `at_x` in wrap units.
    ///
    /// `at_x` matters for `'\t'`, whose advance depends on the current tab
    /// stop; other characters normally ignore it.
    fn advance(&self, ch: char, at_x: f64) -> f64;

    /// Advance width of one extended grapheme cluster `cluster` when the
    /// pen is at `at_x` in wrap units.
    ///
    /// The default sums the per-scalar [`advance`](WidthProvider::advance)
    /// over the cluster's scalars, which preserves the behaviour of
    /// per-scalar providers. Providers that know true cluster widths
    /// (the built-ins, or a shell measuring with CoreText) override this
    /// so e.g. a ZWJ sequence measures as one wide glyph instead of the
    /// sum of its scalars.
    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        let mut x = at_x;
        let mut total = 0.0;
        for ch in cluster.chars() {
            let w = sanitize_width(self.advance(ch, x));
            x += w;
            total += w;
        }
        total
    }

    /// Total advance of `s` starting with the pen at `at_x`, measured
    /// per grapheme cluster.
    fn width_of(&self, s: &str, at_x: f64) -> f64 {
        let mut x = at_x;
        let mut total = 0.0;
        for cluster in s.graphemes(true) {
            let w = sanitize_width(self.cluster_width_of(cluster, x));
            x += w;
            total += w;
        }
        total
    }

    /// Advance width of a single space.
    fn space_width(&self) -> f64 {
        sanitize_width(self.advance(' ', 0.0))
    }
}

impl<P: WidthProvider + ?Sized> WidthProvider for Box<P> {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        (**self).advance(ch, at_x)
    }
    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        (**self).cluster_width_of(cluster, at_x)
    }
}

impl<P: WidthProvider + ?Sized> WidthProvider for Arc<P> {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        (**self).advance(ch, at_x)
    }
    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        (**self).cluster_width_of(cluster, at_x)
    }
}

impl<P: WidthProvider + ?Sized> WidthProvider for &P {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        (**self).advance(ch, at_x)
    }
    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        (**self).cluster_width_of(cluster, at_x)
    }
}

fn sanitize_width(w: f64) -> f64 {
    if w.is_finite() && w > 0.0 {
        w
    } else {
        0.0
    }
}

fn sanitize_at_x(x: f64) -> f64 {
    if x.is_finite() && x > 0.0 {
        x
    } else {
        0.0
    }
}

/// Distance from `at_x` to the next multiple of `stop` (a full `stop` when
/// already on a stop).
fn to_next_stop(at_x: f64, stop: f64) -> f64 {
    let rem = sanitize_at_x(at_x).rem_euclid(stop);
    if rem == 0.0 {
        stop
    } else {
        stop - rem
    }
}

/// Column-based widths: a non-tab grapheme cluster advances by its
/// [`grapheme_width`](crate::width::grapheme_width) — the same width model
/// `display_columns` and the shaper use — so wide CJK/emoji clusters are
/// 2 columns, a base plus combining marks is 1, a ZWJ sequence is 2, and
/// all-control clusters are 0; tabs advance to the next multiple of
/// `tab_width` columns. Wrap widths are then columns (e.g. 80.0) and
/// agree with `display_columns` for the same text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnWidth {
    /// Tab stop interval in columns, at least 1.
    pub tab_width: usize,
}

impl ColumnWidth {
    /// Creates a column width provider; `tab_width` of 0 is clamped to 1.
    pub fn new(tab_width: usize) -> Self {
        Self {
            tab_width: tab_width.max(1),
        }
    }
}

impl WidthProvider for ColumnWidth {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        if ch == '\t' {
            to_next_stop(at_x, self.tab_width.max(1) as f64)
        } else {
            crate::width::char_grapheme_width(ch) as f64
        }
    }

    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        if cluster == "\t" {
            to_next_stop(at_x, self.tab_width.max(1) as f64)
        } else {
            crate::width::grapheme_width(cluster) as f64
        }
    }
}

/// Fixed-pitch pixel/point widths: a non-tab grapheme cluster advances by
/// `char_width` times its [`grapheme_width`](crate::width::grapheme_width)
/// — the same width model the shaper uses — so wide CJK/emoji clusters
/// cost `2 * char_width`, a base plus combining marks costs one
/// `char_width`, and all-control clusters cost 0; tabs advance to the
/// next multiple of `tab_width`. Wrap widths are then in the same unit
/// as `char_width` (e.g. points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonospaceWidth {
    /// Advance of one display column of a non-tab character.
    pub char_width: f64,
    /// Tab stop interval; non-positive or non-finite falls back to
    /// `char_width`.
    pub tab_width: f64,
}

impl MonospaceWidth {
    /// Creates a fixed-pitch width provider.
    pub const fn new(char_width: f64, tab_width: f64) -> Self {
        Self {
            char_width,
            tab_width,
        }
    }
}

impl WidthProvider for MonospaceWidth {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        if ch == '\t' {
            if self.tab_width.is_finite() && self.tab_width > 0.0 {
                to_next_stop(at_x, self.tab_width)
            } else {
                sanitize_width(self.char_width)
            }
        } else {
            sanitize_width(self.char_width) * crate::width::char_grapheme_width(ch) as f64
        }
    }

    fn cluster_width_of(&self, cluster: &str, at_x: f64) -> f64 {
        if cluster == "\t" {
            if self.tab_width.is_finite() && self.tab_width > 0.0 {
                to_next_stop(at_x, self.tab_width)
            } else {
                sanitize_width(self.char_width)
            }
        } else {
            sanitize_width(self.char_width) * crate::width::grapheme_width(cluster) as f64
        }
    }
}

/// Adapter for a closure measuring non-tab characters (e.g. a test double
/// or a shell that measures per-char advances). Tabs advance to the next
/// multiple of `tab_width`; if `tab_width` is non-positive or non-finite,
/// the closure's own `'\t'` width is used as a fixed advance.
#[derive(Debug, Clone)]
pub struct CharWidth<F> {
    measure: F,
    tab_width: f64,
}

impl<F> CharWidth<F> {
    /// Creates an adapter from a per-character measuring closure.
    pub fn new(measure: F, tab_width: f64) -> Self {
        Self { measure, tab_width }
    }
}

impl<F: Fn(char) -> f64> WidthProvider for CharWidth<F> {
    fn advance(&self, ch: char, at_x: f64) -> f64 {
        if ch == '\t' && self.tab_width.is_finite() && self.tab_width > 0.0 {
            to_next_stop(at_x, self.tab_width)
        } else {
            sanitize_width((self.measure)(ch))
        }
    }
}

/// Configuration for wrapping: a maximum row width and how to measure.
#[derive(Debug, Clone)]
pub struct WrapConfig<P> {
    /// Maximum display-row width in provider units. Non-positive, NaN and
    /// infinite values mean "no wrapping" (one row per logical line).
    pub width: f64,
    /// Provider used to measure characters.
    pub provider: P,
    /// Whether continuation rows carry the logical line's leading indent.
    /// Defaults to `true`.
    pub preserve_indent: bool,
}

impl<P> WrapConfig<P> {
    /// Creates a config with indent preservation on.
    pub fn new(width: f64, provider: P) -> Self {
        Self {
            width,
            provider,
            preserve_indent: true,
        }
    }

    /// Sets whether continuation rows preserve the leading indent.
    pub fn with_preserve_indent(mut self, preserve: bool) -> Self {
        self.preserve_indent = preserve;
        self
    }

    /// The width actually enforced: `width` itself when finite and
    /// positive, otherwise unbounded.
    pub fn effective_width(&self) -> f64 {
        if self.width.is_finite() && self.width > 0.0 {
            self.width
        } else {
            f64::INFINITY
        }
    }
}

/// One display row of a logical line knows its segment of the line.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Byte range within the logical line (terminator excluded). Segments
    /// of a line partition it contiguously, and every boundary is an
    /// extended grapheme cluster boundary.
    pub byte_range: Range<usize>,
    /// Virtual leading width of this row: 0 for a line's first row, the
    /// preserved indent for continuation rows.
    pub indent_width: f64,
    /// Rendered width of this row including `indent_width`, excluding any
    /// trailing separator bytes assigned to this segment (see module docs).
    /// May exceed the wrap width only for a row holding a single grapheme
    /// cluster wider than the row.
    pub width: f64,
}

impl Segment {
    /// Length of this segment's byte range in the logical line.
    pub fn byte_len(&self) -> usize {
        self.byte_range.end - self.byte_range.start
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LineEntry {
    first_row: usize,
    rows: usize,
    byte_len: usize,
}

/// Incremental map between logical (buffer) lines and display rows.
///
/// Lines are indexed `0..line_count()`; display rows are indexed
/// `0..row_count()` in order. `line -> first row` is O(1) (rows are stored
/// flat in segment order, so a line's first row is its segment offset) and
/// `row -> line` is a binary search, O(log lines). [`WrapMap::apply_edit`] re-wraps
/// only the replaced lines and splices the flat segment/entry vectors;
/// untouched lines keep their segments, with only the stored row offset of
/// lines after the edit shifted by the row-count delta.
///
/// The map does not own text: after changing the width or provider the
/// caller must supply the lines again via [`WrapMap::resize`] /
/// [`WrapMap::rebuild_with`] (they are not retained).
#[derive(Debug, Clone)]
pub struct WrapMap<P> {
    config: WrapConfig<P>,
    lines: Vec<LineEntry>,
    segments: Vec<Segment>,
}

impl<P: WidthProvider> WrapMap<P> {
    /// Builds a map by wrapping every line in `lines`. Each item is one
    /// logical line; a trailing line terminator is stripped if present.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_text::wrap::{ColumnWidth, WrapConfig, WrapMap};
    ///
    /// let map = WrapMap::new(
    ///     WrapConfig::new(7.0, ColumnWidth::new(4)),
    ///     ["aaa bbb ccc"],
    /// );
    /// assert_eq!(map.line_count(), 1);
    /// assert_eq!(map.row_count(), 2);
    /// assert_eq!(map.line_for_row(1), Some(0));
    /// ```
    pub fn new<'a>(config: WrapConfig<P>, lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut map = Self {
            config,
            lines: Vec::new(),
            segments: Vec::new(),
        };
        map.rebuild(lines);
        map
    }

    /// Re-wraps all lines with the existing config, discarding the old map.
    pub fn rebuild<'a>(&mut self, lines: impl IntoIterator<Item = &'a str>) {
        // Reserve from the iterator's size hint (exact for slice
        // iterators, the common caller) so building a 100k-line map
        // does not repeatedly reallocate and copy both Vecs. Every
        // line produces at least one segment, so the line count is a
        // valid lower-bound capacity for segments too.
        let lines = lines.into_iter();
        let hint = lines.size_hint().0;
        let mut entries = Vec::with_capacity(hint);
        let mut segments = Vec::with_capacity(hint);
        for line in lines {
            let byte_len = strip_line_ending(line).len();
            let first_row = segments.len();
            wrap_line_into(line, &self.config, &mut segments);
            entries.push(LineEntry {
                first_row,
                rows: segments.len() - first_row,
                byte_len,
            });
        }
        self.lines = entries;
        self.segments = segments;
    }

    /// Changes the wrap width and re-wraps all supplied `lines`.
    pub fn resize<'a>(&mut self, width: f64, lines: impl IntoIterator<Item = &'a str>) {
        self.config.width = width;
        self.rebuild(lines);
    }

    /// Replaces the whole config (width and/or provider) and re-wraps all
    /// supplied `lines`.
    pub fn rebuild_with<'a>(
        &mut self,
        config: WrapConfig<P>,
        lines: impl IntoIterator<Item = &'a str>,
    ) {
        self.config = config;
        self.rebuild(lines);
    }

    /// Splices an edit into the map: the logical lines
    /// `first_line..first_line + removed_lines` are replaced by
    /// `new_lines`, which are wrapped fresh. Lines outside that range keep
    /// their segments (their row offsets are adjusted if the edit changed
    /// the row count above them).
    ///
    /// Callers modelling a text edit must include every logical line whose
    /// text changed — e.g. deleting the newline between two lines replaces
    /// both with the merged line, and inserting one splits a line into the
    /// two resulting lines.
    ///
    /// # Panics
    ///
    /// Panics if `first_line` is past the last line or `removed_lines`
    /// extends past the end, matching `Vec::splice` semantics.
    pub fn apply_edit<'a>(
        &mut self,
        first_line: usize,
        removed_lines: usize,
        new_lines: impl IntoIterator<Item = &'a str>,
    ) {
        assert!(
            first_line <= self.lines.len(),
            "apply_edit: first_line {first_line} out of bounds for {} lines",
            self.lines.len()
        );
        assert!(
            removed_lines <= self.lines.len() - first_line,
            "apply_edit: removing {removed_lines} lines at {first_line} \
             out of bounds for {} lines",
            self.lines.len()
        );

        let base_row = if first_line < self.lines.len() {
            self.lines[first_line].first_row
        } else {
            self.segments.len()
        };
        let removed_rows: usize = self.lines[first_line..first_line + removed_lines]
            .iter()
            .map(|e| e.rows)
            .sum();

        let mut temp_segments = Vec::new();
        let mut temp_lines = Vec::new();
        for line in new_lines {
            let byte_len = strip_line_ending(line).len();
            let start = temp_segments.len();
            wrap_line_into(line, &self.config, &mut temp_segments);
            temp_lines.push(LineEntry {
                first_row: base_row + start,
                rows: temp_segments.len() - start,
                byte_len,
            });
        }
        let inserted_lines = temp_lines.len();
        let inserted_rows = temp_segments.len();
        let delta = inserted_rows as isize - removed_rows as isize;

        self.segments
            .splice(base_row..base_row + removed_rows, temp_segments);
        self.lines
            .splice(first_line..first_line + removed_lines, temp_lines);

        if delta != 0 {
            for entry in &mut self.lines[first_line + inserted_lines..] {
                entry.first_row = (entry.first_row as isize + delta) as usize;
            }
        }
    }

    /// The config this map was built with.
    pub fn config(&self) -> &WrapConfig<P> {
        &self.config
    }

    /// Number of logical lines in the map.
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Number of display rows in the map.
    pub fn row_count(&self) -> usize {
        self.segments.len()
    }

    /// Display-row range (`first_row..first_row + rows`) for a logical
    /// line, or `None` if `line` is out of bounds.
    pub fn row_range_for_line(&self, line: usize) -> Option<Range<usize>> {
        self.lines
            .get(line)
            .map(|e| e.first_row..e.first_row + e.rows)
    }

    /// Number of display rows a logical line wraps into, or `None` if out
    /// of bounds.
    pub fn row_count_for_line(&self, line: usize) -> Option<usize> {
        self.lines.get(line).map(|e| e.rows)
    }

    /// Byte length of a logical line excluding its terminator.
    pub fn line_byte_len(&self, line: usize) -> Option<usize> {
        self.lines.get(line).map(|e| e.byte_len)
    }

    /// Segments of a logical line, in display order.
    pub fn segments_for_line(&self, line: usize) -> Option<&[Segment]> {
        let entry = self.lines.get(line)?;
        Some(&self.segments[entry.first_row..entry.first_row + entry.rows])
    }

    /// Segment for a display row, or `None` if `row` is out of bounds.
    pub fn segment(&self, row: usize) -> Option<&Segment> {
        self.segments.get(row)
    }

    /// Logical line containing a display row, via binary search over line
    /// offsets. `None` if `row` is out of bounds.
    pub fn line_for_row(&self, row: usize) -> Option<usize> {
        if row >= self.segments.len() {
            return None;
        }
        let idx = self.lines.partition_point(|e| e.first_row <= row);
        idx.checked_sub(1)
    }

    /// Maps a byte offset within a logical line to
    /// `(display_row, byte_offset_within_that_segment)`.
    ///
    /// An offset at a segment boundary belongs to the segment starting
    /// there; an offset inside whitespace consumed by a break belongs to
    /// the preceding segment (its range includes that whitespace); an
    /// offset at the end of the line belongs to its last segment. Returns
    /// `None` if `line` is out of bounds or `byte_offset` exceeds the
    /// line's byte length.
    pub fn locate(&self, line: usize, byte_offset: usize) -> Option<(usize, usize)> {
        let entry = self.lines.get(line)?;
        if byte_offset > entry.byte_len {
            return None;
        }
        let segs = &self.segments[entry.first_row..entry.first_row + entry.rows];
        let idx = segs.partition_point(|s| s.byte_range.start <= byte_offset);
        let idx = idx.checked_sub(1)?;
        Some((
            entry.first_row + idx,
            byte_offset - segs[idx].byte_range.start,
        ))
    }
}

/// Wraps a single logical line with `config`, returning its segments.
/// A trailing line terminator (`\n`, `\r\n` or `\r`) is stripped.
///
/// # Examples
///
/// ```
/// use kestrel_text::wrap::{wrap_line, ColumnWidth, WrapConfig};
///
/// let config = WrapConfig::new(3.0, ColumnWidth::new(4));
/// let segs = wrap_line("abcdefgh", &config);
/// assert_eq!(segs.len(), 3);
/// assert_eq!(segs[0].byte_range, 0..3);
/// assert_eq!(segs[2].byte_range, 6..8);
/// ```
pub fn wrap_line<P: WidthProvider>(line: &str, config: &WrapConfig<P>) -> Vec<Segment> {
    let mut out = Vec::new();
    wrap_line_into(line, config, &mut out);
    out
}

fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

/// A grapheme cluster is a separator only if it is exactly a space or tab
/// (a space carrying a combining mark is a word cluster, not a break).
fn is_separator_cluster(cluster: &str) -> bool {
    cluster == " " || cluster == "\t"
}

fn cluster_advance<P: WidthProvider>(provider: &P, cluster: &str, at_x: f64) -> f64 {
    sanitize_width(provider.cluster_width_of(cluster, at_x))
}

fn slice_width<P: WidthProvider>(s: &str, provider: &P, at_x: f64) -> f64 {
    let mut x = at_x;
    let mut total = 0.0;
    for cluster in s.graphemes(true) {
        let w = cluster_advance(provider, cluster, x);
        x += w;
        total += w;
    }
    total
}

fn leading_indent_width<P: WidthProvider>(line: &str, provider: &P) -> f64 {
    let mut x = 0.0;
    for cluster in line
        .graphemes(true)
        .take_while(|&c| is_separator_cluster(c))
    {
        x += cluster_advance(provider, cluster, x);
    }
    x
}

fn wrap_line_into<P: WidthProvider>(line: &str, config: &WrapConfig<P>, out: &mut Vec<Segment>) {
    let line = strip_line_ending(line);
    let max = config.effective_width();
    let provider = &config.provider;

    let has_non_ws = line.bytes().any(|b| b != b' ' && b != b'\t');
    let indent_width = leading_indent_width(line, provider);
    let cont_indent = if config.preserve_indent && has_non_ws && indent_width < max {
        indent_width
    } else {
        0.0
    };

    let mut row_start = 0usize;
    let mut row_indent = 0.0f64;
    let mut x = 0.0f64;
    let mut has_word = false;
    let mut row_has_char = false;
    let mut pending_sep: Option<Range<usize>> = None;

    // Iterate extended grapheme clusters: segment boundaries must never
    // fall inside a cluster, whatever the provider's per-scalar widths.
    let mut clusters = line.grapheme_indices(true).peekable();
    while let Some(&(bidx, cluster)) = clusters.peek() {
        if is_separator_cluster(cluster) {
            while matches!(clusters.peek(), Some(&(_, c)) if is_separator_cluster(c)) {
                clusters.next();
            }
            let end = clusters.peek().map_or(line.len(), |&(i, _)| i);
            pending_sep = Some(bidx..end);
        } else {
            while matches!(clusters.peek(), Some(&(_, c)) if !is_separator_cluster(c)) {
                clusters.next();
            }
            let end = clusters.peek().map_or(line.len(), |&(i, _)| i);
            let word = bidx..end;
            let sep_range = pending_sep.take();
            let sep_w = sep_range
                .as_ref()
                .map_or(0.0, |r| slice_width(&line[r.clone()], provider, x));

            if has_word && x + sep_w + slice_width(&line[word.clone()], provider, x + sep_w) > max {
                // Break before the word; the separator bytes belong to the
                // emitted segment's range but not to its rendered width.
                out.push(Segment {
                    byte_range: row_start..word.start,
                    indent_width: row_indent,
                    width: x,
                });
                row_start = word.start;
                row_indent = cont_indent;
                x = cont_indent;
                row_has_char = false;
                has_word = false;
            } else if !has_word && sep_range.is_some() && x + sep_w > max {
                // Leading whitespace wider than a row: hard-break it.
                let r = sep_range.expect("checked is_some above");
                for (off, cluster) in line[r.clone()].grapheme_indices(true) {
                    let byte = r.start + off;
                    let w = cluster_advance(provider, cluster, x);
                    if x + w > max && row_has_char {
                        out.push(Segment {
                            byte_range: row_start..byte,
                            indent_width: row_indent,
                            width: x,
                        });
                        row_start = byte;
                        row_indent = cont_indent;
                        x = cont_indent;
                    }
                    x += w;
                    row_has_char = true;
                }
            } else if let Some(r) = sep_range {
                x += sep_w;
                if !r.is_empty() {
                    row_has_char = true;
                }
            }

            // Place the word, hard-breaking if it alone overflows the row.
            // (`word` starts at a cluster boundary after a separator or at
            // the line start, so re-segmenting the slice yields the same
            // clusters the main loop saw.)
            for (off, cluster) in line[word.clone()].grapheme_indices(true) {
                let byte = word.start + off;
                let w = cluster_advance(provider, cluster, x);
                if x + w > max && row_has_char {
                    out.push(Segment {
                        byte_range: row_start..byte,
                        indent_width: row_indent,
                        width: x,
                    });
                    row_start = byte;
                    row_indent = cont_indent;
                    x = cont_indent;
                }
                x += w;
                row_has_char = true;
                has_word = true;
            }
        }
    }

    if let Some(r) = pending_sep {
        if has_word {
            let sep_w = slice_width(&line[r.clone()], provider, x);
            if x + sep_w <= max {
                x += sep_w;
            }
        } else {
            // Whitespace-only line: hard-break the whitespace itself.
            for (off, cluster) in line[r.clone()].grapheme_indices(true) {
                let byte = r.start + off;
                let w = cluster_advance(provider, cluster, x);
                if x + w > max && row_has_char {
                    out.push(Segment {
                        byte_range: row_start..byte,
                        indent_width: row_indent,
                        width: x,
                    });
                    row_start = byte;
                    row_indent = cont_indent;
                    x = cont_indent;
                }
                x += w;
                row_has_char = true;
            }
        }
    }

    out.push(Segment {
        byte_range: row_start..line.len(),
        indent_width: row_indent,
        width: x,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn cols(width: f64) -> WrapConfig<ColumnWidth> {
        WrapConfig::new(width, ColumnWidth::new(4))
    }

    fn ranges(map: &WrapMap<ColumnWidth>, line: usize) -> Vec<Range<usize>> {
        map.segments_for_line(line)
            .unwrap()
            .iter()
            .map(|s| s.byte_range.clone())
            .collect()
    }

    fn widths(map: &WrapMap<ColumnWidth>, line: usize) -> Vec<f64> {
        map.segments_for_line(line)
            .unwrap()
            .iter()
            .map(|s| s.width)
            .collect()
    }

    fn assert_invariants<P: WidthProvider>(map: &WrapMap<P>, lines: &[&str], width_bounded: bool) {
        assert_eq!(map.line_count(), lines.len());
        let max = map.config().effective_width();
        let mut expected_row = 0usize;
        for (li, line) in lines.iter().enumerate() {
            let stripped = strip_line_ending(line);
            let segs = map.segments_for_line(li).expect("line in bounds");
            assert!(!segs.is_empty(), "line {li} has no segments");
            assert_eq!(segs.first().unwrap().byte_range.start, 0);
            assert_eq!(segs.last().unwrap().byte_range.end, stripped.len());
            assert_eq!(segs.first().unwrap().indent_width, 0.0);
            for w in segs.windows(2) {
                assert_eq!(
                    w[0].byte_range.end, w[1].byte_range.start,
                    "segments of line {li} must be contiguous"
                );
            }
            // Every segment boundary must be a grapheme cluster boundary:
            // caret/render code is built on clusters and must never be
            // handed a range that starts or ends mid-cluster.
            let boundaries: Vec<usize> = stripped
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .chain(std::iter::once(stripped.len()))
                .collect();
            for s in segs {
                assert!(s.width >= s.indent_width);
                assert!(
                    boundaries.contains(&s.byte_range.start)
                        && boundaries.contains(&s.byte_range.end),
                    "segment {:?} of line {li} {stripped:?} splits a grapheme cluster",
                    s.byte_range
                );
                if width_bounded && max.is_finite() && s.width > max + 1e-9 {
                    // Only a segment rendering a single grapheme cluster
                    // may overflow: that cluster (e.g. an emoji wider
                    // than the row) is placed whole anyway to guarantee
                    // progress.
                    let slice = &stripped[s.byte_range.clone()];
                    let rendered_end = slice
                        .grapheme_indices(true)
                        .rev()
                        .find(|&(_, c)| !is_separator_cluster(c))
                        .map_or(slice.len(), |(i, c)| i + c.len());
                    assert_eq!(
                        slice[..rendered_end].graphemes(true).count(),
                        1,
                        "segment width {} exceeds wrap width {max} for {slice:?}",
                        s.width
                    );
                }
            }
            assert_eq!(
                map.row_range_for_line(li),
                Some(expected_row..expected_row + segs.len())
            );
            for row in expected_row..expected_row + segs.len() {
                assert_eq!(map.line_for_row(row), Some(li));
                assert_eq!(map.segment(row), Some(&map.segments[row]));
            }
            for offset in 0..=stripped.len() {
                let (row, within) = map.locate(li, offset).expect("offset in bounds");
                let seg = map.segment(row).unwrap();
                assert_eq!(seg.byte_range.start + within, offset);
                assert!(within <= seg.byte_len());
                if offset < stripped.len() {
                    assert!(seg.byte_range.contains(&offset));
                }
            }
            assert_eq!(map.locate(li, stripped.len() + 1), None);
            expected_row += segs.len();
        }
        assert_eq!(map.row_count(), expected_row);
        assert_eq!(map.line_for_row(expected_row), None);
        assert_eq!(map.segment(expected_row), None);
        assert_eq!(map.row_range_for_line(lines.len()), None);
    }

    fn assert_maps_equal<P: WidthProvider + std::fmt::Debug>(a: &WrapMap<P>, b: &WrapMap<P>) {
        assert_eq!(a.line_count(), b.line_count());
        assert_eq!(a.row_count(), b.row_count());
        assert_eq!(a.segments, b.segments);
        for line in 0..a.line_count() {
            assert_eq!(a.row_range_for_line(line), b.row_range_for_line(line));
            assert_eq!(a.line_byte_len(line), b.line_byte_len(line));
        }
        for row in 0..a.row_count() {
            assert_eq!(a.line_for_row(row), b.line_for_row(row));
        }
    }

    #[test]
    fn short_and_empty_lines_do_not_wrap() {
        let map = WrapMap::new(cols(80.0), ["hello", "", "  "]);
        assert_eq!(map.row_count(), 3);
        assert_eq!(ranges(&map, 0), vec![0..5]);
        assert_eq!(ranges(&map, 1), vec![0..0]);
        assert_eq!(widths(&map, 1), vec![0.0]);
        assert_eq!(widths(&map, 2), vec![2.0]);
        assert_invariants(&map, &["hello", "", "  "], true);
    }

    #[test]
    fn wraps_at_word_boundaries() {
        let map = WrapMap::new(cols(7.0), ["aaa bbb ccc"]);
        // Trailing space after "bbb" is in the first segment's range but
        // not in its rendered width.
        assert_eq!(ranges(&map, 0), vec![0..8, 8..11]);
        assert_eq!(widths(&map, 0), vec![7.0, 3.0]);
        assert_eq!(&"aaa bbb ccc"[ranges(&map, 0)[0].clone()], "aaa bbb ");
        assert_invariants(&map, &["aaa bbb ccc"], true);
    }

    #[test]
    fn exact_fit_stays_on_one_row() {
        let map = WrapMap::new(cols(7.0), ["aaa bbb", "aaaaaaa"]);
        assert_eq!(map.row_count_for_line(0), Some(1));
        assert_eq!(map.row_count_for_line(1), Some(1));
    }

    #[test]
    fn long_word_hard_breaks() {
        let segs = wrap_line("abcdefgh", &cols(3.0));
        assert_eq!(
            segs.iter()
                .map(|s| s.byte_range.clone())
                .collect::<Vec<_>>(),
            vec![0..3, 3..6, 6..8]
        );
        assert_eq!(
            segs.iter().map(|s| s.width).collect::<Vec<_>>(),
            vec![3.0, 3.0, 2.0]
        );
    }

    #[test]
    fn word_too_long_for_remaining_space_hard_breaks_from_row_start() {
        // "bb" + separator fit, then "abcdefgh" cannot fit whole after them
        // and cannot word-break onto an empty row, so the first row holds
        // "bb " and the word hard-breaks on continuation rows.
        let map = WrapMap::new(cols(4.0), ["bb abcdefgh"]);
        assert_eq!(ranges(&map, 0), vec![0..3, 3..7, 7..11]);
        assert_invariants(&map, &["bb abcdefgh"], true);
    }

    #[test]
    fn continuation_preserves_indent() {
        let line = "    aaaa bbbb cccc";
        let map = WrapMap::new(cols(10.0), [line]);
        assert_eq!(ranges(&map, 0), vec![0..9, 9..14, 14..18]);
        let segs = map.segments_for_line(0).unwrap();
        assert_eq!(
            segs.iter().map(|s| s.indent_width).collect::<Vec<_>>(),
            vec![0.0, 4.0, 4.0]
        );
        assert_eq!(
            segs.iter().map(|s| s.width).collect::<Vec<_>>(),
            vec![8.0, 8.0, 8.0]
        );
        assert_invariants(&map, &[line], true);
    }

    #[test]
    fn continuation_indent_can_be_disabled() {
        let config = cols(10.0).with_preserve_indent(false);
        let map = WrapMap::new(config, ["    aaaa bbbb cccc"]);
        let segs = map.segments_for_line(0).unwrap();
        assert!(segs.iter().all(|s| s.indent_width == 0.0));
    }

    #[test]
    fn tab_indent_and_midline_tab_count_as_stops() {
        // "\taaaa" fills width 8 exactly (tab=4); "bbbb" continues indented
        // by the tab width.
        let map = WrapMap::new(cols(8.0), ["\taaaa bbbb"]);
        assert_eq!(ranges(&map, 0), vec![0..6, 6..10]);
        assert_eq!(widths(&map, 0), vec![8.0, 8.0]);
        assert_eq!(map.segments_for_line(0).unwrap()[1].indent_width, 4.0);
        assert_invariants(&map, &["\taaaa bbbb"], true);

        // Mid-line tab advances to the next stop and affects the decision:
        // "a\tb" occupies 1 + 3 + 1 = 5 columns.
        let map = WrapMap::new(cols(5.0), ["a\tb c"]);
        assert_eq!(ranges(&map, 0), vec![0..4, 4..5]);
        assert_eq!(widths(&map, 0), vec![5.0, 1.0]);
    }

    #[test]
    fn whitespace_only_line_hard_breaks_without_continuation_indent() {
        let line = " ".repeat(10);
        let map = WrapMap::new(cols(4.0), [line.as_str()]);
        assert_eq!(ranges(&map, 0), vec![0..4, 4..8, 8..10]);
        assert!(map
            .segments_for_line(0)
            .unwrap()
            .iter()
            .all(|s| s.indent_width == 0.0));
        assert_invariants(&map, &[line.as_str()], true);
    }

    #[test]
    fn indent_wider_than_width_falls_back_to_zero_continuation() {
        let line = "        aaaa bbbb"; // 8 spaces of indent, width 6
        let map = WrapMap::new(cols(6.0), [line]);
        assert!(map
            .segments_for_line(0)
            .unwrap()
            .iter()
            .skip(1)
            .all(|s| s.indent_width == 0.0));
        assert_invariants(&map, &[line], true);
    }

    #[test]
    fn unbounded_or_invalid_width_never_wraps() {
        for width in [f64::INFINITY, 0.0, -3.0, f64::NAN] {
            let segs = wrap_line("aaa bbb ccc ddd", &cols(width));
            assert_eq!(segs.len(), 1, "width {width}");
            assert_eq!(segs[0].width, 15.0);
        }
    }

    #[test]
    fn locate_maps_boundary_and_end_offsets() {
        let map = WrapMap::new(cols(7.0), ["aaa bbb ccc"]);
        assert_eq!(map.locate(0, 0), Some((0, 0)));
        // The dropped separator (byte 7) belongs to row 0; byte 8 (the
        // next word) starts row 1.
        assert_eq!(map.locate(0, 7), Some((0, 7)));
        assert_eq!(map.locate(0, 8), Some((1, 0)));
        assert_eq!(map.locate(0, 11), Some((1, 3)));
        assert_eq!(map.locate(0, 12), None);
        assert_eq!(map.locate(9, 0), None);
    }

    #[test]
    fn edit_to_one_line_shifts_following_rows() {
        let mut map = WrapMap::new(cols(7.0), ["aaa bbb ccc", "dd"]);
        assert_eq!(map.line_for_row(2), Some(1));
        // Shortening line 0 to one row pulls line 1 up.
        map.apply_edit(0, 1, ["aaa"]);
        assert_eq!(map.row_count(), 2);
        assert_eq!(map.line_for_row(1), Some(1));
        assert_eq!(map.row_range_for_line(1), Some(1..2));
        // Lengthening it again pushes line 1 back down, segments intact.
        map.apply_edit(0, 1, ["aaa bbb ccc"]);
        assert_eq!(map.row_count(), 3);
        assert_eq!(map.row_range_for_line(1), Some(2..3));
        assert_eq!(ranges(&map, 1), vec![0..2]);
        assert_invariants(&map, &["aaa bbb ccc", "dd"], true);
    }

    #[test]
    fn edit_merging_and_splitting_lines_rewraps_neighbours() {
        // Deleting the newline between lines 0 and 1 changes the wrap of
        // the merged neighbour; line 2's text/segments are untouched but
        // its row offset shifts.
        let mut lines: Vec<String> = ["aaa bbb", "ccc ddd", "ee"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut map = WrapMap::new(cols(7.0), lines.iter().map(String::as_str));
        assert_eq!(map.row_count(), 3);
        map.apply_edit(0, 2, ["aaa bbbccc ddd"]);
        lines.splice(0..2, ["aaa bbbccc ddd".to_string()]);
        assert_eq!(map.row_count(), 4);
        assert_eq!(ranges(&map, 0), vec![0..4, 4..11, 11..14]);
        assert_eq!(map.line_for_row(3), Some(1));
        assert_eq!(ranges(&map, 1), vec![0..2]);
        assert_maps_equal(
            &map,
            &WrapMap::new(cols(7.0), lines.iter().map(String::as_str)),
        );

        // Splitting line 0 at the space gives two one-line neighbours.
        map.apply_edit(0, 1, ["aaa", "bbbccc ddd"]);
        assert_eq!(map.row_count_for_line(0), Some(1));
        assert_eq!(map.row_count_for_line(1), Some(2));
        assert_eq!(map.line_for_row(3), Some(2));
    }

    #[test]
    fn edit_insert_delete_append_and_clear() {
        let mut map = WrapMap::new(cols(7.0), ["one", "two"]);
        map.apply_edit(1, 0, ["inserted line here"]);
        assert_eq!(map.line_count(), 3);
        assert_eq!(map.line_for_row(map.row_count() - 1), Some(2));
        map.apply_edit(0, 1, [] as [&str; 0]);
        assert_eq!(map.line_count(), 2);
        map.apply_edit(2, 0, ["tail"]);
        assert_eq!(map.line_byte_len(2), Some(4));
        map.apply_edit(0, 3, [] as [&str; 0]);
        assert_eq!(map.line_count(), 0);
        assert_eq!(map.row_count(), 0);
        map.apply_edit(0, 0, ["back"]);
        assert_eq!(map.row_count(), 1);
    }

    #[test]
    #[should_panic(expected = "out of bounds")]
    fn edit_out_of_bounds_panics() {
        let mut map = WrapMap::new(cols(7.0), ["one"]);
        map.apply_edit(1, 1, ["two"]);
    }

    #[test]
    fn sequential_edits_match_fresh_build() {
        let mut lines: Vec<String> = ["aaa bbb ccc", "dd ee", "fffffffff", ""]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut map = WrapMap::new(cols(5.0), lines.iter().map(String::as_str));
        let edits: Vec<(usize, usize, Vec<&str>)> = vec![
            (1, 1, vec!["dd ee ff gg"]),
            (0, 0, vec!["\tnew first line"]),
            (3, 2, vec!["joined neighbour line"]),
            (0, 1, vec![]),
            (2, 0, vec!["", "  indented wrapped neighbour words"]),
        ];
        for (first, removed, new) in edits {
            lines.splice(first..first + removed, new.iter().map(|s| s.to_string()));
            map.apply_edit(first, removed, new);
            let fresh = WrapMap::new(cols(5.0), lines.iter().map(String::as_str));
            assert_maps_equal(&map, &fresh);
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            assert_invariants(&map, &refs, true);
        }
    }

    #[test]
    fn edit_with_same_total_rows_but_new_distribution_matches_fresh_build() {
        // Removed lines wrap to [1, 2] rows and the replacements to
        // [2, 1]: same total row count, redistributed between the
        // lines. The following line's row offset must not move.
        let lines = ["aaa bbb", "aaa bbb ccc", "tail line here"];
        let mut map = WrapMap::new(cols(7.0), lines);
        assert_eq!(map.row_range_for_line(2), Some(3..6));
        let rows_before = map.row_count();
        map.apply_edit(0, 2, ["aaa bbb ccc", "aaa bbb"]);
        assert_eq!(map.row_count(), rows_before);
        assert_eq!(map.row_range_for_line(2), Some(3..6));
        assert_maps_equal(
            &map,
            &WrapMap::new(cols(7.0), ["aaa bbb ccc", "aaa bbb", "tail line here"]),
        );
        assert_invariants(&map, &["aaa bbb ccc", "aaa bbb", "tail line here"], true);
    }

    #[test]
    fn resize_and_rebuild_match_fresh_build() {
        let lines = ["aaa bbb ccc", "    dddd eeee ffff"];
        let mut map = WrapMap::new(cols(20.0), lines);
        assert_eq!(map.row_count(), 2);
        map.resize(7.0, lines);
        assert_maps_equal(&map, &WrapMap::new(cols(7.0), lines));
        map.rebuild_with(WrapConfig::new(7.0, ColumnWidth::new(2)), lines);
        assert_maps_equal(
            &map,
            &WrapMap::new(WrapConfig::new(7.0, ColumnWidth::new(2)), lines),
        );
    }

    #[test]
    fn line_terminators_are_stripped() {
        let map = WrapMap::new(cols(80.0), ["abc\n", "de\r\n", "fg\r"]);
        assert_eq!(map.line_byte_len(0), Some(3));
        assert_eq!(map.line_byte_len(1), Some(2));
        assert_eq!(ranges(&map, 2), vec![0..2]);
        assert_invariants(&map, &["abc\n", "de\r\n", "fg\r"], true);
    }

    #[test]
    fn monospace_pixel_widths_wrap_by_measure() {
        // 10 units per char, tab stops every 40: width 100 fits 10 chars.
        let config = WrapConfig::new(100.0, MonospaceWidth::new(10.0, 40.0));
        let segs = wrap_line("aaaa bbbb cccc", &config);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].byte_range, 0..10);
        assert_eq!(segs[0].width, 90.0);
        assert_eq!(segs[1].width, 40.0);
    }

    #[test]
    fn monospace_and_column_widths_use_grapheme_widths() {
        // Both built-in providers route through width::char_grapheme_width:
        // a wide scalar costs 2 columns, a combining mark costs 0.
        let mono = MonospaceWidth::new(10.0, 40.0);
        assert_eq!(mono.advance('a', 0.0), 10.0);
        assert_eq!(mono.advance('中', 0.0), 20.0);
        assert_eq!(mono.advance('\u{301}', 0.0), 0.0);
        assert_eq!(mono.advance('\0', 0.0), 0.0);
        assert_eq!(mono.width_of("a中e\u{301}", 0.0), 40.0);

        let cols = ColumnWidth::new(4);
        assert_eq!(cols.advance('a', 0.0), 1.0);
        assert_eq!(cols.advance('中', 0.0), 2.0);
        assert_eq!(cols.advance('\u{301}', 0.0), 0.0);
        assert_eq!(cols.width_of("a中b", 0.0), 4.0);
        // Consistency with the line-based column model for single-scalar
        // graphemes: wrapping counts the same columns display_columns does.
        assert_eq!(
            cols.width_of("中a中", 0.0),
            crate::width::display_columns("中a中", 4) as f64
        );
    }

    #[test]
    fn built_in_providers_measure_whole_clusters() {
        // Multi-scalar clusters measure as one glyph, matching
        // display_columns — not as the sum of their scalars.
        let cols = ColumnWidth::new(4);
        assert_eq!(cols.cluster_width_of("e\u{301}", 0.0), 1.0);
        assert_eq!(cols.cluster_width_of("\u{301}", 0.0), 0.0);
        assert_eq!(cols.width_of("e\u{301}x", 0.0), 2.0);
        assert_eq!(cols.width_of("👨‍👩‍👧‍👦", 0.0), 2.0);
        assert_eq!(cols.width_of("🇺🇸", 0.0), 2.0);
        assert_eq!(cols.width_of("👋🏽", 0.0), 2.0);
        let line = "a中e\u{301}👨‍👩‍👧‍👦🇺🇸b";
        assert_eq!(
            cols.width_of(line, 0.0),
            crate::width::display_columns(line, 4) as f64
        );

        let mono = MonospaceWidth::new(10.0, 40.0);
        assert_eq!(mono.cluster_width_of("e\u{301}", 0.0), 10.0);
        assert_eq!(mono.width_of("👨‍👩‍👧‍👦x", 0.0), 30.0);

        // Boxed/Arc/reference wrappers forward the cluster measurement
        // instead of falling back to per-scalar advance sums.
        let boxed: Box<dyn WidthProvider> = Box::new(ColumnWidth::new(4));
        assert_eq!(boxed.width_of("👨‍👩‍👧‍👦", 0.0), 2.0);
        let shared = std::sync::Arc::new(ColumnWidth::new(4));
        assert_eq!(shared.width_of("🇺🇸", 0.0), 2.0);
        let cols_ref = &cols;
        assert_eq!(cols_ref.width_of("e\u{301}", 0.0), 1.0);
    }

    #[test]
    fn wrap_never_splits_grapheme_clusters() {
        fn ranges_of(line: &str, width: f64) -> Vec<(Range<usize>, f64)> {
            let segs = wrap_line(line, &cols(width));
            segs.iter()
                .map(|s| (s.byte_range.clone(), s.width))
                .collect()
        }

        // Base + combining mark stay together on one row at width 1
        // (issue probe: previously the mark got its own row).
        assert_eq!(ranges_of("e\u{301}x", 1.0), vec![(0..3, 1.0), (3..4, 1.0)]);

        // ZWJ family emoji is one cluster of width 2: fits with `x` at
        // width 3, breaks whole at width 2 and width 1 (overflow row),
        // never mid-sequence.
        let family = "👨‍👩‍👧‍👦";
        let line = format!("{family}x");
        let fam_len = family.len();
        assert_eq!(ranges_of(&line, 3.0), vec![(0..line.len(), 3.0)]);
        assert_eq!(
            ranges_of(&line, 2.0),
            vec![(0..fam_len, 2.0), (fam_len..line.len(), 1.0)]
        );
        assert_eq!(
            ranges_of(&line, 1.0),
            vec![(0..fam_len, 2.0), (fam_len..line.len(), 1.0)]
        );

        // Regional-indicator flag likewise.
        let flag = "🇺🇸";
        let line = format!("{flag}x");
        assert_eq!(
            ranges_of(&line, 1.0),
            vec![(0..flag.len(), 2.0), (flag.len()..line.len(), 1.0)]
        );

        // A long word of clusters hard-breaks only between clusters.
        let line = format!("{family}{family}{family}");
        let segs = wrap_line(&line, &cols(3.0));
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].byte_range, 0..fam_len);
        assert_eq!(segs[2].byte_range.end, line.len());
        assert!(segs.iter().all(|s| s.width == 2.0));
    }

    #[test]
    fn custom_provider_supplies_measured_advances() {
        // Proportional provider: 'W' is wide, CJK double, space escapable
        // via the closure. Indent uses the provider too.
        let provider = CharWidth::new(
            |c: char| match c {
                'W' => 3.0,
                '中' => 2.0,
                _ => 1.0,
            },
            4.0,
        );
        let map = WrapMap::new(WrapConfig::new(6.0, provider), ["W中 aaaa bb"]);
        // "W中" = 5, +" aaaa" too wide -> break; "aaaa"(4) + " bb" = 7 > 6
        // -> break again.
        assert_eq!(map.row_count(), 3);
        let segs = map.segments_for_line(0).unwrap();
        assert_eq!(segs[0].width, 5.0);
        assert_eq!(segs[1].width, 4.0);
        assert_eq!(segs[2].width, 2.0);

        // The shell can also hand us a boxed trait object.
        let boxed: Box<dyn WidthProvider> = Box::new(ColumnWidth::new(4));
        let map = WrapMap::new(WrapConfig::new(3.0, boxed), ["abcdef"]);
        assert_eq!(map.row_count(), 2);
    }

    #[test]
    fn single_wider_than_row_char_overflows_but_progresses() {
        // Space=1, CJK=2 (custom); width 5, indent 4: each CJK char needs
        // its own overflowing continuation row.
        struct Wide;
        impl WidthProvider for Wide {
            fn advance(&self, ch: char, _at_x: f64) -> f64 {
                if ch == '中' {
                    2.0
                } else {
                    1.0
                }
            }
        }
        let map = WrapMap::new(WrapConfig::new(5.0, Wide), ["    中中"]);
        let segs = map.segments_for_line(0).unwrap();
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].byte_range, 0..4);
        assert_eq!(segs[0].width, 4.0);
        assert_eq!(segs[1].width, 6.0); // indent 4 + wide char 2 > width 5
        assert_eq!(segs[2].width, 6.0);
        assert_eq!(map.locate(0, 10), Some((2, 3))); // byte end: 4 + 3 + 3
    }

    #[test]
    fn degenerate_provider_advances_do_not_hang() {
        struct Degenerate;
        impl WidthProvider for Degenerate {
            fn advance(&self, ch: char, _at_x: f64) -> f64 {
                match ch {
                    'x' => f64::NAN,
                    'y' => -1.0,
                    'z' => f64::INFINITY,
                    _ => 1.0,
                }
            }
        }
        let segs = wrap_line("xyz abc", &WrapConfig::new(3.0, Degenerate));
        assert_eq!(segs.len(), 2);
    }

    #[test]
    fn provider_width_of_accounts_for_tabs() {
        let p = ColumnWidth::new(4);
        assert_eq!(p.width_of("a\tb", 0.0), 5.0);
        assert_eq!(p.width_of("\t", 3.0), 1.0);
        assert_eq!(p.space_width(), 1.0);
    }

    #[test]
    fn wrap_line_direct_empty_and_terminator_only_lines() {
        // Existing `wrap_line` tests use non-empty words; the empty and
        // terminator-only shapes still yield exactly one empty segment.
        for text in ["", "\n", "\r\n", "\r"] {
            let segs = wrap_line(text, &cols(3.0));
            assert_eq!(segs.len(), 1, "{text:?}");
            assert_eq!(segs[0].byte_range, 0..0, "{text:?}");
            assert_eq!(segs[0].width, 0.0, "{text:?}");
            assert_eq!(segs[0].byte_len(), 0, "{text:?}");
        }
        for text in ["abc\n", "abc\r\n", "abc\r"] {
            let segs = wrap_line(text, &cols(3.0));
            assert_eq!(segs.len(), 1, "{text:?}");
            assert_eq!(segs[0].byte_range, 0..3, "{text:?}");
            assert_eq!(segs[0].byte_len(), 3, "{text:?}");
        }
    }

    #[test]
    fn effective_width_and_provider_sanitizing_edges() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                WrapConfig::new(bad, ColumnWidth::new(4)).effective_width(),
                f64::INFINITY,
                "width {bad}"
            );
        }
        assert_eq!(
            WrapConfig::new(2.5, ColumnWidth::new(4)).effective_width(),
            2.5
        );
        assert_eq!(ColumnWidth::new(0).tab_width, 1);
        for bad in [
            MonospaceWidth::new(f64::NAN, f64::NAN),
            MonospaceWidth::new(-5.0, -1.0),
        ] {
            assert_eq!(bad.advance('a', 0.0), 0.0);
            assert_eq!(bad.advance('\t', 0.0), 0.0);
            assert_eq!(bad.cluster_width_of("\u{4e2d}", 0.0), 0.0);
            assert_eq!(bad.space_width(), 0.0);
        }
        // An invalid CharWidth tab width falls back to the closure's own
        // tab advance (documented on `CharWidth`).
        for tab_width in [f64::NAN, -2.0, 0.0, f64::INFINITY] {
            let provider = CharWidth::new(|ch: char| if ch == '\t' { 7.0 } else { 1.0 }, tab_width);
            assert_eq!(provider.advance('\t', 0.0), 7.0, "tab_width {tab_width}");
            assert_eq!(provider.advance('a', 0.0), 1.0);
        }
    }

    #[test]
    fn empty_wrap_map_answers_none_everywhere() {
        let map = WrapMap::new(cols(8.0), [] as [&str; 0]);
        assert_eq!(map.line_count(), 0);
        assert_eq!(map.row_count(), 0);
        assert_eq!(map.locate(0, 0), None);
        assert_eq!(map.segment(0), None);
        assert_eq!(map.line_for_row(0), None);
        assert_eq!(map.row_range_for_line(0), None);
        assert_eq!(map.row_count_for_line(0), None);
        assert_eq!(map.line_byte_len(0), None);
        assert_eq!(map.segments_for_line(0), None);
    }

    fn line_strategy() -> Gen<String> {
        gens::vec(
            gens::one_of(vec![
                gens::constant(" "),
                gens::constant("  "),
                gens::constant("\t"),
                gens::constant("a"),
                gens::constant("bb"),
                gens::constant("hello"),
                gens::constant("x_foo"),
                gens::constant("compute(input, 42);"),
                gens::constant("é"),
                gens::constant("中"),
                gens::constant("e\u{301}"),
                gens::constant("👨‍👩‍👧‍👦"),
                gens::constant("🇺🇸"),
                gens::constant("aaaaaaaa"),
            ]),
            0..14,
        )
        .map(|tokens| tokens.concat())
    }

    fn lines_strategy() -> Gen<Vec<String>> {
        gens::vec(line_strategy(), 0..12)
    }

    #[test]
    fn prop_partition_and_mapping() {
        property(
            gens::tuple((
                lines_strategy(),
                gens::usize_range(1..=20),
                gens::usize_range(2..=8),
                gens::bool(),
            )),
            |_cx, (lines, width, tab, preserve): (Vec<String>, usize, usize, bool)| {
                let config = WrapConfig::new(width as f64, ColumnWidth::new(tab))
                    .with_preserve_indent(preserve);
                let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                let map = WrapMap::new(config, refs.iter().copied());
                assert_invariants(&map, &refs, true);
            },
        )
        .example((vec!["\t".to_string()], 1usize, 2usize, false))
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn prop_incremental_edit_matches_rebuild() {
        property(
            gens::tuple((
                lines_strategy(),
                lines_strategy(),
                gens::usize_range(0..=7),
                gens::usize_range(0..=3),
                gens::usize_range(2..=20),
                gens::usize_range(2..=8),
            )),
            |_cx,
             (lines, replacement, first, removed, width, tab): (
                Vec<String>,
                Vec<String>,
                usize,
                usize,
                usize,
                usize,
            )| {
                let first = first.min(lines.len());
                let removed = removed.min(lines.len() - first);
                let mut mutated = lines.clone();
                mutated.splice(first..first + removed, replacement.clone());

                let mut map = WrapMap::new(
                    WrapConfig::new(width as f64, ColumnWidth::new(tab)),
                    lines.iter().map(String::as_str),
                );
                map.apply_edit(first, removed, replacement.iter().map(String::as_str));

                let fresh = WrapMap::new(
                    WrapConfig::new(width as f64, ColumnWidth::new(tab)),
                    mutated.iter().map(String::as_str),
                );
                assert_maps_equal(&map, &fresh);
                let refs: Vec<&str> = mutated.iter().map(String::as_str).collect();
                assert_invariants(&map, &refs, true);
            },
        )
        .example((
            vec!["\t".to_string()],
            Vec::<String>::new(),
            0usize,
            0usize,
            2usize,
            3usize,
        ))
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
