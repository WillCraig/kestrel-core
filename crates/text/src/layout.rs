//! Line layout: the [`Shaper`] trait, a monospace fallback shaper, an LRU
//! line-layout cache, and x <-> column hit-testing on laid-out lines.
//!
//! The iPad shell shapes text with CoreText behind [`Shaper`]; every other
//! platform (and every test) uses [`MonospaceShaper`]. Shaping is treated as
//! pure and comparatively expensive, so laid-out lines are cached by
//! content hash + font + size in [`LayoutCache`] and unchanged lines are
//! never reshaped within the cache's lifetime.
//!
//! # Coordinates
//!
//! * A *column* is a char index in the source line, matching `kestrel-buffer`'s
//!   char indexing. It is **not** a tab-expanded display column; use
//!   [`crate::display_columns`] for that.
//! * *x* is measured in points from the start of the line's visual extent
//!   (the pen starts at `0.0`), growing rightwards for LTR text.
//! * Clusters partition the shaped chars: every shaped char belongs to
//!   exactly one cluster, clusters are in increasing-x (visual) order, and
//!   each glyph knows its cluster. `x_for_column` / `column_for_x` snap
//!   positions *inside* a cluster to cluster boundaries (see
//!   [`LaidOutLine::column_for_x`]).
//!
//! # Line terminators
//!
//! Callers pass a line without its terminator (the buffer's line API can
//! include one; strip it before shaping). If a terminator (`\n`, `\r`, or
//! `\r\n`) is present anyway, the monospace shaper leaves it unshaped: it
//! belongs to no cluster, and column positions at or past it clamp to the
//! line width.
//!
//! # Example
//!
//! ```
//! use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper};
//!
//! let mut cache = LayoutCache::with_capacity(64);
//! let shaper = MonospaceShaper::new();
//! let font = FontKey::monospace();
//!
//! let line = cache.layout("let x = 1;", &font, 14.0, &shaper);
//! assert_eq!(line.column_for_x(line.x_for_column(4)), 4);
//! // The second layout of the same line is a cache hit.
//! let again = cache.layout("let x = 1;", &font, 14.0, &shaper);
//! assert!(cache.stats().hits >= 1);
//! assert!(std::sync::Arc::ptr_eq(&line, &again));
//! ```

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;

use crate::width::grapheme_width;

/// Default number of lines kept in a [`LayoutCache`].
///
/// 512 lines covers a 60-line viewport plus several screens of scrolling
/// history on either side, so scrolling back never reshapes.
pub const DEFAULT_LAYOUT_CACHE_CAPACITY: usize = 512;

/// Font size substituted when a caller passes a non-finite or non-positive
/// size. Layout runs on the frame path from pointer/keyboard state, so it
/// must degrade instead of panicking.
pub const DEFAULT_FONT_SIZE: f32 = 12.0;

/// Returns `size` if it is finite and positive, otherwise
/// [`DEFAULT_FONT_SIZE`].
pub fn sanitize_font_size(size: f32) -> f32 {
    if size.is_finite() && size > 0.0 {
        size
    } else {
        DEFAULT_FONT_SIZE
    }
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_bytes(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// FNV-1a-style content hash, mixed with the length so that trailing NULs
/// cannot alias shorter strings. Collision-safe by verification: the cache
/// compares the stored text before trusting a hash hit.
fn hash_content(content: &str) -> u64 {
    let bytes = content.as_bytes();
    let mut h = hash_bytes(FNV_OFFSET_BASIS, &(bytes.len() as u64).to_le_bytes());
    // Eight bytes at a time (#409): the layout cache rehashes every
    // visible line on every frame, and a byte-at-a-time FNV chain
    // pays one multiply latency per byte (~2 ms for a 60-row
    // viewport of 38 KiB lines). One FNV-prime multiply per u64
    // chunk keeps similar distribution at ~8x the scan speed;
    // verification on hits makes collisions a reshape, never wrong
    // glyphs.
    let mut chunk_start = 0usize;
    while chunk_start + 8 <= bytes.len() {
        let chunk: [u8; 8] = bytes[chunk_start..chunk_start + 8]
            .try_into()
            .expect("8-byte chunk");
        h ^= u64::from_le_bytes(chunk);
        h = h.wrapping_mul(FNV_PRIME);
        chunk_start += 8;
    }
    let tail = &bytes[chunk_start..];
    if !tail.is_empty() {
        let mut last = [0u8; 8];
        last[..tail.len()].copy_from_slice(tail);
        h ^= u64::from_le_bytes(last) ^ ((tail.len() as u64) << 56);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Final avalanche so similar lines land in different buckets.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

/// Identifies a font face (family, weight, slant) independent of size.
///
/// Size travels separately through the shaping API, mirroring CoreText where
/// a font descriptor is combined with a point size at shape time. Equality
/// and hashing cover every field, so `FontKey::monospace().with_italic(true)`
/// is a different cache entry from the upright face.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FontKey {
    // Arc so cloning a FontKey into a cache entry (once per layout
    // miss) is a refcount bump instead of a fresh String allocation.
    family: Arc<str>,
    weight: u16,
    italic: bool,
}

impl FontKey {
    /// A key for the generic monospace face (`"monospace"`, weight 400,
    /// upright). The monospace test shaper ignores the family; a CoreText
    /// implementation maps this to the platform monospace font.
    pub fn monospace() -> Self {
        Self::new("monospace")
    }

    /// A key for `family` at CSS-ish weight 400, upright.
    pub fn new(family: impl Into<String>) -> Self {
        Self {
            family: Arc::from(family.into().into_boxed_str()),
            weight: 400,
            italic: false,
        }
    }

    /// Sets the weight, clamped to `100..=900` (Thin..Black).
    pub fn with_weight(mut self, weight: u16) -> Self {
        self.weight = weight.clamp(100, 900);
        self
    }

    /// Sets or clears the italic slant.
    pub fn with_italic(mut self, italic: bool) -> Self {
        self.italic = italic;
        self
    }

    /// The font family name, e.g. `"Menlo"` or `"monospace"`.
    pub fn family(&self) -> &str {
        &self.family
    }

    /// The weight, in `100..=900`.
    pub fn weight(&self) -> u16 {
        self.weight
    }

    /// Whether this face is italic.
    pub fn is_italic(&self) -> bool {
        self.italic
    }

    /// 64-bit hash of every field, used inside the cache key. The full
    /// `FontKey` is stored alongside cache entries and compared on lookup,
    /// so a hash collision can only cost a reshape, never wrong glyphs.
    fn hash64(&self) -> u64 {
        let mut h = hash_bytes(FNV_OFFSET_BASIS, self.family.as_bytes());
        h = hash_bytes(h, &[0xff]);
        h = hash_bytes(h, &self.weight.to_le_bytes());
        h = hash_bytes(h, &[u8::from(self.italic)]);
        h ^= h >> 33;
        h
    }
}

impl Default for FontKey {
    fn default() -> Self {
        Self::monospace()
    }
}

/// Text direction of a glyph run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Left-to-right (the only direction the monospace shaper produces).
    Ltr,
    /// Right-to-left. Reserved for bidi-aware shapers (CoreText); the
    /// monospace fallback never emits it.
    Rtl,
}

/// Vertical font metrics at one size, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    /// Distance from the baseline to the top of the line box.
    pub ascent: f32,
    /// Distance from the baseline to the bottom of the line box.
    pub descent: f32,
}

impl FontMetrics {
    /// Metrics for `size` with no platform font to consult: ascent is 80% of
    /// the size and descent 20%, so [`Self::line_height`] equals `size`.
    /// Used as the [`Shaper`] default and by the monospace shaper.
    pub fn from_size(size: f32) -> Self {
        let size = sanitize_font_size(size);
        Self {
            ascent: size * 0.8,
            descent: size * 0.2,
        }
    }

    /// Total line-box height, `ascent + descent`.
    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent
    }
}

