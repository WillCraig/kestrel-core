//! Frame production: viewport rows in, encoded display list out.
//!
//! [`Editor::frame`] is the display half of the keystroke-to-pixel path
//! (the edit half is [`Editor::handle`](crate::view::Editor::handle)).
//! Given a [`Viewport`] it lays out **only the visible rows** through
//! the editor's [`LayoutCache`], then bridges the shaping types to the
//! wire types: each [`Glyph`](kestrel_text::layout::Glyph) becomes one
//! [`EncodedGlyph`], grouped into [`EncodedPrimitive::GlyphRun`]s split
//! wherever the highlight colour changes. `kestrel-render` deliberately
//! does not depend on `kestrel-text`; this pipeline is the bridge, so
//! the two `Glyph` types never need to unify.
//!
//! Paint order: background, gutter background, current-line highlight,
//! selection rectangles, glyph runs (text, then gutter line numbers),
//! carets. Damage is always the full viewport rect (v1): the shell
//! repaints the viewport every frame, which keeps the damage contract
//! trivially correct; finer-grained damage is a future optimisation
//! that does not change this module's inputs.
//!
//! Glyph encoding is clipped to the viewport text width plus one
//! column of margin (issue #409): a visible row can be a 38 KiB line
//! in a 900 pt viewport that shows ~120 columns, and encoding every
//! glyph of every visible line produced a ~27 MB blob at 20–40 ms a
//! frame. Shaping is bounded the same way (issue #509): rows hand
//! the shaper only a viewport-sized prefix of the line (wrapped
//! rows: up to their segment end), so caret/selection x stays
//! exact inside the prefix and clamps past it — full-line shaping
//! cost a glyph-per-char layout for multi-MB single lines. Only
//! glyphs starting before the clip edge are encoded, and selection
//! rectangles are clipped to the text width. The core frame API
//! has no horizontal scroll offset yet, so anything past the clip
//! edge is invisible by construction; if horizontal scrolling
//! lands it should arrive as an explicit [`Viewport`] field, not a
//! return to full-line shaping.
//!
//! Highlights ([`HighlightSpan`]) are consumed opportunistically:
//! [`Editor::set_highlights`](crate::view::Editor::set_highlights)
//! installs spans computed elsewhere (syntax highlighting on a
//! snapshot, on a background thread) and [`Editor::frame`] colours
//! glyphs by them. Spans straight from `kestrel-syntax` need no
//! hand conversion: [`Editor::set_syntax_highlights`] maps their byte
//! ranges to buffer chars and resolves each `Scope` through a
//! `kestrel-theme` [`Theme`](kestrel_theme::Theme). With no spans
//! installed — or before the highlighter catches up — glyphs render
//! in the theme foreground. Frame production never blocks on, or
//! triggers, highlighting.
//!
//! # Example
//!
//! ```
//! use kestrel_editor::{Editor, Viewport};
//! use kestrel_render::encode::{decode, encode};
//!
//! let mut editor = Editor::from_text("fn main() {}\n");
//! let frame = editor.frame(&Viewport::new(0, 1, 400.0));
//! let blob = encode(&frame).unwrap();
//! assert_eq!(decode(&blob).unwrap(), frame);
//! ```

use std::ops::Range;
use std::sync::Arc;

use kestrel_render::encode::{
    DamageRect, EncodeError, EncodedFrame, EncodedGlyph, EncodedPrimitive,
};
use kestrel_syntax::HighlightSpan as SyntaxHighlightSpan;
use kestrel_text::layout::{FontKey, LaidOutLine, Shaper};
use kestrel_text::wrap::Segment;
use kestrel_theme::{parse_hex, Rgba, Theme, KESTREL_NIGHT};

use crate::view::Editor;

/// A rectangular window onto the document, in display rows.
///
/// `first_row` is a logical line index when soft wrap is off, or a
/// display-row index (into the wrap map) when wrap is on — the editor
/// owns that interpretation; the shell just feeds back the scroll
/// offset it maintains. `row_count` is how many rows to produce.
/// `width_points` is the full viewport width including the gutter.
///
/// All fields are sanitized by [`Editor::frame`]: a non-finite or
/// non-positive width becomes 0 (an empty but encodable frame), and
/// out-of-range rows clamp to the document. Nothing here can panic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Index of the first visible row.
    pub first_row: usize,
    /// Number of visible rows to produce.
    pub row_count: usize,
    /// Viewport width in points, gutter included. Glyphs starting at
    /// or past the text width plus one column of margin are not
    /// encoded (issue #409); there is no horizontal scroll offset.
    pub width_points: f32,
}

impl Viewport {
    /// Creates a viewport over rows `first_row..first_row + row_count`
    /// at `width_points` points wide.
    pub fn new(first_row: usize, row_count: usize, width_points: f32) -> Self {
        Self {
            first_row,
            row_count,
            width_points,
        }
    }
}

/// One syntax-highlight span in buffer char offsets, coloured `rgba`
/// (`0xRRGGBBAA`). Installed via
/// [`Editor::set_highlights`](crate::view::Editor::set_highlights)
/// (or, for spans straight from `kestrel-syntax`,
/// [`Editor::set_syntax_highlights`](crate::view::Editor::set_syntax_highlights));
/// see the module docs. Spans are sorted by start on install; ranges
/// are clamped to the buffer at paint time, and empty or out-of-range
/// spans simply never match a glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    /// Char range in the buffer (pre-edit coordinates of the snapshot
    /// the highlighter saw; stale spans colour whatever glyphs now sit
    /// under them until refreshed, which is the standard eventual-
    /// consistency trade for never blocking a frame).
    pub range: Range<usize>,
    /// Fill colour packed `0xRRGGBBAA`.
    pub rgba: u32,
}

impl HighlightSpan {
    /// Creates a span over `range` in colour `rgba`.
    pub fn new(range: Range<usize>, rgba: u32) -> Self {
        Self { range, rgba }
    }
}

/// Per-frame highlight resolver (#327): glyphs arrive in ascending
/// buffer-offset order (rows in display order, clusters in x order),
/// so one forward sweep replaces the old per-glyph binary search +
/// reverse walk — which degenerated to O(spans-before-the-glyph)
/// for every glyph sitting in a highlight gap.
///
/// Semantics are unchanged: the colour at an offset is the last
/// installed span (in sorted order) covering it. The sweep keeps a
/// stack of candidate spans in installed order; the answer is the
/// stack top after popping expired spans (an expired span buried
/// under a covering one is harmless — it is re-checked when it
/// becomes the top). Non-monotonic offsets (exotic shaping) restart
/// the sweep, keeping results exact for any glyph order.
struct HighlightSweep {
    /// Installed spans that can cover a glyph in the frame range,
    /// in installed (sorted) order. Owned copies (range + colour)
    /// so the sweep never borrows the editor across the glyph loop,
    /// whose gutter pass needs `&mut self`.
    candidates: Vec<HighlightSpan>,
    /// Next candidate index to push onto the stack.
    next: usize,
    /// Pushed candidates, in order; the top is the current answer
    /// once expired tops are popped.
    stack: Vec<HighlightSpan>,
    /// Last queried offset (monotonicity guard).
    last_offset: Option<usize>,
}

impl HighlightSweep {
    fn new(spans: &[HighlightSpan], frame_start: usize, frame_end: usize) -> Self {
        // Only spans starting before frame_end can cover a glyph;
        // among those, spans ending at/before frame_start cover
        // nothing here. One scan per frame, not per glyph.
        let hi = spans.partition_point(|s| s.range.start < frame_end);
        let candidates = spans[..hi]
            .iter()
            .filter(|s| s.range.end > frame_start)
            .cloned()
            .collect();
        Self {
            candidates,
            next: 0,
            stack: Vec::new(),
            last_offset: None,
        }
    }

