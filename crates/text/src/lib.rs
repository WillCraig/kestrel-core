//! Text layout: display columns, tab expansion, shaping, and line-layout
//! caching. Shaping and the cache live in [`layout`]; see that module for
//! the coordinate model (char columns vs points) shared with the buffer
//! and render crates.

pub mod layout;

pub use layout::{
    CacheStats, Cluster, Direction, FontKey, FontMetrics, Glyph, GlyphRun, LaidOutLine,
    LayoutCache, MonospaceShaper, Shaper, DEFAULT_CHAR_WIDTH_RATIO, DEFAULT_FONT_SIZE,
    DEFAULT_TAB_WIDTH,
};

/// Display width of "line" in columns, expanding tabs to "tab_width" stops.
///
/// Placeholder: every non-tab char counts as one column. East Asian wide
/// chars, combining marks and emoji are tracked in the backlog.
pub fn display_columns(line: &str, tab_width: usize) -> usize {
    let tab_width = tab_width.max(1);
    line.chars().fold(0, |col, c| {
        if c == '\t' {
            col + (tab_width - col % tab_width)
        } else {
            col + 1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_expand_to_next_stop() {
        assert_eq!(display_columns("abc", 4), 3);
        assert_eq!(display_columns("\tx", 4), 5);
        assert_eq!(display_columns("ab\tx", 4), 5);
        assert_eq!(display_columns("", 4), 0);
    }
}