/// One shaped glyph. Glyphs are stored in visual (increasing-x) order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glyph {
    /// Index into [`LaidOutLine::clusters`] of the cluster this glyph
    /// belongs to.
    pub cluster_index: u32,
    /// Shaper-specific glyph identifier. For [`MonospaceShaper`] this is the
    /// Unicode scalar value of the cluster's first char (a stand-in ID);
    /// for CoreText it is the `CGGlyph`.
    pub glyph_id: u32,
    /// Pen x of the glyph's origin, in points from the line start.
    pub x: f32,
    /// Horizontal advance of this glyph, in points.
    pub advance: f32,
}

/// A maximal run of glyphs sharing font, size, and direction. The monospace
/// shaper emits at most one run per line; CoreText shapers emit one run per
/// font/style/direction change (e.g. emoji fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphRun {
    /// Char range of the source text covered by this run.
    pub char_range: Range<usize>,
    /// Byte range of the source text covered by this run.
    pub byte_range: Range<usize>,
    /// Range of glyphs in [`LaidOutLine::glyphs`].
    pub glyph_range: Range<usize>,
    /// Range of clusters in [`LaidOutLine::clusters`].
    pub cluster_range: Range<usize>,
    /// Direction of this run.
    pub direction: Direction,
}

/// A cluster: the source characters that shape together (a grapheme, a
/// ligature's inputs, a base + combining marks), with their visual extent.
#[derive(Debug, Clone, PartialEq)]
pub struct Cluster {
    /// Char range in the source line.
    pub char_range: Range<usize>,
    /// Byte range in the source line.
    pub byte_range: Range<usize>,
    /// x of the cluster's visual start, in points.
    pub x: f32,
    /// Total advance of the cluster (sum of its glyphs' advances).
    pub advance: f32,
}

/// One laid-out line: the shaped result of a single source line at one
/// font/size. Immutable; cache entries share it behind an [`Arc`].
#[derive(Debug, Clone, PartialEq)]
pub struct LaidOutLine {
    text: Arc<str>,
    runs: Vec<GlyphRun>,
    glyphs: Vec<Glyph>,
    clusters: Vec<Cluster>,
    width: f32,
    source_char_count: usize,
}

impl LaidOutLine {
    /// Builds a laid-out line from shaped parts. This is the constructor
    /// [`Shaper`] implementations use.
    ///
    /// Invariants the caller must uphold (checked; violations panic in
    /// every profile): every glyph's `cluster_index` is in bounds,
    /// cluster char/byte ranges are non-empty, and run ranges are in
    /// bounds. The width is derived as the maximum cluster end.
    /// Clusters should be in increasing-x order; hit-testing
    /// binary-searches them.
    ///
    /// # Panics
    ///
    /// Panics if any invariant above is violated. These are real
    /// `assert!`s, not `debug_assert!`s: a shaping bug must fail fast
    /// in release too, not silently corrupt hit-testing.
    pub fn from_parts(
        text: Arc<str>,
        runs: Vec<GlyphRun>,
        glyphs: Vec<Glyph>,
        clusters: Vec<Cluster>,
    ) -> Self {
        assert!(
            glyphs
                .iter()
                .all(|g| (g.cluster_index as usize) < clusters.len()),
            "glyph cluster_index out of bounds"
        );
        assert!(
            clusters
                .iter()
                .all(|c| c.char_range.start < c.char_range.end
                    && c.byte_range.start < c.byte_range.end),
            "cluster ranges must be non-empty"
        );
        assert!(
            runs.iter().all(|r| r.glyph_range.end <= glyphs.len()
                && r.cluster_range.end <= clusters.len()),
            "run ranges out of bounds"
        );
        let width = clusters
            .iter()
            .map(|c| c.x + c.advance)
            .fold(0.0f32, f32::max);
        let source_char_count = text.chars().count();
        Self {
            text,
            runs,
            glyphs,
            clusters,
            width,
            source_char_count,
        }
    }

    /// The source line this was shaped from (without any guarantee about a
    /// trailing terminator; see the module docs).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Total advance width of the line, in points.
    pub fn width(&self) -> f32 {
        self.width
    }

    /// Number of chars in the source line.
    pub fn source_char_count(&self) -> usize {
        self.source_char_count
    }

    /// Glyph runs, in visual order.
    pub fn runs(&self) -> &[GlyphRun] {
        &self.runs
    }

    /// All glyphs, in visual order.
    pub fn glyphs(&self) -> &[Glyph] {
        &self.glyphs
    }

    /// All clusters, in visual order.
    pub fn clusters(&self) -> &[Cluster] {
        &self.clusters
    }

    /// The x coordinate of the caret for char column `column`.
    ///
    /// Columns inside a cluster (e.g. between a base char and its combining
    /// mark) snap to the cluster's start edge; the cluster's end column
    /// maps to the next cluster's start (or the line width at the end).
    /// Out-of-range columns clamp: negative positions are impossible
    /// (`usize`), columns past the last shaped char return [`Self::width`].
    ///
    /// ```
    /// use kestrel_text::layout::{FontKey, MonospaceShaper, Shaper};
    /// let line = MonospaceShaper::new().shape("ab", &FontKey::monospace(), 10.0);
    /// assert_eq!(line.x_for_column(0), 0.0);
    /// assert_eq!(line.x_for_column(2), line.width());
    /// assert_eq!(line.x_for_column(99), line.width());
    /// ```
    pub fn x_for_column(&self, column: usize) -> f32 {
        let Some(last) = self.clusters.last() else {
            return 0.0;
        };
        if column >= last.char_range.end {
            return self.width;
        }
        // First cluster whose start is > column; the caret belongs to the
        // cluster before it. A cluster's start column and any interior
        // column snap to that cluster's start edge (end columns land on the
        // next cluster via the partition, and the final end returns width
        // above). Columns in a gap after a cluster (only possible for the
        // unshaped terminator chars) map to that cluster's end edge.
        let idx = self
            .clusters
            .partition_point(|c| c.char_range.start <= column);
        if idx == 0 {
            self.clusters[0].x
        } else {
            let cluster = &self.clusters[idx - 1];
            if column >= cluster.char_range.end {
                cluster.x + cluster.advance
            } else {
                cluster.x
            }
        }
    }

