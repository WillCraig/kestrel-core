//! Terminal: streaming output buffer, ANSI/VT parsing, styled scrollback.
//!
//! New code should use [`vt::Terminal`] (a `vte`-driven styled grid with
//! capped scrollback, resize reflow, and clickable `file:line:col`
//! detection — see [`grid`]). [`OutputBuffer`] remains as a minimal
//! line-oriented buffer for simple plain-text consumers.
//!
//! ```
//! use kestrel_terminal::vt::Terminal;
//!
//! let mut t = Terminal::new(80, 24);
//! t.feed_str("\x1b[32mok\x1b[0m src/main.rs:1:1\n");
//! assert_eq!(t.grid().all_links()[0].link.path, "src/main.rs");
//! ```

pub mod grid;
pub mod vt;

pub use grid::{
    detect_links_in_text, Cell, Color, CursorPos, FileLink, Grid, LocatedLink, Row, Style,
    Underline,
};
pub use vt::Terminal;

use std::collections::VecDeque;

/// Line-oriented scrollback with a fixed cap.
#[derive(Debug, Clone)]
pub struct OutputBuffer {
    lines: VecDeque<String>,
    partial: String,
    max_lines: usize,
}

impl OutputBuffer {
    pub fn new(max_lines: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            partial: String::new(),
            max_lines: max_lines.max(1),
        }
    }

    /// Appends a chunk of streamed output, splitting on newlines.
    pub fn push(&mut self, chunk: &str) {
        for (i, piece) in chunk.split('\n').enumerate() {
            if i > 0 {
                let line = std::mem::take(&mut self.partial);
                self.lines.push_back(line);
                if self.lines.len() > self.max_lines {
                    self.lines.pop_front();
                }
            }
            self.partial.push_str(piece);
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    /// The trailing line not yet ended by a newline.
    pub fn partial(&self) -> &str {
        &self.partial
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_chunks_and_caps_scrollback() {
        let mut b = OutputBuffer::new(2);
        b.push("a\nb");
        b.push("c\nd\ne");
        assert_eq!(b.lines().collect::<Vec<_>>(), vec!["bc", "d"]);
        assert_eq!(b.partial(), "e");
    }
}
