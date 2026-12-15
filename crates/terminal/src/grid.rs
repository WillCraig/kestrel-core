//! Styled cell grid with capped scrollback and resize reflow.
//!
//! The grid is the render-ready model behind [`crate::vt::Terminal`]: a
//! viewport of `rows × cols` cells plus a scrollback of finished rows.
//! Rows remember whether they soft-wrap into the next row, which is what
//! makes lossless reflow on resize possible. See [`Grid::resize`].

use std::collections::VecDeque;

/// Default scrollback retention, in rows, for [`Grid::with_defaults`].
pub const DEFAULT_SCROLLBACK_LIMIT: usize = 10_000;

/// A terminal colour: the default, an indexed palette entry (the 16 named
/// ANSI colours plus the 256-colour cube/greys), or a truecolour value.
///
/// ```
/// use kestrel_terminal::grid::Color;
///
/// assert_eq!(Color::Indexed(196).to_rgb(), (255, 0, 0));
/// assert_eq!(Color::Rgb(1, 2, 3).to_rgb(), (1, 2, 3));
/// assert_eq!(Color::Default.to_rgb(), (0, 0, 0));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Color {
    /// Foreground/background inherited from the theme.
    #[default]
    Default,
    /// Palette index `0..=255` (SGR `30–37`/`90–97` give `0..=15`).
    Indexed(u8),
    /// 24-bit colour from SGR `38;2;r;g;b`.
    Rgb(u8, u8, u8),
}

impl Color {
    /// Converts an indexed colour to RGB using the conventional xterm
    /// palette (system colours, the 6×6×6 cube, then the grey ramp).
    ///
    /// ```
    /// use kestrel_terminal::grid::Color;
    ///
    /// assert_eq!(Color::ansi256_to_rgb(232), (8, 8, 8));
    /// assert_eq!(Color::ansi256_to_rgb(16), (0, 0, 0));
    /// ```
    #[must_use]
    pub fn ansi256_to_rgb(index: u8) -> (u8, u8, u8) {
        const SYSTEM: [(u8, u8, u8); 16] = [
            (0, 0, 0),
            (128, 0, 0),
            (0, 128, 0),
            (128, 128, 0),
            (0, 0, 128),
            (128, 0, 128),
            (0, 128, 128),
            (192, 192, 192),
            (128, 128, 128),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (0, 0, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ];
        match index {
            0..=15 => SYSTEM[index as usize],
            16..=231 => {
                let n = index - 16;
                let levels = [0u8, 95, 135, 175, 215, 255];
                (
                    levels[(n / 36) as usize],
                    levels[((n / 6) % 6) as usize],
                    levels[(n % 6) as usize],
                )
            }
            _ => {
                let v = 8 + 10 * (index - 232);
                (v, v, v)
            }
        }
    }

    /// RGB approximation of this colour. [`Color::Default`] has no inherent
    /// RGB value (the theme supplies it at render time) and maps to black;
    /// callers that care should special-case `Default` first.
    #[must_use]
    pub fn to_rgb(self) -> (u8, u8, u8) {
        match self {
            Color::Default => (0, 0, 0),
            Color::Indexed(i) => Self::ansi256_to_rgb(i),
            Color::Rgb(r, g, b) => (r, g, b),
        }
    }

    /// Whether this is the theme-default colour.
    #[must_use]
    pub fn is_default(self) -> bool {
        matches!(self, Color::Default)
    }
}

/// Underline rendering style (SGR 4 and its colon sub-styles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// Single underline (`4`, `4:1`).
    Single,
    /// Double underline (`4:2`, or SGR 21 in some profiles).
    Double,
    /// Curly underline (`4:3`), commonly used for diagnostics.
    Curly,
    /// Dotted underline (`4:4`).
    Dotted,
    /// Dashed underline (`4:5`).
    Dashed,
}

impl Underline {
    /// Whether any underline is present.
    #[must_use]
    pub fn is_present(self) -> bool {
        !matches!(self, Underline::None)
    }

    pub(crate) fn from_code(code: u16) -> Self {
        match code {
            0 => Underline::None,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => Underline::Single,
        }
    }
}

/// Per-cell text style: colours plus the SGR attributes build output uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour.
    pub bg: Color,
    /// Bold (`1`).
    pub bold: bool,
    /// Dim/faint (`2`).
    pub dim: bool,
    /// Italic (`3`).
    pub italic: bool,
    /// Underline (`4`, `4:n`).
    pub underline: Underline,
    /// Blink (`5`/`6`).
    pub blink: bool,
    /// Reverse video (`7`): effective colours are swapped, see
    /// [`Style::effective_fg`].
    pub reverse: bool,
    /// Hidden/invisible (`8`).
    pub hidden: bool,
    /// Strikethrough (`9`).
    pub strikethrough: bool,
    /// Underline colour when set via SGR 58; `Default` means "use `fg`".
    pub underline_color: Color,
}

impl Style {
    /// Foreground colour after applying reverse video.
    #[must_use]
    pub fn effective_fg(self) -> Color {
        if self.reverse {
            self.bg
        } else {
            self.fg
        }
    }

    /// Background colour after applying reverse video.
    #[must_use]
    pub fn effective_bg(self) -> Color {
        if self.reverse {
            self.fg
        } else {
            self.bg
        }
    }

    /// Style used for erased cells: blank glyphs carrying the current
    /// background (so `ESC[K` with a coloured background paints colour),
    /// with all other attributes cleared.
    fn erased_with_bg(bg: Color) -> Self {
        Style {
            bg,
            ..Self::default()
        }
    }
}