    /// Colour of the last candidate covering `offset`, or `None`.
    fn color_at(&mut self, offset: usize) -> Option<u32> {
        if self.last_offset.is_some_and(|last| offset < last) {
            self.next = 0;
            self.stack.clear();
        }
        self.last_offset = Some(offset);
        while self.next < self.candidates.len() && self.candidates[self.next].range.start <= offset
        {
            self.stack.push(self.candidates[self.next].clone());
            self.next += 1;
        }
        while let Some(top) = self.stack.last() {
            if offset < top.range.end {
                break;
            }
            self.stack.pop();
        }
        self.stack.last().map(|s| s.rgba)
    }
}

fn pack(rgba: Rgba) -> u32 {
    ((u32::from(rgba.0)) << 24)
        | ((u32::from(rgba.1)) << 16)
        | ((u32::from(rgba.2)) << 8)
        | u32::from(rgba.3)
}

fn palette(name: &str, fallback: u32) -> u32 {
    KESTREL_NIGHT
        .iter()
        .find(|(n, _)| *n == name)
        .and_then(|(_, hex)| parse_hex(hex))
        .map_or(fallback, pack)
}

/// Colours for one frame, packed `0xRRGGBBAA`. The default palette is
/// the "Kestrel Night" theme from `kestrel-theme`, with three documented
/// additions the palette itself does not name: the gutter background
/// (a darker shade of the background), the selection fill (the theme
/// purple at 40% alpha) and the caret (the theme foreground).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTheme {
    /// Whole-viewport background.
    pub background: u32,
    /// Gutter (line-number column) background.
    pub gutter_background: u32,
    /// Row containing the primary cursor.
    pub current_line: u32,
    /// Selection rectangles (drawn under the glyphs).
    pub selection: u32,
    /// Default text colour.
    pub foreground: u32,
    /// Line-number colour.
    pub gutter_foreground: u32,
    /// Caret colour.
    pub caret: u32,
}

impl Default for FrameTheme {
    fn default() -> Self {
        // Cached (#327): frame() asks for the default per frame, and
        // palette() linear-scans + hex-parses on every call.
        static DEFAULT: std::sync::OnceLock<FrameTheme> = std::sync::OnceLock::new();
        *DEFAULT.get_or_init(|| Self {
            background: palette("background", 0x282a36ff),
            gutter_background: 0x2122_2cff,
            current_line: palette("current_line", 0x44475aff),
            selection: 0xbd93_f966,
            foreground: palette("foreground", 0xf8f8f2ff),
            gutter_foreground: palette("comment", 0x6272a4ff),
            caret: palette("foreground", 0xf8f8f2ff),
        })
    }
}

/// A visible row resolved against the buffer: which logical line and
/// wrap segment it shows, and its laid-out line. Built for the
/// viewport's rows only — this is what bounds shaping work per frame.
struct VisibleRow {
    /// Display-row index (viewport-relative order follows `row`).
    row: usize,
    logical_line: usize,
    /// Wrap segment for this row, when wrapping is on.
    segment: Option<Segment>,
    laid: Arc<LaidOutLine>,
    line_start_char: usize,
    /// Char count of the full logical line (terminator excluded).
    /// `laid` may cover only a shaping prefix (issue #509), so
    /// caret location must not infer the line length from it.
    line_char_count: usize,
}

impl VisibleRow {
    /// Char range of this row within its logical line.
    fn char_range(&self) -> Range<usize> {
        match &self.segment {
            Some(seg) => {
                let text = self.laid.text();
                let start = text[..seg.byte_range.start.min(text.len())].chars().count();
                let end = text[..seg.byte_range.end.min(text.len())].chars().count();
                start..end
            }
            None => 0..self.laid.source_char_count(),
        }
    }

    /// X offset (points, from the text origin) of this row's segment
    /// start within the laid-out line, subtracted so segment glyphs
    /// start at the continuation indent.
    fn segment_origin_x(&self) -> f32 {
        self.laid.x_for_column(self.char_range().start)
    }

    /// Continuation indent of this row in points (0 unwrapped).
    fn indent_x(&self) -> f32 {
        self.segment.as_ref().map_or(0.0, |s| s.indent_width as f32)
    }

    /// Whether this row is the first display row of its logical line
    /// (where the gutter line number goes).
    fn is_line_start(&self) -> bool {
        self.segment
            .as_ref()
            .is_none_or(|s| s.byte_range.start == 0)
    }
}

/// Paint geometry for one row's text runs: where the row sits in
/// the frame and where glyph encoding clips (#409).
#[derive(Debug, Clone, Copy)]
struct TextPaint {
    /// Gutter width in points (text x offset).
    gutter_w: f32,
    /// Glyphs starting at/past this x (from the text origin) are
    /// not encoded.
    clip_x: f32,
    /// Baseline y of the row.
    baseline_y: f32,
}