    /// The char column nearest to x-coordinate `x`.
    ///
    /// The cluster containing `x` contributes its start column when `x` is
    /// in its first half and its end column otherwise (ties go to the end,
    /// i.e. downstream affinity). x at or before the line start returns the
    /// first cluster's start column; x at or past [`Self::width`] returns
    /// the last cluster's end column. Zero-advance clusters own no x range
    /// and are skipped by the search. An empty line returns 0.
    ///
    /// ```
    /// use kestrel_text::layout::{FontKey, MonospaceShaper, Shaper};
    /// let line = MonospaceShaper::new().shape("ab", &FontKey::monospace(), 10.0);
    /// assert_eq!(line.column_for_x(-5.0), 0);
    /// assert_eq!(line.column_for_x(1_000.0), 2);
    /// ```
    pub fn column_for_x(&self, x: f32) -> usize {
        let Some(first) = self.clusters.first() else {
            return 0;
        };
        if x.partial_cmp(&first.x) != Some(std::cmp::Ordering::Greater) {
            // Covers x <= first.x and NaN (pointer input must never panic).
            return first.char_range.start;
        }
        if x >= self.width {
            return self.clusters.last().expect("non-empty").char_range.end;
        }
        // First cluster whose visual end is past x. Zero-advance clusters
        // end where they start, so x > their start skips them naturally.
        let idx = self.clusters.partition_point(|c| c.x + c.advance <= x);
        let Some(cluster) = self.clusters.get(idx) else {
            return self.clusters.last().expect("non-empty").char_range.end;
        };
        if cluster.advance <= 0.0 || x < cluster.x + cluster.advance * 0.5 {
            cluster.char_range.start
        } else {
            cluster.char_range.end
        }
    }

    /// Caret x for char column `column`; alias of [`Self::x_for_column`]
    /// reading from the caret's perspective.
    pub fn caret_x_for_column(&self, column: usize) -> f32 {
        self.x_for_column(column)
    }

    /// Char column nearest to x; alias of [`Self::column_for_x`].
    pub fn column_at_x(&self, x: f32) -> usize {
        self.column_for_x(x)
    }
}

/// Turns a source line into a [`LaidOutLine`].
///
/// Implementations must be pure functions of `(line, font, size)` and must
/// not panic on adversarial input (any valid UTF-8 line, any `f32` size):
/// shaping sits on the frame path fed by untrusted files and pointer state.
/// The returned clusters must be in increasing-x order with non-empty
/// char/byte ranges partitioning the shaped chars; see
/// [`LaidOutLine::from_parts`].
pub trait Shaper {
    /// Shapes `line` in `font` at point `size`.
    fn shape(&self, line: &str, font: &FontKey, size: f32) -> LaidOutLine;

    /// Vertical metrics of `font` at `size`. The default derives from the
    /// size alone; platform shapers override it with real font metrics.
    fn font_metrics(&self, _font: &FontKey, size: f32) -> FontMetrics {
        FontMetrics::from_size(size)
    }
}

/// A monospace shaper for tests, benches, and non-iOS platforms.
///
/// Every grapheme cluster advances by `size * char_width_ratio` per display
/// column: East Asian wide and emoji graphemes count 2 columns (via
/// [`grapheme_width`], the single width model shared with the wrap
/// providers), combining marks count 0 and merge into their base
/// cluster, and tabs advance to the next multiple of `tab_width` columns.
/// The `font` argument is accepted but ignored (any face is treated as the
/// monospace face); it still participates in cache keys, so different
/// `FontKey`s never alias.
///
/// ```
/// use kestrel_text::layout::{FontKey, MonospaceShaper, Shaper};
/// let shaper = MonospaceShaper::new();
/// let line = shaper.shape("a\tb", &FontKey::monospace(), 10.0);
/// // 'a' = 6pt, tab pads to column 4 = +18pt, 'b' = 6pt.
/// assert_eq!(line.width(), 30.0);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct MonospaceShaper {
    char_width_ratio: f32,
    tab_width: usize,
}

/// Default advance of one monospace column as a fraction of the font size.
/// SF Mono/Menlo advance is ≈0.6em.
pub const DEFAULT_CHAR_WIDTH_RATIO: f32 = 0.6;

/// Default tab stop width, in columns, for [`MonospaceShaper`].
pub const DEFAULT_TAB_WIDTH: usize = 4;

impl Default for MonospaceShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl MonospaceShaper {
    /// A shaper with ratio [`DEFAULT_CHAR_WIDTH_RATIO`] and tab stops every
    /// [`DEFAULT_TAB_WIDTH`] columns.
    pub fn new() -> Self {
        Self {
            char_width_ratio: DEFAULT_CHAR_WIDTH_RATIO,
            tab_width: DEFAULT_TAB_WIDTH,
        }
    }

    /// Sets the per-column advance as a fraction of the font size.
    /// Non-finite or non-positive ratios fall back to
    /// [`DEFAULT_CHAR_WIDTH_RATIO`].
    pub fn with_char_width_ratio(mut self, ratio: f32) -> Self {
        self.char_width_ratio = if ratio.is_finite() && ratio > 0.0 {
            ratio
        } else {
            DEFAULT_CHAR_WIDTH_RATIO
        };
        self
    }

    /// Sets the tab stop width in columns (minimum 1).
    pub fn with_tab_width(mut self, tab_width: usize) -> Self {
        self.tab_width = tab_width.max(1);
        self
    }

    /// Advance of one display column at `size`, in points.
    pub fn char_advance(&self, size: f32) -> f32 {
        sanitize_font_size(size) * self.char_width_ratio
    }

    /// The configured char-width ratio.
    pub fn char_width_ratio(&self) -> f32 {
        self.char_width_ratio
    }

    /// The configured tab stop width, in columns.
    pub fn tab_width(&self) -> usize {
        self.tab_width
    }