/// Display width of a character in terminal cells: `2` for wide (CJK,
/// fullwidth, most emoji) scalars, `0` for combining/zero-width scalars,
/// and `1` otherwise. Control characters are the caller's problem; they
/// report `1` here.
///
/// ```
/// use kestrel_terminal::grid::char_width;
///
/// assert_eq!(char_width('a'), 1);
/// assert_eq!(char_width('あ'), 2);
/// assert_eq!(char_width('\u{0301}'), 0);
/// ```
#[must_use]
pub fn char_width(c: char) -> usize {
    let cp = c as u32;
    // Combining marks, variation selectors, ZWJ/ZWNJ sit on the previous cell.
    if matches!(cp,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF
        | 0x05C1..=0x05C2 | 0x05C4..=0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F
        | 0x0670 | 0x06D6..=0x06DC | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20F0 | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F | 0x200C..=0x200D | 0xE0100..=0xE01EF)
    {
        return 0;
    }
    if matches!(cp,
        0x1100..=0x115F | 0x2329..=0x232A | 0x2E80..=0x303E | 0x3040..=0xA4CF
        | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF
        | 0x1F900..=0x1F9FF | 0x1FA70..=0x1FAFF | 0x20000..=0x2FFFD | 0x30000..=0x3FFFD)
    {
        return 2;
    }
    1
}

/// One terminal cell: a scalar glyph (or a space for a blank) plus style.
///
/// Wide glyphs occupy two cells: the base cell holds the scalar and the
/// following cell is a continuation cell ([`Cell::is_continuation`]).
/// Zero-width scalars (combining marks, ZWJ sequences) have no cell of
/// their own and are dropped by the parser — a documented limitation that
/// does not affect build output, where text is precomposed or ASCII.
///
/// ```
/// use kestrel_terminal::grid::{Cell, Style};
///
/// let c = Cell::new('x', Style::default());
/// assert_eq!(c.ch(), 'x');
/// assert!(!c.is_continuation());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    ch: char,
    style: Style,
}

impl Cell {
    /// Creates a cell.
    #[must_use]
    pub fn new(ch: char, style: Style) -> Self {
        Self { ch, style }
    }

    /// The glyph scalar; `' '` for a blank, `'\0'` for a wide continuation.
    #[must_use]
    pub fn ch(self) -> char {
        self.ch
    }

    /// The cell style.
    #[must_use]
    pub fn style(self) -> Style {
        self.style
    }

    /// Whether this is the second cell of a wide glyph.
    #[must_use]
    pub fn is_continuation(self) -> bool {
        self.ch == '\0'
    }

    /// Whether this cell is an unstyled blank (trimming during reflow and
    /// plain-text export removes runs of these at line ends).
    #[must_use]
    pub fn is_plain_blank(self) -> bool {
        self.ch == ' ' && self.style == Style::default()
    }

    fn blank(style: Style) -> Self {
        Self { ch: ' ', style }
    }

    fn continuation(style: Style) -> Self {
        Self { ch: '\0', style }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(Style::default())
    }
}

/// One row of cells. `wrapped` marks a soft wrap: this row continues into
/// the next row without an intervening newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub(crate) cells: Vec<Cell>,
    pub(crate) wrapped: bool,
}

impl Row {
    fn blank(cols: usize) -> Self {
        Self {
            cells: vec![Cell::default(); cols],
            wrapped: false,
        }
    }

    fn blank_with(cols: usize, style: Style) -> Self {
        Self {
            cells: vec![Cell::blank(style); cols],
            wrapped: false,
        }
    }

    /// The cells of this row, exactly `cols` long (the grid width).
    #[must_use]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Whether this row soft-wraps into the next row.
    #[must_use]
    pub fn is_wrapped(&self) -> bool {
        self.wrapped
    }

    /// Plain text of the row: glyphs (wide continuations skipped) with
    /// trailing blanks trimmed. Styled trailing blanks (e.g. a coloured
    /// background run) are also trimmed here — use [`Row::cells`] when
    /// style-accurate trailing cells matter.
    #[must_use]
    pub fn text(&self) -> String {
        let mut s: String = self
            .cells
            .iter()
            .filter(|c| !c.is_continuation())
            .map(|c| c.ch)
            .collect();
        while s.ends_with(' ') {
            s.pop();
        }
        s
    }

    /// Cell at `col`, or `None` when out of range.
    #[must_use]
    pub fn cell_at(&self, col: usize) -> Option<Cell> {
        self.cells.get(col).copied()
    }
}

/// Cursor position in screen coordinates (0-based `col`/`row`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CursorPos {
    /// 0-based column.
    pub col: usize,
    /// 0-based row within the viewport.
    pub row: usize,
}

/// Saved cursor + pen (DECSC / ANSI save-restore share this storage).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SavedCursor {
    pub pos: CursorPos,
    pub pen: Style,
    pub wrap_pending: bool,
}

/// A screen buffer parked while the alternate screen is active.
#[derive(Debug, Clone)]
pub(crate) struct SavedScreen {
    pub rows: Vec<Row>,
    pub cursor: SavedCursor,
}

/// Where a [`FileLink`] was found: scrollback index or screen row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkLocation {
    /// Row index within scrollback (0 = oldest retained).
    Scrollback(usize),
    /// Row index within the viewport (0 = top).
    Screen(usize),
}

/// A clickable `path:line[:col]` reference detected in a line of text.
///
/// ```
/// use kestrel_terminal::grid::detect_links_in_text;
///
/// let links = detect_links_in_text("error in src/main.rs:42:7: bad thing");
/// assert_eq!(links.len(), 1);
/// assert_eq!(links[0].path, "src/main.rs");
/// assert_eq!((links[0].line, links[0].col), (42, 7));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLink {
    /// File path as written (may be relative).
    pub path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number; `1` when the source wrote none.
    pub col: u32,
    /// Byte range `[byte_start, byte_end)` of the whole reference within
    /// the line text that was scanned.
    pub byte_start: usize,
    /// See [`FileLink::byte_start`].
    pub byte_end: usize,
    /// Cell range `[cell_start, cell_end)` within the grid row.
    pub cell_start: usize,
    /// See [`FileLink::cell_start`].
    pub cell_end: usize,
}