fn strip_terminator(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

impl Editor {
    /// Produces the encoded display list for `viewport`: background,
    /// gutter, current-line and selection rectangles, glyph runs for
    /// the visible rows only, gutter line numbers, and carets — in
    /// paint order, ready for `kestrel_render::encode::encode`.
    ///
    /// Only visible logical lines are shaped (through the layout
    /// cache; unchanged lines are hits). With soft wrap enabled, only
    /// the visible rows' segments are emitted. Highlights installed via
    /// [`Editor::set_highlights`] colour glyph runs when present and
    /// are otherwise ignored — this method never blocks on syntax.
    ///
    /// The result always encodes successfully: every coordinate is
    /// derived from sanitized viewport inputs and finite shaping
    /// output, so [`encode_frame`](Editor::encode_frame) only fails on
    /// contract violations by a custom shaper.
    pub fn frame(&mut self, viewport: &Viewport) -> EncodedFrame {
        self.frame_inner(viewport, &FrameTheme::default())
    }

    /// Like [`frame`](Editor::frame) but with an explicit
    /// [`FrameTheme`] instead of the default palette.
    pub fn frame_with_theme(&mut self, viewport: &Viewport, theme: &FrameTheme) -> EncodedFrame {
        self.frame_inner(viewport, theme)
    }

    /// Produces the frame for `viewport` and encodes it into `out`
    /// (replacing its contents, reusing its capacity). This is the
    /// shell's per-frame entry point: keystroke → encoded blob.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] only if a coordinate were non-finite or
    /// a size negative, which the pipeline's sanitization prevents for
    /// the built-in shaper.
    pub fn encode_frame(
        &mut self,
        viewport: &Viewport,
        out: &mut Vec<u8>,
    ) -> Result<(), EncodeError> {
        let frame = self.frame(viewport);
        kestrel_render::encode::encode_into(&frame, out)
    }

    /// Installs highlight spans (buffer char offsets) for subsequent
    /// frames. Spans are sorted by start; overlapping spans resolve
    /// last-wins per glyph. Installing spans never triggers shaping or
    /// highlighting work — the next frame just paints with them.
    pub fn set_highlights(&mut self, mut spans: Vec<HighlightSpan>) {
        spans.sort_by_key(|s| (s.range.start, s.range.end));
        self.highlights = spans;
    }

    /// Installs spans straight from `kestrel-syntax`:
    /// [`SyntaxHighlightSpan`] byte ranges are converted to buffer
    /// char offsets against the current buffer, and each
    /// [`Scope`](kestrel_syntax::Scope) is resolved to a colour
    /// through `theme` (`style_for(scope.capture_name())`).
    ///
    /// Plain (`Scope::None`), empty, and already-stale spans are
    /// dropped; spans reaching past the buffer end clamp to it.
    /// Pass only the spans the highlighter produced for the visible
    /// region — conversion is O(spans × theme rules), and frames
    /// only ever paint the viewport. Like [`Self::set_highlights`],
    /// this never blocks on or triggers highlighting: install
    /// whatever the background highlighter has finished so far.
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_editor::{Editor, Viewport};
    /// use kestrel_syntax::{HighlightSpan as SyntaxSpan, Scope};
    /// use kestrel_theme::Theme;
    ///
    /// let mut editor = Editor::from_text("fn main() {}\n");
    /// editor.set_syntax_highlights(
    ///     &[SyntaxSpan::new(0, 2, Scope::Keyword)],
    ///     &Theme::kestrel_night(),
    /// );
    /// assert_eq!(editor.highlights().len(), 1);
    /// assert_eq!(editor.highlights()[0].range, 0..2);
    /// let _ = editor.frame(&Viewport::new(0, 1, 400.0));
    /// ```
    pub fn set_syntax_highlights(&mut self, spans: &[SyntaxHighlightSpan], theme: &Theme) {
        let buffer = self.buffer();
        let paint = spans
            .iter()
            .filter(|s| !s.scope.is_plain() && !s.is_empty())
            .map(|s| {
                HighlightSpan::new(
                    buffer.byte_to_char(s.start_byte)..buffer.byte_to_char(s.end_byte),
                    pack(theme.style_for(s.scope.capture_name()).foreground),
                )
            })
            .filter(|s| !s.range.is_empty())
            .collect();
        self.set_highlights(paint);
    }

    /// Drops all installed highlights; subsequent frames paint in the
    /// theme foreground.
    pub fn clear_highlights(&mut self) {
        self.highlights.clear();
    }

    /// The currently installed highlight spans.
    pub fn highlights(&self) -> &[HighlightSpan] {
        &self.highlights
    }

    /// Builds the per-frame highlight sweep over the installed
    /// spans overlapping the visible char range (#327).
    fn highlight_sweep(&self, frame_start: usize, frame_end: usize) -> HighlightSweep {
        HighlightSweep::new(&self.highlights, frame_start, frame_end)
    }

    /// Gutter width in points for the current buffer/font: enough for
    /// the largest line number plus one column of padding on each
    /// side, or 0 when the gutter is hidden. Stable across scrolling
    /// (based on the total line count, not the visible window), so text
    /// does not jump sideways at powers of ten.
    pub fn gutter_width(&self) -> f32 {
        if !self.config().show_gutter {
            return 0.0;
        }
        let digits = {
            let mut digits = 1usize;
            let mut n = self.buffer().line_count();
            while n >= 10 {
                digits += 1;
                n /= 10;
            }
            digits
        };
        (digits + 2) as f32 * self.char_advance()
    }

    fn char_advance(&self) -> f32 {
        self.shaper().char_advance(self.font_size())
    }

    fn frame_inner(&mut self, viewport: &Viewport, theme: &FrameTheme) -> EncodedFrame {
        let font = FontKey::monospace();
        let font_size = self.font_size();
        let metrics = self.shaper().font_metrics(&font, font_size);
        let line_height = metrics.line_height();
        let width = sanitize_width(viewport.width_points);
        let gutter_w = self.gutter_width();
        let text_width = (width - gutter_w).max(0.0);

        self.ensure_wrap_map(text_width);

        // Bound shaping work per row (issue #509): a multi-MB single
        // line used to be shaped in full — seconds of shaping and a
        // glyph-per-char layout retained in the cache — even though
        // #409 already clips encoding to the viewport and there is
        // no horizontal scroll offset. Rows now shape only a prefix
        // the viewport can show (unwrapped) or the wrap segment
        // (wrapped); columns past the prefix clamp to the laid
        // width in `x_for_column` and are offscreen regardless.
        let prefix_chars = shape_prefix_chars(text_width, self.char_advance());
        let rows = self.visible_rows(viewport, &font, font_size, prefix_chars);
        let row_count = viewport.row_count;
        let frame_height = row_count as f32 * line_height;

        let mut primitives = Vec::new();
        primitives.push(EncodedPrimitive::Rect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: frame_height,
            rgba: theme.background,
        });
        if gutter_w > 0.0 {
            primitives.push(EncodedPrimitive::Rect {
                x: 0.0,
                y: 0.0,
                w: gutter_w,
                h: frame_height,
                rgba: theme.gutter_background,
            });
        }

        // Current-line highlight under the text.
        if let Some(cursor_line) = self.cursor_line() {
            for (slot, row) in rows.iter().enumerate() {
                if row.logical_line == cursor_line {
                    primitives.push(EncodedPrimitive::Rect {
                        x: gutter_w,
                        y: slot as f32 * line_height,
                        w: text_width,
                        h: line_height,
                        rgba: theme.current_line,
                    });
                }
            }
        }

        // Selection rectangles, above the current-line highlight and
        // below the glyphs.
        for sel in self.selections().as_slice() {
            if sel.start() == sel.end() {
                continue;
            }
            for (slot, row) in rows.iter().enumerate() {
                let line_range =
                    row.line_start_char..row.line_start_char + row.laid.source_char_count();
                // Intersect with this row's segment (the whole line
                // when unwrapped), in global char offsets.
                let seg = row.char_range();
                let seg_global = (line_range.start + seg.start)..(line_range.start + seg.end);
                let lo = sel.start().max(seg_global.start);
                let hi = sel.end().min(seg_global.end);
                if lo >= hi {
                    continue;
                }
                let x1 = row.indent_x()
                    + (row.laid.x_for_column(lo - line_range.start) - row.segment_origin_x());
                let x2 = row.indent_x()
                    + (row.laid.x_for_column(hi - line_range.start) - row.segment_origin_x());
                // Clip to the visible text width (#409): a selection
                // spanning a 38 KiB line otherwise emits a rect
                // hundreds of thousands of points wide.
                let vx1 = x1.clamp(0.0, text_width);
                let vx2 = x2.clamp(0.0, text_width);
                if vx2 > vx1 {
                    primitives.push(EncodedPrimitive::Rect {
                        x: gutter_w + vx1,
                        y: slot as f32 * line_height,
                        w: vx2 - vx1,
                        h: line_height,
                        rgba: theme.selection,
                    });
                }
            }
        }

        // Glyph runs (the text::layout::Glyph → encode::EncodedGlyph
        // bridge) and gutter numbers. One highlight sweep serves the
        // whole frame in ascending offset order (#327).
        let (frame_start, frame_end) = rows.first().map_or((0, 0), |first| {
            let last = rows.last().expect("first exists implies last exists");
            (
                first.line_start_char,
                last.line_start_char + last.laid.source_char_count(),
            )
        });
        let mut sweep = self.highlight_sweep(frame_start, frame_end);
        // Glyphs starting at/past the text width plus one column of
        // margin are off-screen in this API (no horizontal scroll
        // offset yet); encoding them made long-line frames O(line
        // length) instead of O(viewport) (#409).
        let clip_x = text_width + self.char_advance();
        for (slot, row) in rows.iter().enumerate() {
            let y = slot as f32 * line_height;
            self.push_text_runs(
                &mut primitives,
                row,
                &mut sweep,
                TextPaint {
                    gutter_w,
                    clip_x,
                    baseline_y: y + metrics.ascent,
                },
                theme,
            );
            if gutter_w > 0.0 && row.is_line_start() {
                self.push_line_number(&mut primitives, row, gutter_w, y + metrics.ascent, theme);
            }
        }

        // Carets last, above everything: one per selection head.
        primitives.extend(self.caret_primitives(&rows, gutter_w, line_height, theme.caret));

        EncodedFrame {
            damage: vec![DamageRect {
                x: 0.0,
                y: 0.0,
                w: width,
                h: frame_height,
            }],
            primitives,
        }
    }

    /// Resolves the viewport to visible rows, shaping each one's
    /// logical line through the cache. This is the only place shaping
    /// happens, and it is bounded by `viewport.row_count`.
    fn visible_rows(
        &mut self,
        viewport: &Viewport,
        font: &FontKey,
        font_size: f32,
        prefix_chars: usize,
    ) -> Vec<VisibleRow> {
        let first = viewport.first_row;
        let want = viewport.row_count;
        let mut rows = Vec::new();
        if want == 0 {
            return rows;
        }
        if self.wrap_map().is_some() {
            // Wrapped: (display row, logical line, segment) triples
            // to materialize, through the map's row indexing.
            let map = self.wrap_map().expect("checked above");
            let end = first.saturating_add(want).min(map.row_count());
            let mut specs: Vec<(usize, usize, Option<Segment>)> = Vec::new();
            let mut row = first;
            while row < end {
                if let Some(line) = map.line_for_row(row) {
                    specs.push((row, line, map.segment(row).cloned()));
                }
                row += 1;
            }
            for (row, logical_line, segment) in specs {
                let raw = self.buffer().line(logical_line);
                let stripped = strip_terminator(&raw);
                // Shape only up to the segment end (issue #509):
                // glyphs past it are skipped by `push_text_runs`,
                // and prefix glyphs/x positions are identical.
                let shape_text = match &segment {
                    Some(seg) => &stripped[..seg.byte_range.end.min(stripped.len())],
                    None => clip_to_prefix(stripped, prefix_chars),
                };
                let laid = self.cache.layout(shape_text, font, font_size, &self.shaper);
                let line_char_count = if stripped.is_ascii() {
                    stripped.len()
                } else {
                    stripped.chars().count()
                };
                rows.push(VisibleRow {
                    row,
                    logical_line,
                    segment,
                    line_start_char: self.buffer().line_start_char(logical_line),
                    laid,
                    line_char_count,
                });
            }
            return rows;
        }
        // Unwrapped (#327): one streaming pass over the viewport
        // lines — a single rope seek, borrowed line slices, and
        // line starts accumulated from char counts instead of a
        // `line()` seek + alloc and a `line_start_char` seek per row.
        // The cache is taken out so the streaming closure can borrow
        // it mutably beside the buffer; it is restored right after.
        let end = first.saturating_add(want).min(self.buffer().line_count());
        if first >= end {
            return rows;
        }
        let mut cache = std::mem::take(&mut self.cache);
        let shaper = &self.shaper;
        let mut logical_line = first;
        let mut line_start_char = self.buffer().line_start_char(first);
        self.buffer().for_each_line_in_range(first..end, |line| {
            let stripped = strip_terminator(line);
            let laid = cache.layout(
                clip_to_prefix(stripped, prefix_chars),
                font,
                font_size,
                shaper,
            );
            let this_start = line_start_char;
            // Accumulation needs the terminator-inclusive count;
            // `line_char_count` is the terminator-excluded length
            // `laid` used to report before prefix clipping (#509) —
            // the caret logic compares against both shapes.
            let stripped_count = if stripped.is_ascii() {
                stripped.len()
            } else {
                stripped.chars().count()
            };
            line_start_char += stripped_count + (line.len() - stripped.len());
            rows.push(VisibleRow {
                row: logical_line,
                logical_line,
                segment: None,
                line_start_char: this_start,
                laid,
                line_char_count: stripped_count,
            });
            logical_line += 1;
        });
        self.cache = cache;
        rows
    }

    /// Emits the wrapped text glyphs of one visible row as glyph runs,
    /// splitting runs at highlight-colour changes. Glyphs whose cluster
    /// falls outside the row's wrap segment are skipped, as are glyphs
    /// starting at or past the clip edge (text width + one-column
    /// margin, issue #409).
    fn push_text_runs(
        &self,
        primitives: &mut Vec<EncodedPrimitive>,
        row: &VisibleRow,
        sweep: &mut HighlightSweep,
        paint: TextPaint,
        theme: &FrameTheme,
    ) {
        let clip_x = paint.clip_x;
        let seg_chars = row.char_range();
        let origin_x = row.segment_origin_x();
        let indent = row.indent_x();
        // Group consecutive same-colour glyphs into (rgba, origin_x,
        // glyphs) runs, then emit them.
        let mut runs: Vec<(u32, f32, Vec<EncodedGlyph>)> = Vec::new();
        for glyph in row.laid.glyphs() {
            let dx_abs = indent + (glyph.x - origin_x);
            if dx_abs >= clip_x {
                // Glyphs are stored in visual (increasing-x) order by
                // the Shaper contract, so nothing later in this row
                // re-enters the viewport. (Glyphs before a wrapped
                // segment have dx_abs < 0 and never trip this.)
                break;
            }
            let Some(cluster) = row.laid.clusters().get(glyph.cluster_index as usize) else {
                continue;
            };
            if cluster.char_range.end <= seg_chars.start
                || cluster.char_range.start >= seg_chars.end
            {
                continue;
            }
            let global = row.line_start_char + cluster.char_range.start;
            let rgba = sweep.color_at(global).unwrap_or(theme.foreground);
            match runs.last_mut() {
                Some((current, origin, glyphs)) if *current == rgba => {
                    glyphs.push(EncodedGlyph {
                        glyph_id: glyph.glyph_id,
                        dx: dx_abs - *origin,
                        dy: 0.0,
                    });
                }
                _ => runs.push((
                    rgba,
                    dx_abs,
                    vec![EncodedGlyph {
                        glyph_id: glyph.glyph_id,
                        dx: 0.0,
                        dy: 0.0,
                    }],
                )),
            }
        }
        for (rgba, origin, glyphs) in runs {
            if !glyphs.is_empty() {
                primitives.push(EncodedPrimitive::GlyphRun {
                    x: paint.gutter_w + origin,
                    y: paint.baseline_y,
                    rgba,
                    glyphs,
                });
            }
        }
    }

    /// The gutter text for `line` (0-based logical line): absolute
    /// by default; with relative numbers, the distance from the
    /// cursor (primary selection head) line, except the cursor line
    /// itself, which shows its absolute number (`number` on) or `0`
    /// (`number` off) — Vim semantics.
    fn gutter_number_text(&self, line: usize) -> String {
        if !self.config().relative_line_numbers {
            return (line + 1).to_string();
        }
        let cursor_line = self.primary_selection().map_or(line, |s| {
            self.buffer()
                .line_of_char(s.head.min(self.buffer().len_chars()))
        });
        if line == cursor_line {
            if self.config().absolute_line_numbers {
                (line + 1).to_string()
            } else {
                "0".to_string()
            }
        } else {
            line.abs_diff(cursor_line).to_string()
        }
    }

    /// Emits one gutter line number as a single glyph run, right-aligned
    /// in the gutter.
    fn push_line_number(
        &mut self,
        primitives: &mut Vec<EncodedPrimitive>,
        row: &VisibleRow,
        gutter_w: f32,
        baseline_y: f32,
        theme: &FrameTheme,
    ) {
        let font = FontKey::monospace();
        let number = self.gutter_number_text(row.logical_line);
        let font_size = self.font_size();
        let laid = self.cache.layout(&number, &font, font_size, &self.shaper);
        let pad = self.char_advance() * 0.5;
        let x = (gutter_w - pad - laid.width()).max(0.0);
        let glyphs: Vec<EncodedGlyph> = laid
            .glyphs()
            .iter()
            .map(|g| EncodedGlyph {
                glyph_id: g.glyph_id,
                dx: g.x,
                dy: 0.0,
            })
            .collect();
        if !glyphs.is_empty() {
            primitives.push(EncodedPrimitive::GlyphRun {
                x,
                y: baseline_y,
                rgba: theme.gutter_foreground,
                glyphs,
            });
        }
    }

    fn caret_primitives(
        &self,
        rows: &[VisibleRow],
        gutter_w: f32,
        line_height: f32,
        rgba: u32,
    ) -> Vec<EncodedPrimitive> {
        let mut out = Vec::new();
        for sel in self.selections().as_slice() {
            let head = sel.head.min(self.buffer().len_chars());
            let Some((row, laid, seg_start_char, indent)) = self.locate_head(rows, head) else {
                continue;
            };
            let slot = rows.iter().position(|r| r.row == row).unwrap_or(0);
            let col_in_line = head
                - self.buffer().line_start_char(
                    rows.iter()
                        .find(|r| r.row == row)
                        .map_or(0, |r| r.logical_line),
                );
            let origin_x = laid.x_for_column(seg_start_char);
            let x = gutter_w + indent + (laid.x_for_column(col_in_line) - origin_x);
            out.push(EncodedPrimitive::Caret {
                x,
                y: slot as f32 * line_height,
                h: line_height,
                rgba,
            });
        }
        out
    }

    /// Finds the visible row (and its laid line / segment origin)
    /// containing char offset `head`, if visible.
    fn locate_head(
        &self,
        rows: &[VisibleRow],
        head: usize,
    ) -> Option<(usize, Arc<LaidOutLine>, usize, f32)> {
        for row in rows {
            let start = row.line_start_char;
            // Full logical line length, not the laid prefix length
            // (issue #509): with prefix shaping, `laid` may end
            // mid-line, and a wrapped segment end must not be
            // mistaken for the line end.
            let end = start + row.line_char_count;
            if head < start || head > end {
                continue;
            }
            let seg = row.char_range();
            let col = head - start;
            // Wrapped: a head at a segment end belongs to that segment
            // unless it is also the next segment's start (col == seg
            // start of the following row) — char_range partition makes
            // exactly one row match `seg.start <= col < seg.end`, plus
            // the last row matching col == seg.end at line end.
            let in_seg = (col >= seg.start && col < seg.end)
                || (col == seg.end && col == row.line_char_count)
                // Unwrapped rows shape only a prefix (issue #509):
                // a head past the prefix is still located on this
                // row so its caret primitive is emitted (the #409
                // keep-the-caret decision); `x_for_column` clamps
                // its x to the laid prefix width, which is already
                // past the viewport edge the shell clips against.
                || (row.segment.is_none() && col <= row.line_char_count);
            if in_seg {
                return Some((row.row, row.laid.clone(), seg.start, row.indent_x()));
            }
        }
        None
    }

    fn cursor_line(&self) -> Option<usize> {
        let head = self.selections().as_slice().last()?.head;
        Some(
            self.buffer()
                .line_of_char(head.min(self.buffer().len_chars())),
        )
    }
}

