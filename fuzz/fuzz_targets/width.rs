//! Fuzz target for `kestrel-text` width/column mapping.
//!
//! The width functions consume already-validated `&str` (decoded files and
//! buffer text), so the property under test is robustness: no panics and no
//! broken invariants for any string — including lone combining marks,
//! ZWJ/emoji edge cases, control characters and absurd tab widths — plus
//! the end-of-line and round-trip invariants the editor's caret math relies
//! on.
//!
//! Run with: `cargo fuzz run width` (requires nightly; see cargo-fuzz docs).

#![no_main]

use kestrel_text::{
    byte_offset_to_column, char_offset_to_column, column_to_byte_offset, column_to_char_offset,
    display_columns, grapheme_width,
};
use libfuzzer_sys::arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Arbitrary)]
struct Input<'a> {
    text: &'a [u8],
    tab_width: usize,
    offset: usize,
}

fn check(text: &str, tab_width: usize, offset: usize) {
    let total = display_columns(text, tab_width);
    let n_chars = text.chars().count();

    // End-of-line invariants for any tab width (including 0 and usize::MAX).
    assert_eq!(char_offset_to_column(text, usize::MAX, tab_width), total);
    assert_eq!(column_to_char_offset(text, total, tab_width), n_chars);
    assert_eq!(byte_offset_to_column(text, usize::MAX, tab_width), total);
    assert_eq!(column_to_byte_offset(text, total, tab_width), text.len());

    // Spot-check arbitrary offsets never panic and stay in range.
    for probe in [0, 1, offset, n_chars, n_chars.saturating_add(1)] {
        let col = char_offset_to_column(text, probe, tab_width);
        assert!(col <= total);
        assert!(column_to_char_offset(text, col, tab_width) <= n_chars);
        let byte_col = byte_offset_to_column(text, probe, tab_width);
        assert!(byte_col <= total);
    }
    for probe in [0, 1, offset, total, total.saturating_add(1)] {
        let ch = column_to_char_offset(text, probe, tab_width);
        assert!(ch <= n_chars);
        let byte = column_to_byte_offset(text, probe, tab_width);
        assert!(byte <= text.len() && text.is_char_boundary(byte));
    }

    // Exhaustive checks assume columns cannot saturate: with an enormous
    // tab width every column past the first tab collapses to usize::MAX,
    // where "at a grapheme boundary" and "past end of line" coincide. The
    // end/spot invariants above still run for those inputs.
    if n_chars > 256 || tab_width > 4096 {
        return;
    }

    // Exhaustive small-input invariants.
    let cols: Vec<usize> = (0..=n_chars)
        .map(|off| char_offset_to_column(text, off, tab_width))
        .collect();
    assert!(cols.windows(2).all(|w| w[0] <= w[1]));

    let mut col = 0usize;
    let mut ch = 0usize;
    for (byte, grapheme) in text.grapheme_indices(true) {
        if grapheme_width(grapheme) > 0 || grapheme == "\t" {
            assert_eq!(char_offset_to_column(text, ch, tab_width), col);
            assert_eq!(column_to_char_offset(text, col, tab_width), ch);
            assert_eq!(byte_offset_to_column(text, byte, tab_width), col);
            assert_eq!(column_to_byte_offset(text, col, tab_width), byte);
        }
        col = col.saturating_add(match grapheme {
            "\t" => {
                let tab = tab_width.max(1);
                tab - col % tab
            }
            _ => grapheme_width(grapheme),
        });
        ch += grapheme.chars().count();
    }
    assert_eq!(col, total);
}

fuzz_target!(|input: Input<'_>| {
    if let Ok(text) = std::str::from_utf8(input.text) {
        check(text, input.tab_width, input.offset);
    }
});