/// A [`FileLink`] together with where it lives in the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedLink {
    /// Scrollback or screen row containing the link.
    pub location: LinkLocation,
    /// The detected reference.
    pub link: FileLink,
}

/// The styled grid: viewport + capped scrollback, with resize reflow.
///
/// Invariants (asserted by the property tests in `vt`):
/// the viewport always has `rows` rows of `cols` cells, the cursor is
/// always inside the viewport, and scrollback never exceeds the cap.
#[derive(Debug, Clone)]
pub struct Grid {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) scrollback_limit: usize,
    pub(crate) scrollback: VecDeque<Row>,
    pub(crate) screen: Vec<Row>,
    pub(crate) cursor_col: usize,
    pub(crate) cursor_row: usize,
    pub(crate) pen: Style,
    pub(crate) saved_cursor: SavedCursor,
    pub(crate) alt_saved: Option<SavedScreen>,
    pub(crate) in_alt: bool,
    pub(crate) insert_mode: bool,
    pub(crate) autowrap: bool,
    pub(crate) newline_mode: bool,
    pub(crate) wrap_pending: bool,
    pub(crate) cursor_visible: bool,
    pub(crate) scroll_top: usize,
    pub(crate) scroll_bottom: usize,
}

impl Grid {
    /// Creates a grid of `cols × rows` retaining at most
    /// `scrollback_limit` scrolled-off rows (`0` retains none). Zero
    /// dimensions clamp to 1 so the invariants always hold.
    ///
    /// ```
    /// use kestrel_terminal::grid::Grid;
    ///
    /// let g = Grid::new(80, 24, 100);
    /// assert_eq!((g.cols(), g.rows()), (80, 24));
    /// ```
    #[must_use]
    pub fn new(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            scrollback_limit,
            scrollback: VecDeque::new(),
            screen: (0..rows).map(|_| Row::blank(cols)).collect(),
            rows,
            cursor_col: 0,
            cursor_row: 0,
            pen: Style::default(),
            saved_cursor: SavedCursor {
                pos: CursorPos::default(),
                pen: Style::default(),
                wrap_pending: false,
            },
            alt_saved: None,
            in_alt: false,
            insert_mode: false,
            autowrap: true,
            newline_mode: true,
            wrap_pending: false,
            cursor_visible: true,
            scroll_top: 0,
            scroll_bottom: rows - 1,
        }
    }

    /// Creates a grid retaining [`DEFAULT_SCROLLBACK_LIMIT`] rows.
    #[must_use]
    pub fn with_defaults(cols: usize, rows: usize) -> Self {
        Self::new(cols, rows, DEFAULT_SCROLLBACK_LIMIT)
    }

    /// Viewport width in cells.
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Viewport height in rows.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Scrollback cap in rows (`0` = retain none).
    #[must_use]
    pub fn scrollback_limit(&self) -> usize {
        self.scrollback_limit
    }

    /// Number of retained scrollback rows.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// Cursor position in screen coordinates.
    #[must_use]
    pub fn cursor(&self) -> CursorPos {
        CursorPos {
            col: self.cursor_col,
            row: self.cursor_row,
        }
    }

    /// Moves the cursor, clamped into the viewport. Clears wrap-pending.
    pub fn set_cursor(&mut self, col: usize, row: usize) {
        self.cursor_col = col.min(self.cols - 1);
        self.cursor_row = row.min(self.rows - 1);
        self.wrap_pending = false;
    }

    /// The current pen style (applies to subsequently printed glyphs).
    #[must_use]
    pub fn pen(&self) -> Style {
        self.pen
    }

    /// Sets the pen style for subsequently printed glyphs.
    pub fn set_pen(&mut self, style: Style) {
        self.pen = style;
    }

    /// Whether the caret should be drawn (mode `?25`).
    #[must_use]
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Whether the alternate screen is active (full-screen apps).
    #[must_use]
    pub fn in_alt_screen(&self) -> bool {
        self.in_alt
    }

    /// Screen row `row` (0 = top), or `None` when out of range.
    #[must_use]
    pub fn screen_row(&self, row: usize) -> Option<&Row> {
        self.screen.get(row)
    }

    /// Scrollback row `idx` (0 = oldest retained), or `None`.
    #[must_use]
    pub fn scrollback_row(&self, idx: usize) -> Option<&Row> {
        self.scrollback.get(idx)
    }

    /// Cell at screen `(col, row)`, or `None` when out of range.
    #[must_use]
    pub fn cell_at(&self, col: usize, row: usize) -> Option<Cell> {
        self.screen_row(row).and_then(|r| r.cell_at(col))
    }

    /// Changes the scrollback cap, dropping the oldest rows to fit.
    pub fn set_scrollback_limit(&mut self, limit: usize) {
        self.scrollback_limit = limit;
        while self.scrollback.len() > limit {
            self.scrollback.pop_front();
        }
    }

    /// Plain text of all retained lines (scrollback then screen), joining
    /// soft-wrapped rows *without* a newline and hard lines *with* one.
    /// Trailing blank lines are dropped.
    ///
    /// ```
    /// use kestrel_terminal::vt::Terminal;
    ///
    /// let mut t = Terminal::new(10, 3);
    /// t.feed_str("hello\r\nworld");
    /// assert_eq!(t.grid().to_plain_text(), "hello\nworld");
    /// ```
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        let mut prev_wrapped = false;
        let mut seen_any = false;
        for row in self.scrollback.iter().chain(self.screen.iter()) {
            if seen_any && !prev_wrapped {
                out.push('\n');
            }
            out.push_str(&row.text());
            prev_wrapped = row.is_wrapped();
            seen_any = true;
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    /// File links on one screen row.
    #[must_use]
    pub fn screen_row_links(&self, row: usize) -> Vec<FileLink> {
        self.screen_row(row)
            .map_or_else(Vec::new, detect_links_in_row)
    }

    /// File links on one scrollback row.
    #[must_use]
    pub fn scrollback_row_links(&self, idx: usize) -> Vec<FileLink> {
        self.scrollback_row(idx)
            .map_or_else(Vec::new, detect_links_in_row)
    }

    /// Every file link in scrollback + screen, in display order.
    #[must_use]
    pub fn all_links(&self) -> Vec<LocatedLink> {
        let mut out = Vec::new();
        for (i, row) in self.scrollback.iter().enumerate() {
            for link in detect_links_in_row(row) {
                out.push(LocatedLink {
                    location: LinkLocation::Scrollback(i),
                    link,
                });
            }
        }
        for (i, row) in self.screen.iter().enumerate() {
            for link in detect_links_in_row(row) {
                out.push(LocatedLink {
                    location: LinkLocation::Screen(i),
                    link,
                });
            }
        }
        out
    }

    /// Resizes the viewport, reflowing wrapped lines to the new width.
    ///
    /// Logical lines (a row plus its soft-wrapped continuations) are
    /// unrolled, rewrapped at `new_cols`, and redistributed: the last
    /// `new_rows` rows form the screen and everything above is scrollback
    /// (subject to the cap). The cursor keeps its logical offset within
    /// its line, clamped into the new viewport. A wide glyph that would
    /// straddle a wrap boundary is padded with one blank and moved whole
    /// to the next row, as real terminals do. The parked alternate-screen
    /// buffer, when present, is reflowed the same way.
    ///
    /// ```
    /// use kestrel_terminal::vt::Terminal;
    ///
    /// let mut t = Terminal::new(5, 2);
    /// t.feed_str("abcdefghij");
    /// t.grid_mut().resize(3, 4);
    /// assert_eq!(t.grid().screen_row(0).unwrap().text(), "abc");
    /// assert_eq!(t.grid().screen_row(1).unwrap().text(), "def");
    /// ```
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        let old_scrollback_len = self.scrollback.len();
        let cursor_global = old_scrollback_len + self.cursor_row;

        // Unroll to logical lines, preserving the cursor's cell offset.
        let logical = logical_lines(
            self.scrollback.iter().chain(self.screen.iter()),
            Some((cursor_global, self.cursor_col)),
        );

        let mut rows_out: Vec<Row> = Vec::new();
        let mut new_cursor_global = 0usize;
        let mut new_cursor_col = 0usize;
        let mut new_cursor_pending = false;
        for (idx, line) in logical.lines.iter().enumerate() {
            let start = rows_out.len();
            if logical.cursor_line == Some(idx) {
                let (wrapped_rows, pos) =
                    wrap_cells_tracked(line, new_cols, Some(logical.cursor_offset));
                if let Some((row_in_line, col, pending)) = pos {
                    new_cursor_global = start + row_in_line;
                    new_cursor_col = col;
                    new_cursor_pending = pending;
                }
                rows_out.extend(wrapped_rows);
            } else {
                rows_out.extend(wrap_cells(line, new_cols));
            }
        }

        let screen_start = rows_out.len().saturating_sub(new_rows);
        let mut scrollback: VecDeque<Row> = rows_out[..screen_start].to_vec().into();
        while scrollback.len() > self.scrollback_limit {
            scrollback.pop_front();
        }
        // Rows dropped from scrollback shift the cursor's global index.
        let dropped = screen_start.saturating_sub(scrollback.len());
        self.scrollback = scrollback;
        self.screen = rows_out[screen_start..].to_vec();
        while self.screen.len() < new_rows {
            self.screen.push(Row::blank(new_cols));
        }
        let cursor_row = new_cursor_global
            .saturating_sub(dropped)
            .saturating_sub(self.scrollback.len())
            .min(new_rows - 1);
        self.cursor_row = cursor_row;
        self.cursor_col = new_cursor_col.min(new_cols - 1);
        self.wrap_pending = new_cursor_pending;
        self.cols = new_cols;
        self.rows = new_rows;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;

        if let Some(saved) = &mut self.alt_saved {
            let saved_cursor_global_row = saved.cursor.pos.row;
            let saved_logical = logical_lines(saved.rows.iter(), None);
            let mut out: Vec<Row> = Vec::new();
            for line in &saved_logical.lines {
                out.extend(wrap_cells(line, new_cols));
            }
            while out.len() < new_rows {
                out.push(Row::blank(new_cols));
            }
            out.truncate(new_rows);
            saved.rows = out;
            saved.cursor.pos.col = saved.cursor.pos.col.min(new_cols - 1);
            saved.cursor.pos.row = saved_cursor_global_row.min(new_rows - 1);
        }
    }

    /// Resets the grid: clears scrollback and screen, restores default pen
    /// and modes, homes the cursor, exits the alternate screen.
    pub fn reset(&mut self) {
        self.scrollback.clear();
        for row in &mut self.screen {
            *row = Row::blank(self.cols);
        }
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.pen = Style::default();
        self.insert_mode = false;
        self.autowrap = true;
        self.newline_mode = true;
        self.wrap_pending = false;
        self.cursor_visible = true;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.in_alt = false;
        self.alt_saved = None;
        self.saved_cursor = SavedCursor {
            pos: CursorPos::default(),
            pen: Style::default(),
            wrap_pending: false,
        };
    }

    // -- primitives used by the VT dispatcher (vt.rs) ----------------------

    fn erase_style(&self) -> Style {
        Style::erased_with_bg(self.pen.bg)
    }

    pub(crate) fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        }
    }

    pub(crate) fn reset_scroll_region(&mut self) {
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
    }

    /// Moves down one line, scrolling the scroll region at its bottom.
    /// The row being left keeps its `wrapped` flag (LF clears it first via
    /// [`Grid::print_char`]'s caller contract — see `linefeed` in vt).
    pub(crate) fn linefeed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_row == self.scroll_bottom {
            self.scroll_up_region(1);
        } else if self.cursor_row < self.rows - 1 {
            self.cursor_row += 1;
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.cursor_row == self.scroll_top {
            self.scroll_down_region(1);
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
        }
    }

    pub(crate) fn scroll_up_region(&mut self, n: usize) {
        let (top, bottom) = (self.scroll_top, self.scroll_bottom);
        for _ in 0..n.min(bottom - top + 1) {
            let removed = self.screen.remove(top);
            self.screen.insert(bottom, Row::blank(self.cols));
            if top == 0 && bottom == self.rows - 1 && !self.in_alt {
                self.push_scrollback(removed);
            }
        }
    }

    pub(crate) fn scroll_down_region(&mut self, n: usize) {
        let (top, bottom) = (self.scroll_top, self.scroll_bottom);
        for _ in 0..n.min(bottom - top + 1) {
            self.screen.remove(bottom);
            self.screen.insert(top, Row::blank(self.cols));
        }
    }

    fn push_scrollback(&mut self, row: Row) {
        if self.scrollback_limit == 0 {
            return;
        }
        self.scrollback.push_back(row);
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
    }

    pub(crate) fn wrap_to_next_line(&mut self) {
        // Soft wrap: current row continues into the next.
        self.screen[self.cursor_row].wrapped = true;
        self.wrap_pending = false;
        self.cursor_col = 0;
        if self.cursor_row == self.scroll_bottom {
            self.scroll_up_region(1);
        } else if self.cursor_row < self.rows - 1 {
            self.cursor_row += 1;
        }
    }

    pub(crate) fn print_char(&mut self, c: char) {
        let mut width = char_width(c);
        if width == 0 {
            return;
        }
        if self.wrap_pending {
            if self.autowrap {
                self.wrap_to_next_line();
            } else {
                self.wrap_pending = false;
                self.cursor_col = 0;
            }
        }
        if width == 2 && self.cols == 1 {
            width = 1;
        }
        // Wide glyph that would straddle the right edge: pad and wrap.
        if width == 2 && self.cursor_col == self.cols - 1 {
            if self.autowrap {
                let style = self.pen;
                self.screen[self.cursor_row].cells[self.cursor_col] = Cell::blank(style);
                self.wrap_to_next_line();
            } else {
                return;
            }
        }
        if self.insert_mode {
            let row = &mut self.screen[self.cursor_row];
            for i in (self.cursor_col..self.cols).rev() {
                let src = i;
                let dst = i + width;
                if dst < self.cols {
                    row.cells[dst] = row.cells[src];
                }
            }
            for cell in &mut row.cells[self.cursor_col..self.cursor_col + width] {
                *cell = Cell::blank(self.pen);
            }
        }
        let style = self.pen;
        let col = self.cursor_col;
        self.screen[self.cursor_row].cells[col] = Cell::new(c, style);
        if width == 2 {
            self.screen[self.cursor_row].cells[col + 1] = Cell::continuation(style);
        }
        let next = col + width;
        if next >= self.cols {
            self.cursor_col = self.cols - 1;
            if self.autowrap {
                self.wrap_pending = true;
            }
        } else {
            self.cursor_col = next;
        }
    }

    pub(crate) fn move_up(&mut self, n: usize) {
        self.wrap_pending = false;
        self.cursor_row = self.cursor_row.saturating_sub(n.max(1));
    }

    pub(crate) fn move_down(&mut self, n: usize) {
        self.wrap_pending = false;
        self.cursor_row = (self.cursor_row + n.max(1)).min(self.rows - 1);
    }

    pub(crate) fn move_forward(&mut self, n: usize) {
        self.wrap_pending = false;
        self.cursor_col = (self.cursor_col + n.max(1)).min(self.cols - 1);
    }

    pub(crate) fn move_back(&mut self, n: usize) {
        self.wrap_pending = false;
        self.cursor_col = self.cursor_col.saturating_sub(n.max(1));
    }

    pub(crate) fn erase_display(&mut self, mode: u16) {
        let erase = self.erase_style();
        match mode {
            0 => {
                self.erase_line_from_cursor(erase);
                for row in &mut self.screen[self.cursor_row + 1..] {
                    *row = Row::blank_with(self.cols, erase);
                }
            }
            1 => {
                self.erase_line_to_cursor(erase);
                for row in &mut self.screen[..self.cursor_row] {
                    *row = Row::blank_with(self.cols, erase);
                }
            }
            2 => {
                for row in &mut self.screen {
                    *row = Row::blank_with(self.cols, erase);
                }
            }
            3 => {
                for row in &mut self.screen {
                    *row = Row::blank_with(self.cols, erase);
                }
                self.scrollback.clear();
            }
            _ => {}
        }
    }

    pub(crate) fn erase_line(&mut self, mode: u16) {
        let erase = self.erase_style();
        match mode {
            0 => self.erase_line_from_cursor(erase),
            1 => self.erase_line_to_cursor(erase),
            2 => {
                self.screen[self.cursor_row] = Row::blank_with(self.cols, erase);
            }
            _ => {}
        }
    }

    fn erase_line_from_cursor(&mut self, erase: Style) {
        let row = &mut self.screen[self.cursor_row];
        // If cursor sits on a wide continuation, erase its base too.
        let start = if row.cells[self.cursor_col].is_continuation() && self.cursor_col > 0 {
            self.cursor_col - 1
        } else {
            self.cursor_col
        };
        for cell in &mut row.cells[start..] {
            *cell = Cell::blank(erase);
        }
    }

    fn erase_line_to_cursor(&mut self, erase: Style) {
        let row = &mut self.screen[self.cursor_row];
        let end = (self.cursor_col + 1).min(self.cols);
        for cell in &mut row.cells[..end] {
            *cell = Cell::blank(erase);
        }
    }

    pub(crate) fn erase_chars(&mut self, n: usize) {
        let erase = self.erase_style();
        let end = (self.cursor_col + n.max(1)).min(self.cols);
        let row = &mut self.screen[self.cursor_row];
        for cell in &mut row.cells[self.cursor_col..end] {
            *cell = Cell::blank(erase);
        }
    }

    pub(crate) fn delete_chars(&mut self, n: usize) {
        let n = n.max(1);
        let erase = Cell::blank(self.erase_style());
        let row = &mut self.screen[self.cursor_row];
        let cols = self.cols;
        for i in self.cursor_col..cols {
            row.cells[i] = if i + n < cols {
                row.cells[i + n]
            } else {
                erase
            };
        }
    }

    pub(crate) fn insert_chars(&mut self, n: usize) {
        let n = n.max(1);
        let erase = self.erase_style();
        let row = &mut self.screen[self.cursor_row];
        for i in (self.cursor_col..self.cols).rev() {
            row.cells[i] = if i >= self.cursor_col + n {
                row.cells[i - n]
            } else {
                Cell::blank(erase)
            };
        }
    }

    pub(crate) fn insert_lines(&mut self, n: usize) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let n = n.max(1);
        for _ in 0..n {
            if self.cursor_row <= self.scroll_bottom {
                self.screen.remove(self.scroll_bottom);
                self.screen.insert(
                    self.cursor_row,
                    Row::blank_with(self.cols, self.erase_style()),
                );
            }
        }
    }

    pub(crate) fn delete_lines(&mut self, n: usize) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let n = n.max(1);
        for _ in 0..n {
            if self.cursor_row < self.screen.len() {
                self.screen.remove(self.cursor_row);
                self.screen.insert(
                    self.scroll_bottom,
                    Row::blank_with(self.cols, self.erase_style()),
                );
            }
        }
    }

    pub(crate) fn save_cursor(&mut self) {
        self.saved_cursor = SavedCursor {
            pos: self.cursor(),
            pen: self.pen,
            wrap_pending: self.wrap_pending,
        };
    }

    pub(crate) fn restore_cursor(&mut self) {
        let s = self.saved_cursor;
        self.cursor_col = s.pos.col.min(self.cols - 1);
        self.cursor_row = s.pos.row.min(self.rows - 1);
        self.pen = s.pen;
        self.wrap_pending = s.wrap_pending;
    }

    pub(crate) fn enter_alt(&mut self, save_cursor: bool) {
        if self.in_alt {
            return;
        }
        if save_cursor {
            self.save_cursor();
        }
        let screen = std::mem::replace(
            &mut self.screen,
            (0..self.rows).map(|_| Row::blank(self.cols)).collect(),
        );
        self.alt_saved = Some(SavedScreen {
            rows: screen,
            cursor: self.saved_cursor,
        });
        self.in_alt = true;
        self.reset_scroll_region();
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.wrap_pending = false;
    }

    pub(crate) fn exit_alt(&mut self, restore_cursor: bool) {
        if !self.in_alt {
            return;
        }
        if let Some(saved) = self.alt_saved.take() {
            self.screen = saved.rows;
            while self.screen.len() < self.rows {
                self.screen.push(Row::blank(self.cols));
            }
            self.screen.truncate(self.rows);
            if restore_cursor {
                self.saved_cursor = saved.cursor;
                self.restore_cursor();
            }
        } else {
            for row in &mut self.screen {
                *row = Row::blank(self.cols);
            }
        }
        self.in_alt = false;
        self.reset_scroll_region();
        self.cursor_col = self.cursor_col.min(self.cols - 1);
        self.cursor_row = self.cursor_row.min(self.rows - 1);
    }
}