    /// ASCII fast path for [`Shaper::shape`]: one cluster per byte,
    /// with the same terminator/tab/zero-width handling as the
    /// grapheme path. Most source lines are ASCII, and skipping
    /// grapheme segmentation plus per-grapheme width lookups is
    /// several times cheaper than the generic path.
    fn shape_ascii(&self, line: &str, size: f32) -> LaidOutLine {
        let char_advance = self.char_advance(size);
        let bytes = line.as_bytes();
        // One cluster per byte is the upper bound.
        let mut clusters: Vec<Cluster> = Vec::with_capacity(bytes.len());
        let mut glyphs: Vec<Glyph> = Vec::with_capacity(bytes.len());
        let mut x = 0.0f32;
        let mut columns = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\r' || b == b'\n' {
                // Terminator: left unshaped (a CRLF pair is one
                // grapheme, so both bytes are skipped together).
                i += if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                continue;
            }
            if b == b'\t' {
                let tab_cols = self.tab_width - columns % self.tab_width;
                let advance = tab_cols as f32 * char_advance;
                push_cluster(
                    &mut clusters,
                    &mut glyphs,
                    i..i + 1,
                    i..i + 1,
                    x,
                    advance,
                    b as u32,
                );
                x += advance;
                columns += tab_cols;
                i += 1;
                continue;
            }
            if (0x20..0x7e).contains(&b) {
                push_cluster(
                    &mut clusters,
                    &mut glyphs,
                    i..i + 1,
                    i..i + 1,
                    x,
                    char_advance,
                    b as u32,
                );
                x += char_advance;
                columns += 1;
                i += 1;
                continue;
            }
            // Remaining ASCII controls (including DEL) and '~':
            // measure with grapheme_width exactly like the generic
            // path (controls are 0 there; raw unicode-width says 1,
            // which made shaping depend on unrelated non-ASCII
            // chars — #837), then fold zero-width clusters into
            // the previous one like the generic path.
            let w = grapheme_width(&line[i..i + 1]);
            if w == 0 {
                if let Some(last) = clusters.last_mut() {
                    last.char_range.end = i + 1;
                    last.byte_range.end = i + 1;
                } else {
                    push_cluster(
                        &mut clusters,
                        &mut glyphs,
                        i..i + 1,
                        i..i + 1,
                        x,
                        0.0,
                        b as u32,
                    );
                }
            } else {
                let advance = w as f32 * char_advance;
                push_cluster(
                    &mut clusters,
                    &mut glyphs,
                    i..i + 1,
                    i..i + 1,
                    x,
                    advance,
                    b as u32,
                );
                x += advance;
                columns += w;
            }
            i += 1;
        }

        let runs = match clusters.last() {
            None => Vec::new(),
            Some(last) => vec![GlyphRun {
                char_range: 0..last.char_range.end,
                byte_range: 0..last.byte_range.end,
                glyph_range: 0..glyphs.len(),
                cluster_range: 0..clusters.len(),
                direction: Direction::Ltr,
            }],
        };
        LaidOutLine::from_parts(Arc::from(line), runs, glyphs, clusters)
    }
}

fn push_cluster(
    clusters: &mut Vec<Cluster>,
    glyphs: &mut Vec<Glyph>,
    char_range: Range<usize>,
    byte_range: Range<usize>,
    x: f32,
    advance: f32,
    glyph_id: u32,
) {
    let cluster_index = clusters.len() as u32;
    clusters.push(Cluster {
        char_range,
        byte_range,
        x,
        advance,
    });
    glyphs.push(Glyph {
        cluster_index,
        glyph_id,
        x,
        advance,
    });
}

impl Shaper for MonospaceShaper {
    fn shape(&self, line: &str, _font: &FontKey, size: f32) -> LaidOutLine {
        if line.is_ascii() {
            return self.shape_ascii(line, size);
        }
        let char_advance = self.char_advance(size);
        let mut clusters: Vec<Cluster> = Vec::new();
        let mut glyphs: Vec<Glyph> = Vec::new();
        let mut x = 0.0f32;
        let mut columns = 0usize;
        let mut char_idx = 0usize;

        for (byte_idx, grapheme) in line.grapheme_indices(true) {
            let char_count = grapheme.chars().count();
            let char_end = char_idx + char_count;
            let byte_end = byte_idx + grapheme.len();
            if grapheme.chars().all(|c| c == '\n' || c == '\r') {
                // Terminator: left unshaped (see module docs).
                char_idx = char_end;
                continue;
            }
            let glyph_id = grapheme.chars().next().map_or(0, |c| c as u32);
            if grapheme == "\t" {
                let tab_cols = self.tab_width - columns % self.tab_width;
                let advance = tab_cols as f32 * char_advance;
                push_cluster(
                    &mut clusters,
                    &mut glyphs,
                    char_idx..char_end,
                    byte_idx..byte_end,
                    x,
                    advance,
                    glyph_id,
                );
                x += advance;
                columns += tab_cols;
            } else {
                let width_cols = grapheme_width(grapheme);
                if width_cols == 0 {
                    if let Some(last) = clusters.last_mut() {
                        // Zero-width cluster (stray combining mark, ZWJ
                        // fragment, control): fold into the previous one.
                        last.char_range.end = char_end;
                        last.byte_range.end = byte_end;
                    } else {
                        push_cluster(
                            &mut clusters,
                            &mut glyphs,
                            char_idx..char_end,
                            byte_idx..byte_end,
                            x,
                            0.0,
                            glyph_id,
                        );
                    }
                } else {
                    let advance = width_cols as f32 * char_advance;
                    push_cluster(
                        &mut clusters,
                        &mut glyphs,
                        char_idx..char_end,
                        byte_idx..byte_end,
                        x,
                        advance,
                        glyph_id,
                    );
                    x += advance;
                    columns += width_cols;
                }
            }
            char_idx = char_end;
        }

        let runs = match clusters.last() {
            None => Vec::new(),
            Some(last) => vec![GlyphRun {
                char_range: 0..last.char_range.end,
                byte_range: 0..last.byte_range.end,
                glyph_range: 0..glyphs.len(),
                cluster_range: 0..clusters.len(),
                direction: Direction::Ltr,
            }],
        };

        LaidOutLine::from_parts(Arc::from(line), runs, glyphs, clusters)
    }
}

/// Lifetime counters for a [`LayoutCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Layouts served from the cache without shaping.
    pub hits: u64,
    /// Layouts that required shaping (including hash-collision replacements
    /// and every layout while capacity is 0).
    pub misses: u64,
    /// Entries evicted to make room (LRU tail, or `resize` shrink).
    pub evictions: u64,
}

impl CacheStats {
    /// Total lookups (`hits + misses`).
    pub fn total(&self) -> u64 {
        self.hits + self.misses
    }

    /// Fraction of lookups that hit, in `0.0..=1.0`; 0.0 before any lookup.
    pub fn hit_rate(&self) -> f64 {
        let total = self.total();
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

/// Map key: exactly the AC's `(content hash, font, size)` triple — font via
/// its 64-bit hash, size via sanitized `f32` bits. Stored entries keep the
/// full font and laid-out text for collision verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    content_hash: u64,
    font_hash: u64,
    size_bits: u32,
}

struct Entry {
    key: CacheKey,
    font: FontKey,
    line: Arc<LaidOutLine>,
    prev: Option<u32>,
    next: Option<u32>,
}

/// Bounded LRU cache of laid-out lines, keyed by (content hash, font, size).
///
/// Lookups are O(1) average (hash of the line + map probe + intrusive
/// doubly-linked LRU list via slab indices); eviction is O(1). The cache is
/// designed for the core foreground thread: methods take `&mut self`, so no
/// locking is needed on the frame path. Capacity 0 disables caching (every
/// layout shapes fresh and counts as a miss).
///
/// ```
/// use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper};
/// let mut cache = LayoutCache::with_capacity(2);
/// let shaper = MonospaceShaper::new();
/// let font = FontKey::monospace();
/// cache.layout("a", &font, 12.0, &shaper);
/// cache.layout("a", &font, 12.0, &shaper);
/// assert_eq!(cache.stats().hits, 1);
/// assert_eq!(cache.stats().misses, 1);
/// ```
pub struct LayoutCache {
    map: HashMap<CacheKey, u32>,
    slab: Vec<Option<Entry>>,
    free: Vec<u32>,
    head: Option<u32>,
    tail: Option<u32>,
    capacity: usize,
    stats: CacheStats,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_LAYOUT_CACHE_CAPACITY)
    }
}