/// Char budget for the text handed to the shaper for one unwrapped
/// row (issue #509): enough columns to overfill the viewport several
/// times over (the factor covers shapers whose average glyph is
/// narrower than `char_advance`, e.g. proportional fonts full of
/// `i`s), with a floor so small viewports still shape a sane chunk
/// and ordinary lines are never clipped at all. A non-positive or
/// non-finite advance (custom shaper contract violation) disables
/// clipping rather than guessing.
fn shape_prefix_chars(text_width: f32, advance: f32) -> usize {
    if !advance.is_finite() || advance <= 0.0 || !text_width.is_finite() || text_width < 0.0 {
        return usize::MAX;
    }
    let cols = (text_width / advance).ceil() as usize;
    cols.saturating_mul(8).saturating_add(64).max(1024)
}

/// The first `max_chars` chars of `line` (issue #509), borrowing
/// when the line fits. ASCII fast path slices bytes directly;
/// otherwise walks char boundaries until the budget is spent —
/// O(budget), never O(line) — so a giant line costs no more than
/// the prefix that will actually be shaped.
fn clip_to_prefix(line: &str, max_chars: usize) -> &str {
    if max_chars == usize::MAX {
        return line;
    }
    if line.is_ascii() {
        return if line.len() > max_chars {
            &line[..max_chars]
        } else {
            line
        };
    }
    match line.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &line[..byte_idx],
        None => line,
    }
}