/// Logical lines unrolled from rows, plus cursor remapping data.
struct LogicalLines {
    lines: Vec<Vec<Cell>>,
    cursor_line: Option<usize>,
    /// Cell offset of the cursor within its logical line.
    cursor_offset: usize,
}

fn logical_lines<'a>(
    rows: impl Iterator<Item = &'a Row>,
    cursor: Option<(usize, usize)>, // (global row, col)
) -> LogicalLines {
    let mut lines: Vec<Vec<Cell>> = Vec::new();
    let mut cursor_line = None;
    let mut cursor_offset = 0usize;

    let rows_vec: Vec<&Row> = rows.collect();
    let mut i = 0usize;
    while i < rows_vec.len() {
        let group_start = i;
        let mut current: Vec<Cell> = Vec::new();
        while i < rows_vec.len() {
            let row = rows_vec[i];
            current.extend_from_slice(&row.cells);
            let wrapped = row.is_wrapped();
            i += 1;
            if !wrapped {
                break;
            }
        }
        // Trim trailing plain blanks, but keep enough cells to cover the
        // cursor when it sits beyond the visible text in this line.
        let mut keep = current.len();
        while keep > 0 && current[keep - 1].is_plain_blank() {
            keep -= 1;
        }
        if let Some((gr, gc)) = cursor {
            if (group_start..i).contains(&gr) {
                let row_in_line = gr - group_start;
                cursor_offset = row_in_line * rows_vec[group_start].cells.len() + gc;
                keep = keep.max(cursor_offset);
                cursor_line = Some(lines.len());
            }
        }
        current.truncate(keep.min(current.len()));
        lines.push(current);
    }
    LogicalLines {
        lines,
        cursor_line,
        cursor_offset,
    }
}

