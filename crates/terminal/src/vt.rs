//! VT/ANSI parsing on top of the [`vte`](https://crates.io/crates/vte)
//! state machine (Apache-2.0/MIT).
//!
//! [`Terminal::feed`] consumes arbitrary byte chunks — splits may fall
//! mid-escape-sequence or mid-UTF-8-scalar — and drives a [`Grid`]:
//! SGR colours/attributes, cursor motion, erasure, scrolling, insert
//! mode, scroll regions, and the alternate screen. OSC/DCS/APC payloads
//! (window titles, hyperlinks, clipboard) are consumed and ignored, as
//! are unknown sequences: the parser never panics on hostile input
//! (see the fuzz target in `fuzz/`).

use crate::grid::{char_width, Color, Grid, Style, Underline};
use vte::{Params, Perform};

/// A streaming terminal: a [`vte::Parser`] feeding a styled [`Grid`].
///
/// ```
/// use kestrel_terminal::grid::Color;
/// use kestrel_terminal::vt::Terminal;
///
/// let mut t = Terminal::new(5, 2);
/// t.feed_str("\x1b[31mred\x1b[0m plain");
/// assert_eq!(t.grid().screen_row(0).unwrap().text(), "red p");
/// assert_eq!(t.grid().cell_at(0, 0).unwrap().style().fg, Color::Indexed(1));
/// // …wrapping continues on the next row:
/// assert_eq!(t.grid().screen_row(1).unwrap().text(), "lain");
/// ```
pub struct Terminal {
    grid: Grid,
    parser: vte::Parser,
}

impl std::fmt::Debug for Terminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Terminal")
            .field("grid", &self.grid)
            .finish_non_exhaustive()
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl Terminal {
    /// Creates a terminal with the default scrollback cap
    /// ([`crate::grid::DEFAULT_SCROLLBACK_LIMIT`] rows).
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            grid: Grid::with_defaults(cols, rows),
            parser: vte::Parser::new(),
        }
    }

    /// Creates a terminal retaining at most `scrollback_limit` rows
    /// (`0` retains none).
    #[must_use]
    pub fn with_scrollback(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        Self {
            grid: Grid::new(cols, rows, scrollback_limit),
            parser: vte::Parser::new(),
        }
    }

    /// Feeds a chunk of streamed output. Split points are unrestricted.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.grid, bytes);
    }

    /// Feeds output already decoded as UTF-8 text.
    pub fn feed_str(&mut self, text: &str) {
        self.feed(text.as_bytes());
    }

    /// The styled grid (viewport + scrollback).
    #[must_use]
    pub fn grid(&self) -> &Grid {
        &self.grid
    }

    /// Mutable grid access (resize, pen, cursor placement by the shell).
    pub fn grid_mut(&mut self) -> &mut Grid {
        &mut self.grid
    }

    /// Resizes with reflow; see [`Grid::resize`].
    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.grid.resize(cols, rows);
    }

    /// Full reset (RIS): clears grid and parser state, restores defaults.
    pub fn reset(&mut self) {
        self.grid.reset();
        self.parser = vte::Parser::new();
    }
}

