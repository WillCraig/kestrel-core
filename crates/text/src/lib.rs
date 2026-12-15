//! Text layout: display columns, tab expansion, soft wrapping and (later)
//! shaping.

pub mod wrap;

pub use wrap::{
    wrap_line, CharWidth, ColumnWidth, MonospaceWidth, Segment, WidthProvider, WrapConfig, WrapMap,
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