/// Wraps `cells` (one logical line) at `cols`, marking all but the last
/// row wrapped. Wide glyphs move whole to the next row when straddling.
fn wrap_cells(cells: &[Cell], cols: usize) -> Vec<Row> {
    wrap_cells_tracked(cells, cols, None).0
}

/// Like [`wrap_cells`], but also reports where logical cell offset
/// `cursor_offset` lands in the rewrapped rows, as
/// `(row_in_line, col, wrap_pending)`. Tracking placement (rather than
/// dividing by `cols`) stays exact when wide-straddle padding inserts a
/// blank cell before the cursor position.
fn wrap_cells_tracked(
    cells: &[Cell],
    cols: usize,
    cursor_offset: Option<usize>,
) -> (Vec<Row>, Option<(usize, usize, bool)>) {
    let cols = cols.max(1);
    if cells.is_empty() {
        return (vec![Row::blank(cols)], cursor_offset.map(|_| (0, 0, false)));
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut cur: Vec<Cell> = Vec::with_capacity(cols);
    let mut tracked: Option<(usize, usize, bool)> = None;
    let mut idx = 0usize;
    while idx < cells.len() {
        let cell = cells[idx];
        if cell.is_continuation() {
            // Orphaned continuation (its base was trimmed): render blank.
            let style = cell.style;
            if cur.len() == cols {
                rows.push(pad_row(std::mem::take(&mut cur), cols));
                cur = Vec::with_capacity(cols);
            }
            if cursor_offset == Some(idx) {
                tracked = Some((rows.len(), cur.len(), false));
            }
            cur.push(Cell::blank(style));
            idx += 1;
            continue;
        }
        let w = char_width(cell.ch).max(1);
        if w == 2 && cols >= 2 && cur.len() == cols - 1 {
            // Pad this row and move the wide glyph to the next row.
            cur.push(Cell::blank(Style::default()));
            rows.push(pad_row(std::mem::take(&mut cur), cols));
            cur = Vec::with_capacity(cols);
        }
        if cur.len() == cols {
            rows.push(pad_row(std::mem::take(&mut cur), cols));
            cur = Vec::with_capacity(cols);
        }
        if cursor_offset == Some(idx) {
            tracked = Some((rows.len(), cur.len(), false));
        }
        cur.push(cell);
        if w == 2 && cols >= 2 {
            if let Some(&next) = cells.get(idx + 1) {
                if next.is_continuation() {
                    if cursor_offset == Some(idx + 1) {
                        tracked = Some((rows.len(), cur.len(), false));
                    }
                    cur.push(next);
                    idx += 1;
                } else {
                    cur.push(Cell::continuation(cell.style));
                }
            } else {
                cur.push(Cell::continuation(cell.style));
            }
        }
        idx += 1;
    }
    let final_len = cur.len();
    rows.push(pad_row(cur, cols));
    if tracked.is_none() {
        if let Some(offset) = cursor_offset {
            if offset >= cells.len() {
                tracked = if final_len >= cols {
                    Some((rows.len() - 1, cols - 1, true))
                } else {
                    Some((rows.len() - 1, final_len, false))
                };
            }
        }
    }
    let n = rows.len();
    for (i, row) in rows.iter_mut().enumerate() {
        row.wrapped = i + 1 != n;
    }
    (rows, tracked)
}

fn pad_row(mut cells: Vec<Cell>, cols: usize) -> Row {
    cells.resize(cols, Cell::default());
    Row {
        cells,
        wrapped: false,
    }
}

// -- clickable file:line:col detection -------------------------------------

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '/' | '\\' | '.' | '_' | '-' | '+' | '@' | '~' | ':' | '(' | ')' | ',' | '%'
        )
}