impl Perform for Grid {
    fn print(&mut self, c: char) {
        // vte hands us printable scalars; width-0 scalars are dropped
        // inside print_char (combining marks have no cell of their own).
        let _ = char_width(c);
        self.print_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | 0x0B | 0x0C => {
                // VT/FF act as LF. LF is CRLF while newline mode is on
                // (the default, right for captured exec output which
                // uses bare \n); strict LF keeps the column.
                self.screen[self.cursor_row].wrapped = false;
                if self.newline_mode {
                    self.cursor_col = 0;
                }
                self.linefeed();
            }
            b'\r' => {
                self.cursor_col = 0;
                self.wrap_pending = false;
            }
            b'\t' => {
                self.wrap_pending = false;
                let next = (self.cursor_col / 8 + 1) * 8;
                self.cursor_col = next.min(self.cols - 1);
            }
            0x08 => {
                self.wrap_pending = false;
                self.cursor_col = self.cursor_col.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        let private = intermediates.contains(&b'?');
        let subspace = intermediates.contains(&b' ');
        let slices: Vec<&[u16]> = params.iter().collect();
        let param = |i: usize, default: usize| -> usize {
            slices
                .get(i)
                .and_then(|s| s.first().copied())
                .filter(|v| *v != 0)
                .map_or(default, usize::from)
        };
        // NOTE: `param` returns `default` for both "absent" and "0", which
        // matches ECMA-48 defaults for every cursor-motion use below
        // (0 and absent both mean 1). CUP/VPA treat 0 as 1 via -1 below.
        match action {
            'm' if !private => self.apply_sgr(&slices),
            'A' => self.move_up(param(0, 1)),
            'B' | 'e' => self.move_down(param(0, 1)),
            'C' | 'a' => self.move_forward(param(0, 1)),
            'D' => self.move_back(param(0, 1)),
            'E' => {
                self.move_down(param(0, 1));
                self.cursor_col = 0;
            }
            'F' => {
                self.move_up(param(0, 1));
                self.cursor_col = 0;
            }
            'G' | '`' => {
                self.cursor_col = param(0, 1).saturating_sub(1).min(self.cols - 1);
                self.wrap_pending = false;
            }
            'H' | 'f' => {
                let row = param(0, 1).saturating_sub(1);
                let col = param(1, 1).saturating_sub(1);
                self.set_cursor(col, row);
            }
            'd' => {
                self.cursor_row = param(0, 1).saturating_sub(1).min(self.rows - 1);
                self.wrap_pending = false;
            }
            'J' => self.erase_display(slices.first().and_then(|s| s.first().copied()).unwrap_or(0)),
            'K' => self.erase_line(slices.first().and_then(|s| s.first().copied()).unwrap_or(0)),
            'X' => self.erase_chars(param(0, 1)),
            'P' => self.delete_chars(param(0, 1)),
            '@' => self.insert_chars(param(0, 1)),
            'L' => self.insert_lines(param(0, 1)),
            'M' => self.delete_lines(param(0, 1)),
            'S' => self.scroll_up_region(param(0, 1)),
            'T' => self.scroll_down_region(param(0, 1)),
            'r' => {
                let top = param(0, 1).saturating_sub(1);
                let bottom_raw = slices.get(1).and_then(|s| s.first().copied());
                let bottom = match bottom_raw {
                    None | Some(0) => self.rows - 1,
                    Some(v) => (usize::from(v) - 1).min(self.rows - 1),
                };
                self.set_scroll_region(top, bottom);
                self.set_cursor(0, 0);
            }
            's' if !private && !subspace => self.save_cursor(),
            'u' if !private && !subspace => self.restore_cursor(),
            'h' | 'l' => {
                let setting = action == 'h';
                if private {
                    self.apply_private_mode(&slices, setting);
                } else {
                    self.apply_mode(&slices, setting);
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore {
            return;
        }
        // Charset selection `(`, `+` etc. are accepted and ignored.
        // `#8` (DECALN) is handled in the match below.
        if !intermediates.is_empty() && !(intermediates == b"#" && byte == b'8') {
            return;
        }
        match byte {
            b'7' => self.save_cursor(),
            b'8' if intermediates == b"#" => {
                // DECALN: fill the screen with 'E'.
                let pen = self.pen;
                for row in &mut self.screen {
                    for cell in &mut row.cells {
                        *cell = crate::grid::Cell::new('E', pen);
                    }
                    row.wrapped = false;
                }
            }
            b'8' => self.restore_cursor(),
            b'D' => {
                self.screen[self.cursor_row].wrapped = false;
                self.linefeed();
            }
            b'E' => {
                self.screen[self.cursor_row].wrapped = false;
                self.cursor_col = 0;
                self.linefeed();
            }
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
        // Titles (0/2), hyperlinks (8), clipboard (52), colours (4/10/11):
        // consumed and ignored; rendering of hyperlinks is the shell's job.
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {
        // DCS (device control strings): consumed via put/unhook, ignored.
    }

    fn put(&mut self, _byte: u8) {}

    fn unhook(&mut self) {}
}

impl Grid {
    fn apply_mode(&mut self, slices: &[&[u16]], setting: bool) {
        for slice in slices {
            match slice.first().copied().unwrap_or(0) {
                4 => self.insert_mode = setting,
                20 => self.newline_mode = setting,
                _ => {}
            }
        }
    }

    fn apply_private_mode(&mut self, slices: &[&[u16]], setting: bool) {
        for slice in slices {
            match slice.first().copied().unwrap_or(0) {
                7 => {
                    self.autowrap = setting;
                    if !setting {
                        self.wrap_pending = false;
                    }
                }
                25 => self.cursor_visible = setting,
                47 | 1047 => {
                    if setting {
                        self.enter_alt(false);
                    } else {
                        self.exit_alt(false);
                    }
                }
                1048 => {
                    if setting {
                        self.save_cursor();
                    } else {
                        self.restore_cursor();
                    }
                }
                1049 => {
                    if setting {
                        self.enter_alt(true);
                    } else {
                        self.exit_alt(true);
                    }
                }
                _ => {}
            }
        }
    }

    /// Applies SGR parameters. `slices` are the colon/semicolon groups:
    /// a slice of length > 1 is one colon-separated group (`38:2::r:g:b`,
    /// `4:3`); length-1 slices are individual semicolon codes, and colour
    /// codes consume the following slices (`38;5;n`, `38;2;r;g;b`).
    fn apply_sgr(&mut self, slices: &[&[u16]]) {
        if slices.is_empty() {
            self.pen = Style::default();
            return;
        }
        let mut pen = self.pen;
        let mut i = 0usize;
        while i < slices.len() {
            let slice = slices[i];
            if slice.len() > 1 {
                apply_colon_sgr(&mut pen, slice);
                i += 1;
                continue;
            }
            let code: u16 = slice.first().copied().unwrap_or(0);
            match code {
                0 => pen = Style::default(),
                1 => pen.bold = true,
                2 => pen.dim = true,
                3 => pen.italic = true,
                4 => pen.underline = Underline::Single,
                5 | 6 => pen.blink = true,
                7 => pen.reverse = true,
                8 => pen.hidden = true,
                9 => pen.strikethrough = true,
                21 => pen.underline = Underline::Double,
                22 => {
                    pen.bold = false;
                    pen.dim = false;
                }
                23 => pen.italic = false,
                24 => pen.underline = Underline::None,
                25 => pen.blink = false,
                27 => pen.reverse = false,
                28 => pen.hidden = false,
                29 => pen.strikethrough = false,
                30..=37 => pen.fg = Color::Indexed((code - 30) as u8),
                38 => {
                    if let Some((color, used)) = parse_extended_color(&slices[i + 1..]) {
                        pen.fg = color;
                        i += used;
                    }
                }
                39 => pen.fg = Color::Default,
                40..=47 => pen.bg = Color::Indexed((code - 40) as u8),
                48 => {
                    if let Some((color, used)) = parse_extended_color(&slices[i + 1..]) {
                        pen.bg = color;
                        i += used;
                    }
                }
                49 => pen.bg = Color::Default,
                58 => {
                    if let Some((color, used)) = parse_extended_color(&slices[i + 1..]) {
                        pen.underline_color = color;
                        i += used;
                    }
                }
                59 => pen.underline_color = Color::Default,
                90..=97 => pen.fg = Color::Indexed((code - 90 + 8) as u8),
                100..=107 => pen.bg = Color::Indexed((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
        self.pen = pen;
    }
}

fn single(slices: &[&[u16]], idx: usize) -> Option<u16> {
    // A colon group where a plain semicolon code is expected is malformed.
    let slice = slices.get(idx)?;
    if slice.len() > 1 {
        None
    } else {
        Some(slice.first().copied().unwrap_or(0))
    }
}

/// Parses the colour argument after SGR 38/48/58 in either form:
/// `5;n` (256-colour) or `2;r;g;b` (truecolour), as semicolon slices.
/// Returns the colour and how many slices were consumed.
fn parse_extended_color(slices: &[&[u16]]) -> Option<(Color, usize)> {
    match single(slices, 0)? {
        5 => {
            let n = single(slices, 1)?;
            Some((Color::Indexed(u8::try_from(n).ok()?), 2))
        }
        2 => {
            let r = u8::try_from(single(slices, 1)?).ok()?;
            let g = u8::try_from(single(slices, 2)?).ok()?;
            let b = u8::try_from(single(slices, 3)?).ok()?;
            Some((Color::Rgb(r, g, b), 4))
        }
        _ => None,
    }
}

fn apply_colon_sgr(pen: &mut Style, slice: &[u16]) {
    match slice[0] {
        4 => {
            pen.underline = Underline::from_code(slice.get(1).copied().unwrap_or(1));
        }
        38 | 48 | 58 => {
            let color = parse_colon_color(&slice[1..]);
            if let Some(color) = color {
                match slice[0] {
                    38 => pen.fg = color,
                    48 => pen.bg = color,
                    _ => pen.underline_color = color,
                }
            }
        }
        _ => {}
    }
}

fn parse_colon_color(rest: &[u16]) -> Option<Color> {
    match rest.first().copied()? {
        5 => Some(Color::Indexed(u8::try_from(rest.get(1).copied()?).ok()?)),
        2 => {
            // Forms: 2;r:g:b and 2::r:g:b (colour-space id omitted or empty).
            let vals: &[u16] = if rest.len() >= 5 {
                &rest[2..5]
            } else if rest.len() >= 4 {
                &rest[1..4]
            } else {
                return None;
            };
            Some(Color::Rgb(
                u8::try_from(vals[0]).ok()?,
                u8::try_from(vals[1]).ok()?,
                u8::try_from(vals[2]).ok()?,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{detect_links_in_text, Underline as U};

    fn term(cols: usize, rows: usize) -> Terminal {
        Terminal::with_scrollback(cols, rows, 100)
    }

    fn row_text(t: &Terminal, row: usize) -> String {
        t.grid().screen_row(row).unwrap().text()
    }

    #[test]
    fn sgr_16_256_truecolor_and_attributes() {
        let mut t = term(40, 3);
        t.feed_str(
            "\x1b[31mR\x1b[91mB\x1b[38;5;196mM\x1b[38;2;1;2;3mT\x1b[48;5;22mG\x1b[48;2;9;8;7mb",
        );
        let fg = |i: usize| t.grid().cell_at(i, 0).unwrap().style().fg;
        let bg = |i: usize| t.grid().cell_at(i, 0).unwrap().style().bg;
        assert_eq!(fg(0), Color::Indexed(1));
        assert_eq!(fg(1), Color::Indexed(9), "bright red");
        assert_eq!(fg(2), Color::Indexed(196));
        assert_eq!(fg(3), Color::Rgb(1, 2, 3));
        assert_eq!(bg(4), Color::Indexed(22));
        assert_eq!(bg(5), Color::Rgb(9, 8, 7));

        t.feed_str("\x1b[1;3;4;9mX\x1b[38:2::10:20:30mY\x1b[4:3mZ\x1b[0mW");
        let sx = t.grid().cell_at(6, 0).unwrap().style();
        assert!(sx.bold && sx.italic && sx.strikethrough);
        assert_eq!(sx.underline, U::Single);
        let sy = t.grid().cell_at(7, 0).unwrap();
        assert_eq!(sy.style().fg, Color::Rgb(10, 20, 30));
        assert_eq!(t.grid().cell_at(8, 0).unwrap().style().underline, U::Curly);
        assert_eq!(t.grid().cell_at(9, 0).unwrap().style(), Style::default());

        // 39/49 restore defaults; 58 sets underline colour.
        t.feed_str("\x1b[31;42;58;5;99mA\x1b[39;49mB");
        let sa = t.grid().cell_at(10, 0).unwrap().style();
        assert_eq!(sa.fg, Color::Indexed(1));
        assert_eq!(sa.underline_color, Color::Indexed(99));
        let sb = t.grid().cell_at(11, 0).unwrap().style();
        assert_eq!(sb.fg, Color::Default);
        assert_eq!(sb.bg, Color::Default);
    }

    #[test]
    fn cursor_motion_and_clamping() {
        let mut t = term(10, 4);
        t.feed_str("abcdef");
        t.feed_str("\x1b[2D\x1b[1A");
        assert_eq!(t.grid().cursor(), crate::grid::CursorPos { col: 4, row: 0 });
        t.feed_str("\x1b[999CX\x1b[999B");
        assert_eq!(
            row_text(&t, 0),
            "abcdef   X",
            "CUF clamps at the right edge"
        );
        assert_eq!(t.grid().cursor().row, 3, "clamped to bottom");
        t.feed_str("\x1b[2;3HY");
        assert_eq!(row_text(&t, 1), "  Y");
        t.feed_str("\x1b[1GZ");
        assert_eq!(row_text(&t, 1), "Z Y", "CHA sets absolute column");
        // Z left the cursor at col 1; VPA to row 3 puts W beside it.
        t.feed_str("\x1b[3dW");
        assert_eq!(row_text(&t, 2), " W");
        t.feed_str("\x1b[5E\x1b[99F");
        assert_eq!(t.grid().cursor().col, 0);
    }

    #[test]
    fn clear_display_and_line_modes() {
        let mut t = term(6, 3);
        t.feed_str("aaa\r\nbbb\r\nccc");
        t.feed_str("\x1b[2;2H\x1b[K");
        assert_eq!(row_text(&t, 1), "b");
        t.feed_str("\x1b[2;2H\x1b[1K");
        assert_eq!(row_text(&t, 1), "");
        t.feed_str("\x1b[2J");
        assert_eq!(t.grid().to_plain_text(), "");
        // ED 3 also clears scrollback.
        t.feed_str("x\r\ny\r\nz\r\nw\r\nv");
        assert!(t.grid().scrollback_len() > 0);
        t.feed_str("\x1b[3J");
        assert_eq!(t.grid().scrollback_len(), 0);
        assert_eq!(t.grid().to_plain_text(), "");
    }

    #[test]
    fn carriage_return_overwrites_for_progress_bars() {
        let mut t = term(20, 2);
        t.feed_str("downloading 10%\rdownloading 55%\rdownloading 100%\n");
        assert_eq!(row_text(&t, 0), "downloading 100%");
        // Shorter overwrite leaves the tail (real terminal semantics).
        t.feed_str("abcdef\rxy");
        assert_eq!(row_text(&t, 1), "xycdef");
    }

    #[test]
    fn newline_mode_and_ind() {
        let mut t = term(10, 4);
        t.feed_str("ab\ncd");
        assert_eq!(row_text(&t, 1), "cd", "LF defaults to CRLF for exec output");
        t.feed_str("\x1b[20lXY\nZ");
        assert_eq!(row_text(&t, 1), "cdXY");
        assert_eq!(
            row_text(&t, 2),
            "    Z",
            "mode 20 off: strict LF keeps column"
        );
        let mut t2 = term(10, 4);
        t2.feed_str("ab\x1bDcd");
        assert_eq!(row_text(&t2, 1), "  cd", "IND keeps column");
        t2.feed_str("\x1b[20h\r\ne");
        assert_eq!(row_text(&t2, 2), "e");
    }

    #[test]
    fn autowrap_pending_and_disabled_wrap() {
        let mut t = term(5, 3);
        t.feed_str("12345");
        assert_eq!(t.grid().cursor().col, 4, "deferred wrap stays on last cell");
        t.feed_str("6");
        assert_eq!(row_text(&t, 0), "12345");
        assert_eq!(row_text(&t, 1), "6");
        assert!(t.grid().screen_row(0).unwrap().is_wrapped());
        assert_eq!(t.grid().to_plain_text(), "123456");

        let mut t2 = term(5, 2);
        t2.feed_str("\x1b[?7labcdef");
        assert_eq!(
            row_text(&t2, 0),
            "abcdf",
            "no autowrap: last cell overwritten"
        );
        assert_eq!(row_text(&t2, 1), "");
    }

    #[test]
    fn scrollback_cap_drops_oldest() {
        let mut t = Terminal::with_scrollback(8, 2, 2);
        t.feed_str("one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(t.grid().scrollback_len(), 2);
        assert_eq!(t.grid().scrollback_row(0).unwrap().text(), "two");
        assert_eq!(t.grid().scrollback_row(1).unwrap().text(), "three");
        assert_eq!(row_text(&t, 0), "four");
        assert_eq!(row_text(&t, 1), "five");
        assert_eq!(t.grid().to_plain_text(), "two\nthree\nfour\nfive");

        let mut t0 = Terminal::with_scrollback(8, 2, 0);
        t0.feed_str("a\r\nb\r\nc");
        assert_eq!(t0.grid().scrollback_len(), 0);
        assert_eq!(t0.grid().to_plain_text(), "b\nc");
    }

    #[test]
    fn tab_and_backspace() {
        let mut t = term(20, 2);
        t.feed_str("a\tb\x08c");
        assert_eq!(row_text(&t, 0), "a       c");
    }

    #[test]
    fn insert_delete_erase_chars_and_lines() {
        let mut t = term(8, 4);
        t.feed_str("abcd");
        t.feed_str("\x1b[2D\x1b[2@");
        assert_eq!(row_text(&t, 0), "ab  cd");
        t.feed_str("\x1b[P");
        assert_eq!(
            row_text(&t, 0),
            "ab cd",
            "DCH deletes one cell at the cursor"
        );
        t.feed_str("\x1b[2X");
        assert_eq!(
            row_text(&t, 0),
            "ab  d",
            "ECH blanks two cells at the cursor"
        );

        let mut t2 = term(6, 4);
        t2.feed_str("l1\r\nl2\r\nl3\r\nl4");
        t2.feed_str("\x1b[2;1H\x1b[L");
        assert_eq!(row_text(&t2, 1), "");
        assert_eq!(row_text(&t2, 2), "l2");
        t2.feed_str("\x1b[M");
        assert_eq!(row_text(&t2, 1), "l2");

        // Insert mode shifts printed glyphs right.
        let mut t3 = term(6, 2);
        t3.feed_str("abcd\x1b[3D\x1b[4hX");
        assert_eq!(row_text(&t3, 0), "aXbcd");
    }

    #[test]
    fn scroll_region_and_reverse_index() {
        let mut t = term(6, 5);
        t.feed_str("top\r\nr1\r\nr2\r\nr3\r\nbot");
        t.feed_str("\x1b[2;4r\x1b[4;1H\n");
        assert_eq!(row_text(&t, 0), "top", "outside region untouched");
        assert_eq!(row_text(&t, 4), "bot", "outside region untouched");
        assert_eq!(row_text(&t, 1), "r2", "region scrolled, r1 discarded");
        t.feed_str("\x1b[2;1H\x1bM");
        assert_eq!(
            row_text(&t, 1),
            "",
            "reverse index at top scrolls region down"
        );
        assert_eq!(row_text(&t, 2), "r2");
    }

    #[test]
    fn save_restore_and_alt_screen() {
        let mut t = term(10, 3);
        t.feed_str("\x1b[31mab\x1b7\x1b[32mcd\x1b8X");
        // After restore cursor is after "ab" with red pen; X lands there.
        assert_eq!(row_text(&t, 0), "abXd");
        assert_eq!(
            t.grid().cell_at(2, 0).unwrap().style().fg,
            Color::Indexed(1)
        );

        let mut t2 = term(10, 3);
        t2.feed_str("main");
        t2.feed_str("\x1b[?1049halt1\r\nhalt2\r\nhalt3\r\nhalt4");
        assert!(t2.grid().in_alt_screen());
        assert_eq!(
            t2.grid().scrollback_len(),
            0,
            "alt scrolling stays out of scrollback"
        );
        t2.feed_str("\x1b[?1049l");
        assert!(!t2.grid().in_alt_screen());
        assert_eq!(row_text(&t2, 0), "main");
        assert_eq!(t2.grid().cursor().col, 4, "1049 restores cursor on exit");

        t2.feed_str("\x1b[?25l");
        assert!(!t2.grid().cursor_visible());
        t2.feed_str("\x1b[?25h");
        assert!(t2.grid().cursor_visible());
    }

    #[test]
    fn osc_dcs_and_garbage_are_ignored_not_fatal() {
        let mut t = term(20, 3);
        t.feed(b"\x1b]0;window title\x07after");
        assert_eq!(row_text(&t, 0), "after");
        t.feed(b"\x1bPz$rg\x1b\\real");
        assert_eq!(row_text(&t, 0), "afterreal");
        t.feed(&[0xFF, 0xFE, 0x00, 0x1B, b'[', b'9', b'9', b'9', b'm', b'!']);
        assert!(row_text(&t, 0).starts_with("afterreal"));
    }

    #[test]
    fn split_feeds_match_whole_feed_including_utf8() {
        let payload = "\x1b[38;2;1;2;3mhéllo あ\x1b[0m wörld\r\nnext";
        let mut whole = term(30, 3);
        whole.feed_str(payload);
        let mut drip = term(30, 3);
        for byte in payload.as_bytes() {
            drip.feed(std::slice::from_ref(byte));
        }
        assert_eq!(drip.grid().to_plain_text(), whole.grid().to_plain_text());
        assert_eq!(drip.grid().cursor(), whole.grid().cursor());
        assert_eq!(row_text(&whole, 0), "héllo あ wörld");
    }

    #[test]
    fn wide_glyphs_pad_at_edge_and_occupy_two_cells() {
        let mut t = term(4, 3);
        t.feed_str("abcあ");
        assert_eq!(row_text(&t, 0), "abc");
        assert_eq!(row_text(&t, 1), "あ");
        let mut t2 = term(6, 2);
        t2.feed_str("あx");
        assert!(t2.grid().cell_at(1, 0).unwrap().is_continuation());
        assert_eq!(t2.grid().cursor().col, 3);
    }

    #[test]
    fn resize_reflow_grow_shrink_and_rows() {
        // Grow: wrapped lines unwrap.
        let mut t = Terminal::with_scrollback(5, 3, 100);
        t.feed_str("abcdefghij");
        t.grid_mut().resize(10, 3);
        assert_eq!(row_text(&t, 0), "abcdefghij");
        assert!(!t.grid().screen_row(0).unwrap().is_wrapped());

        // Shrink: one line wraps over more rows; scrollback absorbs overflow.
        let mut t2 = Terminal::with_scrollback(10, 2, 100);
        t2.feed_str("abcdefghij\r\nklm");
        t2.grid_mut().resize(4, 2);
        // Logical content preserved: plain text joins soft-wrapped rows.
        assert_eq!(t2.grid().to_plain_text(), "abcdefghij\nklm");

        // Row shrink spills to scrollback; grow pulls rows back.
        let mut t3 = Terminal::with_scrollback(10, 4, 100);
        t3.feed_str("1\r\n2\r\n3\r\n4");
        t3.grid_mut().resize(10, 2);
        assert_eq!(t3.grid().scrollback_len(), 2);
        assert_eq!(row_text(&t3, 0), "3");
        t3.grid_mut().resize(10, 4);
        assert_eq!(row_text(&t3, 0), "1");
        assert_eq!(row_text(&t3, 3), "4");
    }

    #[test]
    fn resize_preserves_cursor_logical_offset() {
        let mut t = Terminal::with_scrollback(5, 4, 100);
        t.feed_str("abcdefgh");
        assert_eq!(t.grid().cursor().col, 3);
        t.grid_mut().resize(3, 6);
        // Cursor was after 'h' (offset 8): row 2 (cells 6..8), col 2.
        assert_eq!(t.grid().cursor(), crate::grid::CursorPos { col: 2, row: 2 });

        // Wide glyph straddling the new edge: padded, moved whole, and
        // the tracked cursor lands after it on the next row.
        let mut t2 = Terminal::with_scrollback(4, 4, 100);
        t2.feed_str("aあ");
        t2.grid_mut().resize(2, 4);
        // The rewrapped line is 2 rows; with the 3 pre-existing blank
        // rows the first wrapped row spills into scrollback.
        assert_eq!(t2.grid().screen_row(0).unwrap().text(), "あ");
        assert_eq!(
            t2.grid().cursor(),
            crate::grid::CursorPos { col: 1, row: 0 }
        );
        assert_eq!(t2.grid().to_plain_text(), "aあ");
    }

    #[test]
    fn links_detected_in_grid_rows_with_cell_ranges() {
        let mut t = term(60, 3);
        t.feed_str("error in src/main.rs:42:7: boom\r\nok");
        let links = t.grid().screen_row_links(0);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].path, "src/main.rs");
        assert_eq!((links[0].line, links[0].col), (42, 7));
        assert_eq!(links[0].cell_start, 9);
        let row = t.grid().screen_row(0).unwrap().text();
        assert_eq!(
            &row[links[0].byte_start..links[0].byte_end],
            "src/main.rs:42:7"
        );
        assert_eq!(t.grid().all_links().len(), 1);
        assert_eq!(detect_links_in_text("nothing here").len(), 0);
    }

    #[test]
    fn cargo_build_output_scenario() {
        let mut t = Terminal::with_scrollback(100, 6, 1_000);
        t.feed_str(
            "\x1b[1m\x1b[36m   Compiling\x1b[0m demo v0.1.0\r\n\
             \x1b[1m\x1b[31merror[E0308]\x1b[0m: mismatched types\r\n\
             \x1b[0m \x1b[1m\x1b[94m-->\x1b[0m src/main.rs:12:9\r\n\
             \x1b[1m\x1b[31merror\x1b[0m: could not compile `demo`\r\n",
        );
        let all = t.grid().all_links();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].link.path, "src/main.rs");
        assert_eq!((all[0].link.line, all[0].link.col), (12, 9));
        let plain = t.grid().to_plain_text();
        assert!(plain.contains("Compiling demo"));
        assert!(plain.contains("error[E0308]"));
        assert!(!plain.contains('\x1b'));
    }

    #[test]
    fn ris_resets_everything() {
        let mut t = term(10, 3);
        t.feed_str("\x1b[31mabc\r\ndef\x1bc");
        assert_eq!(t.grid().to_plain_text(), "");
        assert_eq!(t.grid().pen(), Style::default());
        assert_eq!(t.grid().scrollback_len(), 0);
    }

    #[test]
    fn fuzz_seed_corpus_replays_without_panic() {
        // Every seed in fuzz/corpus/terminal must replay cleanly through
        // the same invariants the cargo-fuzz target checks. (When
        // cargo-fuzz finds a crash, its minimised input joins this
        // corpus and this test becomes its regression test.)
        let corpus =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/terminal");
        let mut entries: Vec<_> = std::fs::read_dir(&corpus)
            .expect("fuzz seed corpus exists")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        entries.sort();
        assert!(!entries.is_empty(), "seed corpus must not be empty");
        for path in entries {
            let data = std::fs::read(&path).unwrap();
            let mut t = Terminal::with_scrollback(37, 9, 64);
            t.feed(&data);
            let g = t.grid();
            assert!(g.cursor().col < g.cols(), "cursor col after {:?}", path);
            assert!(g.cursor().row < g.rows(), "cursor row after {:?}", path);
            assert!(g.scrollback_len() <= 64, "scrollback cap after {:?}", path);
            for r in 0..g.rows() {
                assert_eq!(g.screen_row(r).unwrap().cells().len(), g.cols());
            }
            let _ = g.all_links();
            let _ = g.to_plain_text();
        }
    }

    // -- property tests ----------------------------------------------------

    mod property_tests {
        use super::*;
        use tear_pbt::prelude::*;

        fn assert_invariants(t: &Terminal, cap: usize) {
            let g = t.grid();
            assert!(g.screen_row(g.rows()).is_none());
            for r in 0..g.rows() {
                assert_eq!(g.screen_row(r).unwrap().cells().len(), g.cols());
            }
            assert!(g.cursor().col < g.cols());
            assert!(g.cursor().row < g.rows());
            assert!(
                g.scrollback_len() <= cap,
                "scrollback {} > cap {}",
                g.scrollback_len(),
                cap
            );
        }

        #[test]
        fn arbitrary_bytes_never_panic_and_keep_invariants() {
            property(
                gens::tuple((
                    gens::bytes_len(0..4096),
                    gens::usize_range(1..=39),
                    gens::usize_range(1..=9),
                    gens::usize_range(0..=39),
                    gens::usize_range(1..=39),
                    gens::usize_range(1..=9),
                )),
                |_cx,
                 (data, cols, rows, cap, new_cols, new_rows): (
                    Vec<u8>,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                )| {
                    assume!(cols > 0 && rows > 0);
                    let mut t = Terminal::with_scrollback(cols, rows, cap);
                    // Feed in three arbitrary chunks.
                    let third = data.len() / 3;
                    t.feed(&data[..third]);
                    assert_invariants(&t, cap);
                    t.feed(&data[third..2 * third]);
                    t.feed(&data[2 * third..]);
                    assert_invariants(&t, cap);
                    t.grid_mut().resize(new_cols, new_rows);
                    assert_invariants(&t, cap);
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn printable_ascii_round_trip() {
            property(
                gens::vec(gens::char_range(' '..='~').filter(|c| *c != '\x1b'), 0..200),
                |_cx, chars: Vec<char>| {
                    let s: String = chars.into_iter().collect();
                    let mut t = Terminal::new(300, 3);
                    t.feed_str(&s);
                    prop_assert_eq!(
                        t.grid().screen_row(0).unwrap().text(),
                        s.trim_end().to_string()
                    );
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn resize_reflow_preserves_logical_text() {
            property(
                gens::tuple((
                    gens::vec(gens::char_range('a'..='z'), 0..150),
                    gens::usize_range(1..=79),
                    gens::usize_range(1..=79),
                    gens::usize_range(1..=5),
                )),
                |_cx, (chars, cols1, cols2, rows): (Vec<char>, usize, usize, usize)| {
                    let s: String = chars.into_iter().collect();
                    let mut t = Terminal::with_scrollback(cols1, rows, 10_000);
                    t.feed_str(&s);
                    let before = t.grid().to_plain_text();
                    prop_assert_eq!(&before, &s);
                    t.grid_mut().resize(cols2, rows);
                    prop_assert_eq!(t.grid().to_plain_text(), s.clone());
                    // Cursor stays on its logical offset: after the text.
                    let cur = t.grid().cursor();
                    prop_assert!(cur.col < cols2 && cur.row < rows);
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn feeding_is_associative_under_splitting() {
            const TABLE: [u8; 10] = [b'a', b'b', b'\r', b'\n', 0x1b, b'[', b'3', b'1', b'm', b'K'];
            property(
                gens::tuple((
                    gens::vec(gens::u8_range(0..=9), 0..300),
                    gens::usize_range(0..=299),
                )),
                |_cx, (data, split): (Vec<u8>, usize)| {
                    let data: Vec<u8> = data.iter().map(|&i| TABLE[i as usize]).collect();
                    let mut whole = Terminal::with_scrollback(20, 5, 100);
                    whole.feed(&data);
                    let mut split_t = Terminal::with_scrollback(20, 5, 100);
                    let at = split.min(data.len());
                    split_t.feed(&data[..at]);
                    split_t.feed(&data[at..]);
                    prop_assert_eq!(split_t.grid().to_plain_text(), whole.grid().to_plain_text());
                    prop_assert_eq!(split_t.grid().cursor(), whole.grid().cursor());
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }
    }
}