impl LayoutCache {
    /// A cache holding up to [`DEFAULT_LAYOUT_CACHE_CAPACITY`] lines.
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache holding up to `capacity` lines; 0 disables caching.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            // Cap the preallocation so a stray huge capacity cannot OOM.
            map: HashMap::with_capacity(capacity.min(4096)),
            slab: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            capacity,
            stats: CacheStats::default(),
        }
    }

    /// Maximum number of cached lines.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of lines currently cached.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache holds no lines.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Lifetime hit/miss/eviction counters. `clear` does not reset them;
    /// call [`Self::reset_stats`] for that.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Zeroes the hit/miss/eviction counters, keeping all entries.
    pub fn reset_stats(&mut self) {
        self.stats = CacheStats::default();
    }

    /// Drops every entry (e.g. on theme/font change). Stats are preserved.
    pub fn clear(&mut self) {
        self.map.clear();
        self.slab.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
    }

    /// Changes the capacity, evicting least-recently-used entries until the
    /// cache fits. Growing never evicts.
    pub fn resize(&mut self, new_capacity: usize) {
        self.capacity = new_capacity;
        while self.len() > self.capacity {
            self.evict_lru();
        }
    }

    /// Lays out `line` in `font` at `size` with `shaper`, reusing the cached
    /// [`LaidOutLine`] when the same (content, font, size) was laid out
    /// before. The returned `Arc` is shared with the cache, so hits are
    /// allocation-free apart from hashing the line.
    pub fn layout(
        &mut self,
        line: &str,
        font: &FontKey,
        size: f32,
        shaper: &dyn Shaper,
    ) -> Arc<LaidOutLine> {
        let size = sanitize_font_size(size);
        let key = CacheKey {
            content_hash: hash_content(line),
            font_hash: font.hash64(),
            size_bits: size.to_bits(),
        };
        if self.capacity > 0 {
            if let Some(&idx) = self.map.get(&key) {
                let verified = self.slab[idx as usize]
                    .as_ref()
                    .is_some_and(|e| e.font == *font && e.line.text() == line);
                if verified {
                    self.stats.hits += 1;
                    self.move_to_front(idx);
                    return self.slab[idx as usize]
                        .as_ref()
                        .expect("verified entry")
                        .line
                        .clone();
                }
                // Hash collision (or stale slot): drop the entry and shape
                // fresh below. Counted as a miss, not an eviction.
                self.remove_entry(idx);
            }
        }
        self.stats.misses += 1;
        let shaped = Arc::new(shaper.shape(line, font, size));
        if self.capacity > 0 {
            self.insert(key, font.clone(), shaped.clone());
        }
        shaped
    }

    /// Lays out a viewport's worth of lines, in order. This is the frame
    /// path's entry point: unchanged lines are cache hits.
    pub fn layout_lines(
        &mut self,
        lines: &[&str],
        font: &FontKey,
        size: f32,
        shaper: &dyn Shaper,
    ) -> Vec<Arc<LaidOutLine>> {
        lines
            .iter()
            .map(|line| self.layout(line, font, size, shaper))
            .collect()
    }

    fn alloc_slot(&mut self) -> u32 {
        if let Some(idx) = self.free.pop() {
            idx
        } else {
            self.slab.push(None);
            (self.slab.len() - 1) as u32
        }
    }

    /// Unlinks `idx` from the LRU list (head/tail/neighbours), leaving its
    /// `prev`/`next` cleared. The entry itself stays in the slab.
    fn unlink(&mut self, idx: u32) {
        let (prev, next) = self.slab[idx as usize]
            .as_ref()
            .map_or((None, None), |e| (e.prev, e.next));
        if let Some(p) = prev {
            if let Some(entry) = self.slab[p as usize].as_mut() {
                entry.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(entry) = self.slab[n as usize].as_mut() {
                entry.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(entry) = self.slab[idx as usize].as_mut() {
            entry.prev = None;
            entry.next = None;
        }
    }

    /// Links `idx` at the head (most-recently-used end).
    fn push_front(&mut self, idx: u32) {
        let old_head = self.head;
        if let Some(entry) = self.slab[idx as usize].as_mut() {
            entry.prev = None;
            entry.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(entry) = self.slab[h as usize].as_mut() {
                entry.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: u32) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    /// Removes entry `idx` from map and list, freeing its slab slot.
    /// Does not count as an eviction; callers that evict for capacity
    /// increment the counter themselves.
    fn remove_entry(&mut self, idx: u32) {
        if self.slab[idx as usize].is_none() {
            return;
        }
        self.unlink(idx);
        if let Some(entry) = self.slab[idx as usize].take() {
            self.map.remove(&entry.key);
        }
        self.free.push(idx);
    }

    fn evict_lru(&mut self) {
        if let Some(tail) = self.tail {
            self.remove_entry(tail);
            self.stats.evictions += 1;
        }
    }

    fn insert(&mut self, key: CacheKey, font: FontKey, line: Arc<LaidOutLine>) {
        while self.len() >= self.capacity {
            // capacity > 0 here (guarded by callers), and len() >= capacity
            // implies a tail exists.
            let before = self.len();
            self.evict_lru();
            if self.len() == before {
                break;
            }
        }
        let idx = self.alloc_slot();
        self.slab[idx as usize] = Some(Entry {
            key,
            font,
            line,
            prev: None,
            next: None,
        });
        self.map.insert(key, idx);
        self.push_front(idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono() -> FontKey {
        FontKey::monospace()
    }

    fn shape(line: &str, size: f32) -> LaidOutLine {
        MonospaceShaper::new().shape(line, &mono(), size)
    }

    #[test]
    fn control_chars_agree_between_ascii_and_grapheme_paths() {
        // #837: BEL must fold into the previous cluster on both
        // paths; '~' (which shares the fallback branch) keeps a cell.
        let ascii = shape("a\u{7}b", 10.0);
        assert_eq!(ascii.clusters().len(), 2);
        assert_eq!(ascii.clusters()[0].char_range, 0..2);
        assert_eq!(ascii.width(), 12.0);
        let tilde = shape("a~b", 10.0);
        assert_eq!(tilde.clusters().len(), 3);
        assert_eq!(tilde.width(), 18.0);
    }

    #[test]
    fn monospace_ascii_advances() {
        let line = shape("abc", 10.0);
        assert_eq!(line.text(), "abc");
        assert_eq!(line.width(), 18.0);
        assert_eq!(line.source_char_count(), 3);
        assert_eq!(line.clusters().len(), 3);
        assert_eq!(line.glyphs().len(), 3);
        assert_eq!(line.runs().len(), 1);
        assert_eq!(line.runs()[0].char_range, 0..3);
        assert_eq!(line.runs()[0].byte_range, 0..3);
        assert_eq!(line.clusters()[1].char_range, 1..2);
        assert_eq!(line.clusters()[1].byte_range, 1..2);
        assert_eq!(line.clusters()[1].x, 6.0);
        assert_eq!(line.glyphs()[1].cluster_index, 1);
        assert_eq!(line.glyphs()[1].glyph_id, 'b' as u32);
        assert_eq!(line.glyphs()[1].advance, 6.0);
    }

    #[test]
    fn empty_line() {
        let line = shape("", 10.0);
        assert_eq!(line.width(), 0.0);
        assert!(line.clusters().is_empty());
        assert!(line.glyphs().is_empty());
        assert!(line.runs().is_empty());
        assert_eq!(line.x_for_column(0), 0.0);
        assert_eq!(line.column_for_x(42.0), 0);
        assert_eq!(line.column_for_x(f32::NAN), 0);
    }

    #[test]
    fn tabs_advance_to_next_stop() {
        let line = shape("\tx", 10.0);
        // Tab: columns 0->4 (24pt), x at 24, total 30.
        assert_eq!(line.clusters()[0].advance, 24.0);
        assert_eq!(line.clusters()[1].x, 24.0);
        assert_eq!(line.width(), 30.0);
        assert_eq!(line.x_for_column(1), 24.0);

        let line = shape("ab\t", 10.0);
        // Columns 0,1 then tab pads 2->4 (+12pt).
        assert_eq!(line.width(), 24.0);
        assert_eq!(line.x_for_column(2), 12.0);
        assert_eq!(line.x_for_column(3), 24.0);

        let no_tab = MonospaceShaper::new().with_tab_width(1);
        let line = no_tab.shape("a\tb", &mono(), 10.0);
        assert_eq!(line.width(), 18.0);
    }

    #[test]
    fn wide_and_emoji_graphemes_take_two_columns() {
        let line = shape("a\u{4e2d}b", 10.0); // a, CJK, b
        assert_eq!(line.clusters().len(), 3);
        assert_eq!(line.clusters()[1].advance, 12.0);
        assert_eq!(line.width(), 24.0);
        // Byte ranges track UTF-8, char ranges track chars.
        assert_eq!(line.clusters()[1].byte_range, 1..4);
        assert_eq!(line.clusters()[1].char_range, 1..2);
        assert_eq!(line.clusters()[2].byte_range, 4..5);

        let line = shape("\u{1f600}x", 10.0); // emoji, x
        assert_eq!(line.clusters().len(), 2);
        assert_eq!(line.width(), 18.0);
    }

    #[test]
    fn combining_marks_merge_into_base_cluster() {
        let line = shape("e\u{301}x", 10.0); // e + combining acute, x
        assert_eq!(line.clusters().len(), 2);
        assert_eq!(line.clusters()[0].char_range, 0..2);
        assert_eq!(line.clusters()[0].byte_range, 0..3);
        assert_eq!(line.width(), 12.0);
        // Interior column snaps to the cluster start.
        assert_eq!(line.x_for_column(1), 0.0);
        assert_eq!(line.x_for_column(2), 6.0);

        // ZWJ emoji sequence is one grapheme, two columns wide.
        let line = shape("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 10.0);
        assert_eq!(line.clusters().len(), 1);
        assert_eq!(line.clusters()[0].char_range, 0..5);
        assert_eq!(line.width(), 12.0);
    }

    #[test]
    fn leading_combining_mark_is_zero_width() {
        let line = shape("\u{301}a", 10.0);
        assert_eq!(line.width(), 6.0);
        assert_eq!(line.clusters().len(), 2);
        assert_eq!(line.clusters()[0].advance, 0.0);
        assert_eq!(line.column_for_x(0.0), 0);
        assert_eq!(line.x_for_column(1), 0.0);
        assert_eq!(line.x_for_column(2), 6.0);
    }

    #[test]
    fn terminators_are_unshaped() {
        let line = shape("ab\n", 10.0);
        assert_eq!(line.clusters().len(), 2);
        assert_eq!(line.width(), 12.0);
        // The terminator column maps to the end edge of the last cluster.
        assert_eq!(line.x_for_column(2), 12.0);
        assert_eq!(line.x_for_column(99), 12.0);

        let line = shape("ab\r\ncd", 10.0);
        assert_eq!(line.clusters().len(), 4);
        assert_eq!(line.clusters()[2].char_range, 4..5);
        assert_eq!(line.width(), 24.0);
    }

    #[test]
    fn invalid_sizes_sanitize_instead_of_panicking() {
        for bad in [0.0, -3.0, f32::NAN, f32::INFINITY] {
            let line = shape("ab", bad);
            let expected = 2.0 * DEFAULT_FONT_SIZE * DEFAULT_CHAR_WIDTH_RATIO;
            assert!((line.width() - expected).abs() < 1e-4, "size {bad}");
            assert_eq!(sanitize_font_size(bad), DEFAULT_FONT_SIZE);
        }
        assert_eq!(sanitize_font_size(14.5), 14.5);
    }

    #[test]
    fn shaper_is_object_safe_and_reports_metrics() {
        let shaper: &dyn Shaper = &MonospaceShaper::new();
        let line = shaper.shape("hi", &mono(), 20.0);
        assert_eq!(line.width(), 24.0);
        let m = shaper.font_metrics(&mono(), 20.0);
        assert_eq!(m.ascent, 16.0);
        assert_eq!(m.descent, 4.0);
        assert_eq!(m.line_height(), 20.0);
        assert_eq!(
            FontMetrics::from_size(f32::NAN).line_height(),
            DEFAULT_FONT_SIZE
        );
    }

    #[test]
    fn hit_testing_boundaries_and_midpoints() {
        let line = shape("ab", 10.0); // 6pt per char
        assert_eq!(line.x_for_column(0), 0.0);
        assert_eq!(line.x_for_column(1), 6.0);
        assert_eq!(line.x_for_column(2), 12.0);
        assert_eq!(line.column_for_x(-100.0), 0);
        assert_eq!(line.column_for_x(0.0), 0);
        assert_eq!(line.column_for_x(2.9), 0); // first half of 'a'
        assert_eq!(line.column_for_x(3.0), 1); // tie goes downstream
        assert_eq!(line.column_for_x(6.0), 1);
        assert_eq!(line.column_for_x(9.1), 2);
        assert_eq!(line.column_for_x(12.0), 2);
        assert_eq!(line.column_for_x(1_000.0), 2);
        assert_eq!(line.column_for_x(f32::NAN), 0);
        // Tab: midpoint splits the tab's span.
        let line = shape("\tx", 10.0);
        assert_eq!(line.column_for_x(11.0), 0);
        assert_eq!(line.column_for_x(13.0), 1);
    }

    #[test]
    fn hit_testing_roundtrips_at_every_caret_boundary() {
        for text in ["", "a", "hello world", "a\tbb\ncc", "  indented();"] {
            let line = shape(text, 13.0);
            for cluster in line.clusters() {
                let x = line.x_for_column(cluster.char_range.start);
                assert_eq!(line.column_for_x(x), cluster.char_range.start, "{text:?}");
            }
            let end = line.x_for_column(line.source_char_count());
            assert_eq!(end, line.width(), "{text:?}");
            assert_eq!(
                line.column_for_x(end),
                line.clusters().last().map_or(0, |c| c.char_range.end),
                "{text:?}"
            );
        }
    }

    #[test]
    fn cache_hit_miss_and_key_dimensions() {
        let shaper = MonospaceShaper::new();
        let mut cache = LayoutCache::with_capacity(16);
        let a1 = cache.layout("hello", &mono(), 12.0, &shaper);
        let a2 = cache.layout("hello", &mono(), 12.0, &shaper);
        assert!(Arc::ptr_eq(&a1, &a2));
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().hits, 1);

        // Different size, font, and content are all misses.
        cache.layout("hello", &mono(), 13.0, &shaper);
        cache.layout("hello", &mono().with_weight(700), 12.0, &shaper);
        cache.layout("hello", &mono().with_italic(true), 12.0, &shaper);
        let other = FontKey::new("Menlo");
        cache.layout("hello", &other, 12.0, &shaper);
        cache.layout("hellp", &mono(), 12.0, &shaper);
        assert_eq!(cache.stats().misses, 6);
        assert_eq!(cache.len(), 6);
        assert!((cache.stats().hit_rate() - 1.0 / 7.0).abs() < 1e-12);

        // Invalid size sanitizes to the default-size entry, which is
        // already cached above, so it hits rather than reshaping.
        cache.layout("hello", &mono(), f32::NAN, &shaper);
        assert_eq!(cache.stats().misses, 6);
        assert_eq!(cache.stats().hits, 2);
        cache.layout("hello", &mono(), DEFAULT_FONT_SIZE, &shaper);
        assert_eq!(cache.stats().hits, 3);
    }

    #[test]
    fn cache_lru_evicts_least_recently_used() {
        let shaper = MonospaceShaper::new();
        let mut cache = LayoutCache::with_capacity(2);
        cache.layout("a", &mono(), 12.0, &shaper); // miss
        cache.layout("b", &mono(), 12.0, &shaper); // miss
        cache.layout("a", &mono(), 12.0, &shaper); // hit: a is MRU, b is LRU
        cache.layout("c", &mono(), 12.0, &shaper); // miss: evicts b
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.stats().evictions, 1);
        cache.layout("a", &mono(), 12.0, &shaper); // still a hit
        cache.layout("b", &mono(), 12.0, &shaper); // was evicted: miss
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().misses, 4);
    }

    #[test]
    fn cache_capacity_zero_disables_and_resize_evicts() {
        let shaper = MonospaceShaper::new();
        let mut cache = LayoutCache::with_capacity(0);
        let one = cache.layout("a", &mono(), 12.0, &shaper);
        let two = cache.layout("a", &mono(), 12.0, &shaper);
        assert!(!Arc::ptr_eq(&one, &two));
        assert_eq!(cache.stats().misses, 2);
        assert!(cache.is_empty());

        let mut cache = LayoutCache::with_capacity(4);
        for s in ["a", "b", "c", "d"] {
            cache.layout(s, &mono(), 12.0, &shaper);
        }
        cache.layout("a", &mono(), 12.0, &shaper); // a MRU; b now LRU
        cache.resize(2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.stats().evictions, 2);
        cache.layout("a", &mono(), 12.0, &shaper); // hit
        cache.layout("b", &mono(), 12.0, &shaper); // evicted: miss
        cache.resize(0);
        assert!(cache.is_empty());
    }

    #[test]
    fn cache_clear_keeps_stats_and_reset_stats_zeroes() {
        let shaper = MonospaceShaper::new();
        let mut cache = LayoutCache::with_capacity(8);
        cache.layout("x", &mono(), 12.0, &shaper);
        cache.layout("x", &mono(), 12.0, &shaper);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.stats().hits, 1);
        cache.layout("x", &mono(), 12.0, &shaper);
        assert_eq!(cache.stats().misses, 2);
        cache.reset_stats();
        assert_eq!(cache.stats(), CacheStats::default());
        assert_eq!(cache.stats().hit_rate(), 0.0);
    }

    #[test]
    fn layout_lines_viewport_cold_then_warm() {
        let shaper = MonospaceShaper::new();
        let owned: Vec<String> = (0..60)
            .map(|i| format!("    let value_{i} = compute(input, 42);"))
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut cache = LayoutCache::with_capacity(512);
        let cold = cache.layout_lines(&refs, &mono(), 14.0, &shaper);
        assert_eq!(cold.len(), 60);
        assert_eq!(cache.stats().misses, 60);
        assert_eq!(cache.stats().hits, 0);
        let misses = cache.stats().misses;
        let warm = cache.layout_lines(&refs, &mono(), 14.0, &shaper);
        assert_eq!(cache.stats().misses, misses);
        assert_eq!(cache.stats().hits, 60);
        for (a, b) in cold.iter().zip(&warm) {
            assert!(Arc::ptr_eq(a, b));
        }
    }

    #[test]
    fn font_key_fields_and_clamping() {
        let f = FontKey::new("Menlo").with_weight(20).with_italic(true);
        assert_eq!(f.family(), "Menlo");
        assert_eq!(f.weight(), 100);
        assert!(f.is_italic());
        assert_eq!(FontKey::default(), FontKey::monospace());
        assert_ne!(FontKey::monospace(), FontKey::monospace().with_weight(700));
        assert_eq!(MonospaceShaper::new().with_tab_width(0).tab_width(), 1);
        assert_eq!(
            MonospaceShaper::new()
                .with_char_width_ratio(0.0)
                .char_width_ratio(),
            DEFAULT_CHAR_WIDTH_RATIO
        );
    }

    #[test]
    #[should_panic(expected = "glyph cluster_index out of bounds")]
    fn from_parts_rejects_out_of_bounds_glyph_cluster() {
        let glyphs = vec![Glyph {
            cluster_index: 9,
            glyph_id: 65,
            x: 0.0,
            advance: 6.0,
        }];
        let _ = LaidOutLine::from_parts(Arc::from("a"), Vec::new(), glyphs, Vec::new());
    }

    #[test]
    #[should_panic(expected = "cluster ranges must be non-empty")]
    fn from_parts_rejects_empty_cluster_range() {
        let clusters = vec![Cluster {
            char_range: 0..0,
            byte_range: 0..0,
            x: 0.0,
            advance: 6.0,
        }];
        let _ = LaidOutLine::from_parts(Arc::from("a"), Vec::new(), Vec::new(), clusters);
    }

    #[test]
    #[should_panic(expected = "run ranges out of bounds")]
    fn from_parts_rejects_out_of_bounds_run_range() {
        let runs = vec![GlyphRun {
            char_range: 0..1,
            byte_range: 0..1,
            glyph_range: 0..1,
            cluster_range: 0..0,
            direction: Direction::Ltr,
        }];
        let _ = LaidOutLine::from_parts(Arc::from("a"), runs, Vec::new(), Vec::new());
    }

    #[test]
    fn hit_test_aliases_match_primary_apis() {
        // `caret_x_for_column` / `column_at_x` are documented aliases; no
        // existing test calls them. Exercise infinities and empty lines too.
        for text in ["", "a\u{4e2d}b"] {
            let line = shape(text, 10.0);
            for col in [0usize, 1, 2, 3, 99] {
                assert_eq!(
                    line.caret_x_for_column(col),
                    line.x_for_column(col),
                    "{text:?} col {col}"
                );
            }
            for x in [
                -5.0f32,
                0.0,
                3.0,
                6.0,
                100.0,
                f32::NAN,
                f32::INFINITY,
                f32::NEG_INFINITY,
            ] {
                assert_eq!(line.column_at_x(x), line.column_for_x(x), "{text:?} x {x}");
            }
        }
    }

    #[test]
    fn sanitize_and_ratio_fall_back_for_negative_infinity_and_signed_zero() {
        assert_eq!(sanitize_font_size(f32::NEG_INFINITY), DEFAULT_FONT_SIZE);
        assert_eq!(sanitize_font_size(-0.0), DEFAULT_FONT_SIZE);
        assert_eq!(sanitize_font_size(f32::MIN_POSITIVE), f32::MIN_POSITIVE);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -2.0] {
            assert_eq!(
                MonospaceShaper::new()
                    .with_char_width_ratio(bad)
                    .char_width_ratio(),
                DEFAULT_CHAR_WIDTH_RATIO,
                "ratio {bad}"
            );
        }
        assert_eq!(
            MonospaceShaper::new()
                .with_char_width_ratio(2.0)
                .char_width_ratio(),
            2.0
        );
        assert_eq!(FontKey::new("x").with_weight(901).weight(), 900);
        assert_eq!(FontKey::new("x").with_weight(u16::MAX).weight(), 900);
        assert_eq!(FontKey::new("").family(), "");
    }

    #[test]
    fn lone_terminator_shapes_to_no_clusters() {
        // Embedded terminators are covered in `terminators_are_unshaped`;
        // a line that is only a terminator shapes to nothing at all.
        for (text, chars) in [("\r\n", 2usize), ("\n", 1), ("\r", 1)] {
            let line = shape(text, 10.0);
            assert_eq!(line.width(), 0.0, "{text:?}");
            assert!(line.clusters().is_empty(), "{text:?}");
            assert!(line.glyphs().is_empty(), "{text:?}");
            assert!(line.runs().is_empty(), "{text:?}");
            assert_eq!(line.text(), text);
            assert_eq!(line.source_char_count(), chars);
            assert_eq!(line.x_for_column(0), 0.0);
            assert_eq!(line.column_for_x(10.0), 0);
        }
    }

    mod prop_tests {
        use super::*;
        use tear_pbt::prelude::*;

        const TOKENS: [&str; 8] = [
            "a",
            "bb",
            " ",
            "\t",
            "\u{4e2d}",
            "\u{e9}",
            "e\u{301}",
            "\u{1f680}",
        ];

        fn token_line() -> Gen<String> {
            gens::vec(gens::usize_range(0..=7), 0..24)
                .map(|idxs| idxs.iter().map(|&i| TOKENS[i % TOKENS.len()]).collect())
        }

        #[test]
        fn clusters_partition_and_advances_sum_to_width() {
            property(token_line(), |_cx, line: String| {
                let laid = shape(&line, 11.0);
                prop_assert_eq!(laid.text(), line.as_str());
                let mut expect_char = 0usize;
                let mut expect_x = 0.0f32;
                for (i, c) in laid.clusters().iter().enumerate() {
                    prop_assert_eq!(c.char_range.start, expect_char);
                    prop_assert!((c.x - expect_x).abs() < 1e-3);
                    prop_assert!(c.char_range.end > c.char_range.start);
                    prop_assert_eq!(
                        laid.text()[c.byte_range.clone()].chars().count(),
                        c.char_range.end - c.char_range.start
                    );
                    expect_char = c.char_range.end;
                    expect_x += c.advance;
                    // Glyph indices are dense and reference their cluster.
                    prop_assert!(laid.glyphs().iter().any(|g| g.cluster_index as usize == i));
                }
                prop_assert_eq!(expect_char, line.chars().count());
                prop_assert!((laid.width() - expect_x).abs() < 1e-3);
                prop_assert_eq!(laid.glyphs().len(), laid.clusters().len());
            })
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn caret_boundaries_roundtrip() {
            property(token_line(), |_cx, line: String| {
                let laid = shape(&line, 13.0);
                for c in laid.clusters() {
                    let x = laid.x_for_column(c.char_range.start);
                    prop_assert_eq!(laid.column_for_x(x), c.char_range.start);
                }
            })
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn cache_second_pass_is_all_hits() {
            property(
                gens::tuple((token_line(), token_line())),
                |_cx, (line, other): (String, String)| {
                    let shaper = MonospaceShaper::new();
                    let mut cache = LayoutCache::with_capacity(64);
                    cache.layout(&line, &mono(), 12.0, &shaper);
                    cache.layout(&other, &mono(), 12.0, &shaper);
                    let misses = cache.stats().misses;
                    let hits = cache.stats().hits;
                    cache.layout(&line, &mono(), 12.0, &shaper);
                    cache.layout(&other, &mono(), 12.0, &shaper);
                    prop_assert_eq!(cache.stats().misses, misses);
                    prop_assert_eq!(cache.stats().hits, hits + 2);
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn cache_never_exceeds_capacity() {
            property(gens::vec(token_line(), 0..40), |_cx, lines: Vec<String>| {
                let shaper = MonospaceShaper::new();
                let mut cache = LayoutCache::with_capacity(4);
                for line in &lines {
                    cache.layout(line, &mono(), 12.0, &shaper);
                    prop_assert!(cache.len() <= 4);
                }
            })
            .runs(128)
            .failure_dir("none")
            .check();
        }
    }
}