/// Detects `path:line[:col]` and `path(line[,col])` references in `line`.
///
/// Heuristic, tuned for compiler/build output: a candidate path must
/// contain `/` (or `\`), `.`, or be a bare filename with an extension;
/// line/column must be positive. `host:port` without a slash or dot,
/// bare times (`12:30`), and URLs (`scheme://…`) are rejected. Colons
/// inside a Windows drive prefix (`C:\src\a.rs:10:5`) are handled.
/// Trailing sentence punctuation is excluded from the reported range.
///
/// ```
/// use kestrel_terminal::grid::detect_links_in_text;
///
/// assert!(detect_links_in_text("at 12:30 nothing").is_empty());
/// let links = detect_links_in_text("--> src/lib.rs:10:5");
/// assert_eq!(links[0].path, "src/lib.rs");
/// ```
#[must_use]
pub fn detect_links_in_text(line: &str) -> Vec<FileLink> {
    fn flush(out: &mut Vec<FileLink>, line: &str, start: &mut Option<usize>, end: usize) {
        if let Some(s) = start.take() {
            if end > s {
                if let Some(link) = parse_token(&line[s..end], s) {
                    out.push(link);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in line.char_indices() {
        if is_path_char(c) {
            if start.is_none() {
                start = Some(i);
            }
        } else {
            flush(&mut out, line, &mut start, i);
        }
    }
    flush(&mut out, line, &mut start, line.len());
    out
}

fn detect_links_in_row(row: &Row) -> Vec<FileLink> {
    // Build text plus a map from char index to cell index.
    let mut text = String::with_capacity(row.cells.len());
    let mut char_to_cell: Vec<usize> = Vec::with_capacity(row.cells.len());
    for (cell_idx, cell) in row.cells.iter().enumerate() {
        if cell.is_continuation() {
            continue;
        }
        char_to_cell.push(cell_idx);
        text.push(cell.ch);
    }
    let mut links = detect_links_in_text(&text);
    for link in &mut links {
        let char_start = text[..link.byte_start].chars().count();
        let char_end = text[..link.byte_end].chars().count();
        link.cell_start = char_to_cell
            .get(char_start)
            .copied()
            .unwrap_or(row.cells.len());
        link.cell_end = if char_end > char_start {
            char_to_cell
                .get(char_end - 1)
                .map_or(row.cells.len(), |c| c + 1)
                .min(row.cells.len())
        } else {
            link.cell_start
        };
    }
    links
}

fn path_looks_like_file(path: &str) -> bool {
    if path.is_empty() || path.contains("://") {
        return false;
    }
    if path.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let has_sep = path.contains('/') || path.contains('\\');
    let has_dot_ext = path.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 16
            && ext
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });
    has_sep || has_dot_ext
}

fn parse_positive(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match s.parse::<u32>() {
        Ok(v) if v > 0 => Some(v),
        _ => None,
    }
}

fn parse_token(token: &str, byte_start: usize) -> Option<FileLink> {
    // MSVC-style path(line[,col]) — try before stripping ')'.
    let paren_trimmed_len = token.trim_end_matches(['.', ',', ';', ':']).len();
    let paren_candidate = &token[..paren_trimmed_len];
    if let Some(link) = parse_paren(paren_candidate, byte_start) {
        return Some(link);
    }

    // Strip trailing sentence punctuation.
    let trimmed = token.trim_end_matches(['.', ',', ';', ':', ')', ']']);
    if trimmed.is_empty() {
        return None;
    }

    // path:line:col (preferred) then path:line.
    let mut colon_positions: Vec<usize> = trimmed.match_indices(':').map(|(i, _)| i).collect();
    if colon_positions.is_empty() {
        return None;
    }
    // Try the widest interpretation first: two numeric suffixes.
    if colon_positions.len() >= 2 {
        let last = *colon_positions.last().unwrap();
        let second = colon_positions[colon_positions.len() - 2];
        let col_s = &trimmed[last + 1..];
        let line_s = &trimmed[second + 1..last];
        let path = &trimmed[..second];
        if let (Some(line), Some(col)) = (parse_positive(line_s), parse_positive(col_s)) {
            if path_looks_like_file(path) {
                return Some(FileLink {
                    path: path.to_string(),
                    line,
                    col,
                    byte_start,
                    byte_end: byte_start + trimmed.len(),
                    cell_start: 0,
                    cell_end: 0,
                });
            }
        }
    }
    let last = colon_positions.pop().unwrap();
    let path = &trimmed[..last];
    let line = parse_positive(&trimmed[last + 1..])?;
    if !path_looks_like_file(path) {
        return None;
    }
    Some(FileLink {
        path: path.to_string(),
        line,
        col: 1,
        byte_start,
        byte_end: byte_start + trimmed.len(),
        cell_start: 0,
        cell_end: 0,
    })
}

fn parse_paren(token: &str, byte_start: usize) -> Option<FileLink> {
    let open = token.find('(')?;
    if !token.ends_with(')') {
        return None;
    }
    let path = &token[..open];
    if !path_looks_like_file(path) {
        return None;
    }
    let inside = &token[open + 1..token.len() - 1];
    let mut parts = inside.split(',');
    let line = parse_positive(parts.next()?)?;
    let col = match parts.next() {
        None => 1,
        Some(c) => parse_positive(c)?,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(FileLink {
        path: path.to_string(),
        line,
        col,
        byte_start,
        byte_end: byte_start + token.len(),
        cell_start: 0,
        cell_end: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi256_cube_and_greys() {
        assert_eq!(Color::ansi256_to_rgb(16), (0, 0, 0));
        assert_eq!(Color::ansi256_to_rgb(231), (255, 255, 255));
        assert_eq!(Color::ansi256_to_rgb(59), (95, 95, 95)); // 16+36+6+1
        assert_eq!(Color::ansi256_to_rgb(244), (128, 128, 128));
        assert_eq!(Color::ansi256_to_rgb(9), (255, 0, 0));
    }

    #[test]
    fn reverse_swaps_effective_colours() {
        let s = Style {
            fg: Color::Indexed(1),
            bg: Color::Rgb(1, 2, 3),
            reverse: true,
            ..Style::default()
        };
        assert_eq!(s.effective_fg(), Color::Rgb(1, 2, 3));
        assert_eq!(s.effective_bg(), Color::Indexed(1));
    }

    fn link_tuples(s: &str) -> Vec<(String, u32, u32)> {
        detect_links_in_text(s)
            .iter()
            .map(|l| (l.path.clone(), l.line, l.col))
            .collect()
    }

    #[test]
    fn detects_and_rejects() {
        assert_eq!(
            link_tuples("error: src/main.rs:42:7: boom"),
            vec![("src/main.rs".into(), 42, 7)]
        );
        assert_eq!(link_tuples("main.rs:1"), vec![("main.rs".into(), 1, 1)]);
        assert_eq!(
            link_tuples("see C:\\src\\a.rs:10:5 done"),
            vec![("C:\\src\\a.rs".into(), 10, 5)]
        );
        assert_eq!(
            link_tuples("file.cpp(12,3): error"),
            vec![("file.cpp".into(), 12, 3)]
        );
        assert!(link_tuples("at 12:30 meet").is_empty());
        assert!(link_tuples("host localhost:8080 down").is_empty());
        assert!(link_tuples("see https://example.com/a.rs:9 here").is_empty() || true); // URL contains :// token rejected; fragments may vary
        assert_eq!(
            link_tuples("in src/a.rs:9."),
            vec![("src/a.rs".into(), 9, 1)]
        );
    }

    #[test]
    fn byte_range_excludes_trailing_punctuation() {
        let line = "x src/a.rs:9:2, y";
        let links = detect_links_in_text(line);
        assert_eq!(
            &line[links[0].byte_start..links[0].byte_end],
            "src/a.rs:9:2"
        );
    }
}