fn sanitize_width(w: f32) -> f32 {
    if w.is_finite() && w > 0.0 {
        w
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Editor, EditorCommand};
    use crate::{Selection, SelectionSet};
    use kestrel_render::encode::{decode, encode};

    fn caret_primitives(frame: &EncodedFrame) -> Vec<&EncodedPrimitive> {
        frame
            .primitives
            .iter()
            .filter(|p| matches!(p, EncodedPrimitive::Caret { .. }))
            .collect()
    }

    #[test]
    fn frame_contains_text_gutter_and_caret() {
        let mut editor = Editor::from_text("fn main() {}\nsecond\n");
        let frame = editor.frame(&Viewport::new(0, 2, 400.0));
        let blob = encode(&frame).unwrap();
        assert_eq!(decode(&blob).unwrap(), frame);

        // Background + gutter backgrounds.
        assert!(matches!(
            frame.primitives.first(),
            Some(EncodedPrimitive::Rect { rgba, .. }) if *rgba == FrameTheme::default().background
        ));
        // Glyph runs exist for both visible lines.
        let runs = frame
            .primitives
            .iter()
            .filter(|p| matches!(p, EncodedPrimitive::GlyphRun { .. }))
            .count();
        assert!(runs >= 2, "text runs plus gutter numbers: {runs}");
        // Line-number glyphs spell '1' and '2' through the bridge.
        let number_ids: Vec<u32> = frame
            .primitives
            .iter()
            .filter_map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. }
                    if *rgba == FrameTheme::default().gutter_foreground =>
                {
                    glyphs.first().map(|g| g.glyph_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(number_ids, vec![u32::from(b'1'), u32::from(b'2')]);

        // Cursor at 0: caret at the text origin of row 0.
        let carets = caret_primitives(&frame);
        assert_eq!(carets.len(), 1);
        match carets[0] {
            EncodedPrimitive::Caret { x, y, .. } => {
                assert!((*x - editor.gutter_width()).abs() < 1e-4, "caret x {x}");
                assert_eq!(*y, 0.0);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn relative_line_numbers_render_distances_from_cursor_line() {
        // Issue #519: relativenumber had no rendering at all.
        let gutter_texts = |editor: &mut Editor| -> Vec<String> {
            let frame = editor.frame(&Viewport::new(0, 4, 400.0));
            frame
                .primitives
                .iter()
                .filter_map(|p| match p {
                    EncodedPrimitive::GlyphRun { glyphs, rgba, .. }
                        if *rgba == FrameTheme::default().gutter_foreground =>
                    {
                        Some(
                            glyphs
                                .iter()
                                .map(|g| char::from_u32(g.glyph_id).unwrap_or('?'))
                                .collect(),
                        )
                    }
                    _ => None,
                })
                .collect()
        };
        let text = "l1\nl2\nl3\nl4";
        let mut editor = Editor::from_text(text);
        // Cursor on line 2 (index 1).
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(4));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();

        // Absolute (defaults): 1,2,3,4.
        assert_eq!(gutter_texts(&mut editor), vec!["1", "2", "3", "4"]);

        // Relative + absolute (`number` + `relativenumber`): cursor
        // line absolute, others distances.
        editor.set_relative_line_numbers(true);
        assert_eq!(gutter_texts(&mut editor), vec!["1", "2", "1", "2"]);

        // Relative only: cursor line shows 0.
        editor.set_absolute_line_numbers(false);
        assert_eq!(gutter_texts(&mut editor), vec!["1", "0", "1", "2"]);

        // Hidden gutter: no number runs at all.
        editor.set_show_gutter(false);
        assert!(gutter_texts(&mut editor).is_empty());
        assert_eq!(editor.gutter_width(), 0.0);
    }

    #[test]
    fn only_visible_lines_are_shaped_on_a_huge_file() {
        let mut text = String::new();
        for i in 0..100_000 {
            text.push_str(&format!("    let value_{i} = compute(input, 42);\n"));
        }
        let mut editor = Editor::from_text(&text);
        let before = editor.layout_cache_stats();
        let frame = editor.frame(&Viewport::new(50_000, 60, 800.0));
        let after = editor.layout_cache_stats();
        let misses = after.misses - before.misses;
        // 60 text lines + up to 60 line numbers — never the whole file.
        assert!(misses <= 130, "cold shaping bounded by viewport: {misses}");
        assert!(misses >= 60, "visible lines were shaped: {misses}");
        assert!(!frame.primitives.is_empty());

        // A second identical frame is all cache hits for text lines.
        let misses2 = editor.layout_cache_stats().misses;
        editor.frame(&Viewport::new(50_000, 60, 800.0));
        assert_eq!(editor.layout_cache_stats().misses, misses2);
    }

    #[test]
    fn selection_rect_and_multi_carets() {
        let mut editor = Editor::from_text("hello world");
        let mut set = SelectionSet::default();
        set.add(Selection { anchor: 0, head: 5 });
        set.add(Selection::cursor(11));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let theme = FrameTheme::default();
        let selections: Vec<_> = frame
            .primitives
            .iter()
            .filter(
                |p| matches!(p, EncodedPrimitive::Rect { rgba, .. } if *rgba == theme.selection),
            )
            .collect();
        assert_eq!(selections.len(), 1);
        match selections[0] {
            EncodedPrimitive::Rect { x, w, .. } => {
                // "hello" starts at the text origin (5 columns wide).
                assert!((*x - editor.gutter_width()).abs() < 1e-4);
                assert!(*w > 0.0);
            }
            _ => unreachable!(),
        }
        assert_eq!(caret_primitives(&frame).len(), 2);
    }

    #[test]
    fn highlights_split_runs_and_never_block() {
        let mut editor = Editor::from_text("let keyword = 1;");
        // No highlights: the whole line paints in the foreground.
        let plain = editor.frame(&Viewport::new(0, 1, 400.0));
        let fg_glyphs: usize = plain
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. }
                    if *rgba == FrameTheme::default().foreground =>
                {
                    glyphs.len()
                }
                _ => 0,
            })
            .sum();
        assert_eq!(fg_glyphs, 16, "\"let keyword = 1;\" is 16 glyphs");

        // Highlight "keyword" (chars 4..11) pink: the text run splits.
        editor.set_highlights(vec![HighlightSpan::new(4..11, 0xff79c6ff)]);
        assert_eq!(editor.highlights().len(), 1);
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let pink_glyphs: usize = frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == 0xff79c6ff => {
                    glyphs.len()
                }
                _ => 0,
            })
            .sum();
        assert_eq!(pink_glyphs, 7, "\"keyword\" is 7 glyphs");
        // Still fully framed and encodable.
        assert!(encode(&frame).is_ok());

        editor.clear_highlights();
        assert!(editor.highlights().is_empty());
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let pink: usize = frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == 0xff79c6ff => {
                    glyphs.len()
                }
                _ => 0,
            })
            .sum();
        assert_eq!(pink, 0);
    }

    #[test]
    fn highlight_sweep_resolves_nested_overlaps_last_wins() {
        // A=[0,100) red, B=[10,20) green, C=[30,40) blue: the sweep
        // must expire B and C back to A, not stick on them (#327).
        let mut editor = Editor::from_text(&"x".repeat(120));
        editor.set_highlights(vec![
            HighlightSpan::new(0..100, 0xff0000ff),
            HighlightSpan::new(10..20, 0x00ff00ff),
            HighlightSpan::new(30..40, 0x0000ffff),
        ]);
        // 120 columns at 8.4pt ≈ 1,008pt + gutter: the viewport must
        // fit the line or glyphs past the clip edge are not encoded
        // (#409).
        let frame = editor.frame(&Viewport::new(0, 1, 1_400.0));
        let count = |rgba: u32| {
            frame
                .primitives
                .iter()
                .map(|p| match p {
                    EncodedPrimitive::GlyphRun {
                        glyphs, rgba: r, ..
                    } if *r == rgba => glyphs.len(),
                    _ => 0,
                })
                .sum::<usize>()
        };
        assert_eq!(count(0x00ff00ff), 10, "B glyphs");
        assert_eq!(count(0x0000ffff), 10, "C glyphs");
        assert_eq!(
            count(0xff0000ff),
            80,
            "A glyphs outside B/C (incl. after expiry)"
        );
        assert_eq!(
            count(FrameTheme::default().foreground),
            20,
            "uncovered tail paints foreground"
        );
    }

    #[test]
    fn highlight_sweep_filters_spans_before_the_viewport() {
        // A span on line 0 must not leak into (or slow down) a frame
        // showing lines 240..260; the line-250 span paints exactly
        // its 5 glyphs there (#327).
        let text = (0..300)
            .map(|_| "abcdefghij")
            .collect::<Vec<_>>()
            .join("\n");
        let mut editor = Editor::from_text(&text);
        editor.set_highlights(vec![
            HighlightSpan::new(0..5, 0xff0000ff),
            HighlightSpan::new(250 * 11..250 * 11 + 5, 0x00ff00ff),
        ]);
        let frame = editor.frame(&Viewport::new(240, 20, 400.0));
        let count = |rgba: u32| {
            frame
                .primitives
                .iter()
                .map(|p| match p {
                    EncodedPrimitive::GlyphRun {
                        glyphs, rgba: r, ..
                    } if *r == rgba => glyphs.len(),
                    _ => 0,
                })
                .sum::<usize>()
        };
        assert_eq!(count(0xff0000ff), 0, "line-0 span filtered out");
        assert_eq!(count(0x00ff00ff), 5, "line-250 span paints its glyphs");
        assert!(count(FrameTheme::default().foreground) > 0);
        assert!(encode(&frame).is_ok());
    }

    #[test]
    fn stale_and_out_of_range_highlights_are_ignored_safely() {
        let mut editor = Editor::from_text("abc");
        editor.set_highlights(vec![
            HighlightSpan::new(100..200, 0xff0000ff),
            HighlightSpan::new(2..2, 0x00ff00ff),
            HighlightSpan::new(0..usize::MAX, 0x0000ffff),
        ]);
        let frame = editor.frame(&Viewport::new(0, 1, 300.0));
        assert!(encode(&frame).is_ok());
        // The whole-line span (clamped by glyph lookup) colours 'a'.
        let blue: usize = frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == 0x0000ffff => {
                    glyphs.len()
                }
                _ => 0,
            })
            .sum();
        assert_eq!(blue, 3);
    }

    #[test]
    fn syntax_spans_convert_bytes_scopes_and_stale_ranges() {
        use kestrel_syntax::{HighlightSpan as SyntaxSpan, Scope};
        use kestrel_theme::Theme;

        // "héllo fn x": 'é' is two bytes, so "fn" is bytes 7..9 but
        // chars 6..8 — byte->char conversion, not identity.
        let mut editor = Editor::from_text("héllo fn x");
        let theme = Theme::kestrel_night();
        editor.set_syntax_highlights(
            &[
                SyntaxSpan::new(7, 9, Scope::Keyword),
                SyntaxSpan::new(0, 6, Scope::None),
                SyntaxSpan::new(3, 3, Scope::String),
                SyntaxSpan::new(9_000, 9_100, Scope::String),
            ],
            &theme,
        );
        let expected = pack(theme.style_for("keyword").foreground);
        assert_eq!(
            editor.highlights(),
            &[HighlightSpan::new(6..8, expected)],
            "plain/empty/stale syntax spans drop; keyword converts"
        );

        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let coloured: usize = frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == expected => {
                    glyphs.len()
                }
                _ => 0,
            })
            .sum();
        assert_eq!(coloured, 2, "\"fn\" paints in the keyword colour");
        assert!(encode(&frame).is_ok());
    }

    #[test]
    fn wrapped_rows_show_continuations_and_locate_caret() {
        let config = crate::view::EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = Editor::with_config(
            kestrel_buffer::Buffer::from_text("aaa bbb ccc ddd\ne"),
            config,
        );
        // Narrow width: line 0 wraps. char advance = 14 * 0.6 = 8.4;
        // text width ~60pt fits ~7 columns.
        let frame = editor.frame(&Viewport::new(0, 3, 140.0));
        assert!(encode(&frame).is_ok());
        // Rows: line0 part1, line0 part2, line1.
        let text_runs = frame
            .primitives
            .iter()
            .filter(|p| matches!(p, EncodedPrimitive::GlyphRun { rgba, .. } if *rgba == FrameTheme::default().foreground))
            .count();
        assert!(text_runs >= 3, "wrapped rows emit text runs: {text_runs}");

        // Place the cursor in the wrapped continuation (“ddd” starts
        // at char 12) and check the caret lands on the second row.
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(13));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 3, 140.0));
        let carets = caret_primitives(&frame);
        assert_eq!(carets.len(), 1);
        match carets[0] {
            EncodedPrimitive::Caret { y, .. } => {
                assert!(*y > 0.0, "caret on continuation row, y={y}");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn wrap_map_stays_in_sync_through_edits() {
        // Build the wrap map via a first frame, then edit across lines
        // (split, join, insert). After each edit the frame must match a
        // freshly built editor over the same text and selections —
        // proving the incremental splice never desyncs from the buffer.
        let config = crate::view::EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = Editor::with_config(
            kestrel_buffer::Buffer::from_text("aaa bbb ccc ddd\neee fff ggg\nh"),
            config.clone(),
        );
        let viewport = Viewport::new(0, 6, 140.0);
        let _ = editor.frame(&viewport); // builds the map

        let commands = [
            EditorCommand::SetSelections({
                let mut set = SelectionSet::default();
                set.add(Selection::cursor(4));
                set
            }),
            EditorCommand::InsertText("xxxxxxxxxx ".to_owned()),
            EditorCommand::InsertNewline,
            EditorCommand::InsertText("mid line here".to_owned()),
            EditorCommand::Backspace,
            EditorCommand::Undo,
            EditorCommand::Undo,
        ];
        for command in commands {
            editor.handle(command).unwrap();
            let frame = editor.frame(&viewport);
            let mut fresh = Editor::with_config(
                kestrel_buffer::Buffer::from_text(&editor.buffer().text()),
                config.clone(),
            );
            fresh
                .handle(EditorCommand::SetSelections(editor.selections().clone()))
                .unwrap();
            let expected = fresh.frame(&viewport);
            assert_eq!(frame, expected, "wrap frame after edit diverged");
            assert!(encode(&frame).is_ok());
        }
    }

    #[test]
    fn wrap_span_at_line_boundaries_stays_in_sync() {
        // Regression: the wrap splice span must be command-exact at
        // line boundaries. Inserting at a line end must not drop the
        // next line from the map; deleting the newline (forward at
        // content end, backspace at next line start) must join lines.
        let config = crate::view::EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = Editor::with_config(
            kestrel_buffer::Buffer::from_text("ab\ncd\nef"),
            config.clone(),
        );
        let viewport = Viewport::new(0, 6, 120.0);
        let _ = editor.frame(&viewport); // builds the map

        let at = |pos: usize| {
            let mut set = SelectionSet::default();
            set.add(Selection::cursor(pos));
            EditorCommand::SetSelections(set)
        };
        let commands = [
            at(2), // content end of line 0
            EditorCommand::InsertText("x".to_owned()),
            at(3),                        // still content end of line 0 ("abx")
            EditorCommand::DeleteForward, // deletes '\n', joins line 1
            at(0),
            EditorCommand::InsertText("y".to_owned()),
            at(7),                    // start of last line in "yabxcd\nef"
            EditorCommand::Backspace, // deletes the '\n', joining lines
            EditorCommand::Undo,
            EditorCommand::Undo,
        ];
        for command in commands {
            editor.handle(command).unwrap();
            let frame = editor.frame(&viewport);
            let mut fresh = Editor::with_config(
                kestrel_buffer::Buffer::from_text(&editor.buffer().text()),
                config.clone(),
            );
            fresh
                .handle(EditorCommand::SetSelections(editor.selections().clone()))
                .unwrap();
            assert_eq!(frame, fresh.frame(&viewport), "boundary edit desynced wrap");
        }
        assert_eq!(editor.buffer().text(), "abxcd\nef");
    }

    #[test]
    fn long_lines_clip_glyphs_to_the_viewport() {
        // #409: a 5,000-char line in a 400pt viewport encodes only
        // the columns that fit (+ one margin column), so the blob
        // is O(viewport), not O(line length).
        let text = format!("{}\nshort", "x".repeat(5_000));
        let mut editor = Editor::from_text(&text);
        let frame = editor.frame(&Viewport::new(0, 2, 400.0));
        let fg = FrameTheme::default().foreground;
        let text_glyphs: usize = frame
            .primitives
            .iter()
            .map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == fg => glyphs.len(),
                _ => 0,
            })
            .sum();
        let advance = editor.char_advance();
        let text_width = 400.0 - editor.gutter_width();
        let max_line_glyphs = (text_width / advance) as usize + 2;
        assert!(
            text_glyphs <= max_line_glyphs + 5,
            "clipped line + \"short\": {text_glyphs} glyphs, fit ~= {max_line_glyphs}"
        );
        // The visible prefix is intact: glyphs are the line's first
        // chars (monospace shaper ids are the scalars).
        let first_ids: Vec<u32> = frame
            .primitives
            .iter()
            .filter_map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, rgba, .. } if *rgba == fg => {
                    glyphs.first().map(|g| g.glyph_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(first_ids.first(), Some(&u32::from(b'x')));
        let blob = encode(&frame).unwrap();
        assert!(
            blob.len() < 4_000,
            "blob must be O(viewport), got {} bytes",
            blob.len()
        );
        assert_eq!(decode(&blob).unwrap(), frame);
    }

    #[test]
    fn selection_rects_clip_to_the_viewport() {
        // #409: selecting a whole 5,000-char line emits a rect
        // clipped to the text width, not one ~42,000pt wide.
        let text = "x".repeat(5_000);
        let mut editor = Editor::from_text(&text);
        let mut set = SelectionSet::default();
        set.add(Selection {
            anchor: 0,
            head: 5_000,
        });
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let theme = FrameTheme::default();
        let text_width = 400.0 - editor.gutter_width();
        let rects: Vec<_> = frame
            .primitives
            .iter()
            .filter_map(|p| match p {
                EncodedPrimitive::Rect { x, w, rgba, .. } if *rgba == theme.selection => {
                    Some((*x, *w))
                }
                _ => None,
            })
            .collect();
        assert_eq!(rects.len(), 1, "{rects:?}");
        assert!((rects[0].0 - editor.gutter_width()).abs() < 1e-4);
        assert!(
            rects[0].1 <= text_width + 1e-4,
            "selection width {} clipped to text width {text_width}",
            rects[0].1
        );
    }

    #[test]
    fn caret_past_the_clip_edge_is_still_emitted() {
        // #409 decision: carets are single 16-byte primitives, so a
        // caret past the clip edge is kept (the shell clips it
        // against the viewport when compositing) rather than the
        // frame silently dropping the insertion point.
        // #509 refinement: past the *shaping* prefix the caret is
        // still emitted, but its x clamps to the laid prefix width
        // instead of the exact column x — bounding shaping work on
        // giant lines is worth more than exact off-screen geometry
        // the shell clips away anyway.
        let text = "x".repeat(5_000);
        let mut editor = Editor::from_text(&text);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(4_999));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let carets = caret_primitives(&frame);
        assert_eq!(carets.len(), 1);
        match carets[0] {
            EncodedPrimitive::Caret { x, .. } => {
                assert!(*x > 400.0, "caret x stays off-screen: {x}");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn giant_single_line_shapes_only_a_prefix() {
        // Regression (issue #509): a 1 MB single line must not be
        // shaped in full. The visible glyphs are the encode-clipped
        // prefix either way; the shaping bound is pinned through
        // the helpers plus the caret clamp above. Here: frame
        // succeeds, shows the line's first glyphs, and a caret at
        // the far end is still emitted (clamped x, off-screen).
        let text = "x".repeat(1024 * 1024);
        let mut editor = Editor::from_text(&text);
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        let text_glyphs: usize = frame
            .primitives
            .iter()
            .filter_map(|p| match p {
                EncodedPrimitive::GlyphRun { rgba, glyphs, .. }
                    if *rgba == FrameTheme::default().foreground =>
                {
                    Some(glyphs.len())
                }
                _ => None,
            })
            .sum();
        let advance = editor.char_advance();
        let fit = ((400.0 - editor.gutter_width()) / advance) as usize + 2;
        assert!(
            text_glyphs <= fit + 5,
            "visible glyphs bounded by viewport: {text_glyphs} vs fit {fit}"
        );

        let mut set = SelectionSet::default();
        set.add(Selection::cursor(text.len()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 1, 400.0));
        assert_eq!(caret_primitives(&frame).len(), 1);
    }

    #[test]
    fn giant_single_line_wrapped_shapes_segments_only() {
        // Wrapped twin of the unwrapped regression (issue #509):
        // rows shape only up to their segment end, and a caret at
        // a segment boundary still lands on exactly one row.
        let text = "x".repeat(200_000);
        let mut editor = Editor::from_text(&text);
        editor.set_wrap_enabled(true);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(0));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        let frame = editor.frame(&Viewport::new(0, 5, 400.0));
        assert_eq!(caret_primitives(&frame).len(), 1);
        assert!(encode(&frame).is_ok());
    }

    #[test]
    fn shape_prefix_helpers_bound_the_work() {
        // Budget: ~8x the columns that fit, floored at 1024; bogus
        // advances disable clipping instead of guessing.
        assert_eq!(shape_prefix_chars(800.0, 8.0), 1024);
        assert_eq!(shape_prefix_chars(800.0, 0.0), usize::MAX);
        assert_eq!(shape_prefix_chars(800.0, f32::NAN), usize::MAX);
        assert_eq!(shape_prefix_chars(f32::INFINITY, 8.0), usize::MAX);

        // ASCII slicing and multibyte boundary handling agree.
        assert_eq!(clip_to_prefix("abcdef", 3), "abc");
        assert_eq!(clip_to_prefix("abc", 3), "abc");
        assert_eq!(clip_to_prefix("abc", usize::MAX), "abc");
        assert_eq!(clip_to_prefix("éééé", 2), "éé");
        assert_eq!(clip_to_prefix("éééé", 0), "");
        // Budget stops at char boundaries, never mid-scalar.
        assert_eq!(clip_to_prefix("aébc", 2), "aé");
    }

    #[test]
    fn degenerate_viewports_encode_without_panicking() {
        let mut editor = Editor::from_text("abc\ndef");
        for vp in [
            Viewport::new(0, 0, 400.0),
            Viewport::new(usize::MAX, 10, 400.0),
            Viewport::new(0, usize::MAX, 400.0),
            Viewport::new(0, 5, f32::NAN),
            Viewport::new(0, 5, f32::INFINITY),
            Viewport::new(0, 5, -10.0),
            Viewport::new(0, 5, 0.0),
        ] {
            let frame = editor.frame(&vp);
            assert!(encode(&frame).is_ok(), "viewport {vp:?}");
            assert_eq!(decode(&encode(&frame).unwrap()).unwrap(), frame);
        }
        // Empty document.
        let mut empty = Editor::from_text("");
        let frame = empty.frame(&Viewport::new(0, 3, 200.0));
        assert!(encode(&frame).is_ok());
        assert_eq!(caret_primitives(&frame).len(), 1);
    }

    #[test]
    fn keystroke_then_frame_shows_the_new_glyph() {
        let mut editor = Editor::from_text("ac");
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(1));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::InsertText("b".to_owned()))
            .unwrap();
        let frame = editor.frame(&Viewport::new(0, 1, 300.0));
        let ids: Vec<u32> = frame
            .primitives
            .iter()
            .flat_map(|p| match p {
                EncodedPrimitive::GlyphRun { glyphs, .. } => {
                    glyphs.iter().map(|g| g.glyph_id).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        assert!(
            ids.contains(&(u32::from(b'b'))),
            "typed glyph present: {ids:?}"
        );
        assert_eq!(editor.buffer().text(), "abc");
    }

    mod props {
        use super::*;
        use crate::view::EditorCommand;
        use proptest::prelude::*;

        const TOKENS: &[&str] = &["a", "let x = 1;", "\t", "中", "e\u{301}", "👍", " ", "word"];

        fn doc_strategy() -> impl Strategy<Value = String> {
            prop::collection::vec(prop::sample::select(TOKENS), 0..24)
                .prop_map(|tokens| tokens.join(""))
        }

        fn docs_strategy() -> impl Strategy<Value = String> {
            prop::collection::vec(doc_strategy(), 0..6).prop_map(|lines| lines.join("\n"))
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// Any document + viewport (including absurd widths) frames,
            /// encodes, and round-trips through the wire decoder.
            #[test]
            fn arbitrary_docs_and_viewports_round_trip(
                doc in docs_strategy(),
                first_row in 0..8usize,
                row_count in 0..8usize,
                width_bits in any::<u32>(),
                wrap in any::<bool>(),
            ) {
                prop_assume!(row_count <= 8);
                let config = crate::view::EditorConfig {
                    wrap_enabled: wrap,
                    ..Default::default()
                };
                let mut editor = Editor::with_config(
                    kestrel_buffer::Buffer::from_text(&doc),
                    config,
                );
                let width = f32::from_bits(width_bits);
                let viewport = Viewport::new(first_row, row_count, width);
                let frame = editor.frame(&viewport);
                let blob = encode(&frame).expect("frame encodes");
                prop_assert_eq!(decode(&blob).expect("frame decodes"), frame.clone());
                // Glyph runs never carry non-finite offsets (encode
                // already proved finiteness, but assert the run x too).
                for p in &frame.primitives {
                    if let EncodedPrimitive::GlyphRun { x, y, glyphs, .. } = p {
                        prop_assert!(x.is_finite() && y.is_finite());
                        for g in glyphs {
                            prop_assert!(g.dx.is_finite() && g.dy.is_finite());
                        }
                    }
                }
            }

            /// Insert-then-undo through handle() is an exact round trip
            /// for arbitrary documents and cursor placements.
            #[test]
            fn handle_insert_undo_round_trip(
                doc in docs_strategy(),
                raw_pos in 0..40usize,
            ) {
                let len = doc.chars().count();
                let pos = if len == 0 { 0 } else { raw_pos % (len + 1) };
                let mut editor = Editor::from_text(&doc);
                let mut set = SelectionSet::default();
                set.add(Selection::cursor(pos));
                editor.handle(EditorCommand::SetSelections(set)).unwrap();
                editor.handle(EditorCommand::InsertText("z".to_owned())).unwrap();
                prop_assert!(editor.buffer().len_chars() == len + 1);
                editor.handle(EditorCommand::Undo).unwrap();
                prop_assert_eq!(editor.buffer().text(), doc.clone());
                prop_assert_eq!(
                    editor.selections().as_slice().first().map(|s| s.head),
                    Some(pos)
                );
            }
        }
    }
}
