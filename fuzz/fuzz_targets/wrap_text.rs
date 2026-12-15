//! Fuzz target: wrap arbitrary text and check WrapMap invariants.
//!
//! Run with `cargo fuzz run wrap_text` from the repository root. The first
//! bytes of the input select the wrap width, tab width and indent
//! preservation; the rest is interpreted as UTF-8 text (invalid sequences
//! are lossily replaced, which also exercises multi-byte handling) split
//! into logical lines on '\n'. A second pass applies a derived splice edit
//! and checks the result matches a fresh build. Any panic is a bug: the
//! wrapper must terminate and keep its partition/mapping invariants on
//! arbitrary (untrusted) editor content.

#![no_main]

use kestrel_text::wrap::{ColumnWidth, WrapConfig, WrapMap};
use libfuzzer_sys::fuzz_target;

/// Mirrors `wrap.rs`'s documented contract: a trailing line terminator
/// (`\r\n`, `\n` or `\r`) is stripped before wrapping, so segments
/// cover only the stripped content. (Lines here are split on '\n', so
/// only a trailing '\r' from CRLF text can appear — the crash input
/// that motivated this helper ended a line with '\r'.)
fn content(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

fn check(map: &WrapMap<ColumnWidth>, lines: &[String]) {
    assert_eq!(map.line_count(), lines.len());
    let mut row = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let line = content(line);
        let segs = map.segments_for_line(idx).expect("line in bounds");
        assert!(!segs.is_empty());
        assert_eq!(segs.first().unwrap().byte_range.start, 0);
        assert_eq!(segs.last().unwrap().byte_range.end, line.len());
        for pair in segs.windows(2) {
            assert_eq!(pair[0].byte_range.end, pair[1].byte_range.start);
        }
        for seg in segs {
            assert!(seg.width >= seg.indent_width);
        }
        for r in row..row + segs.len() {
            assert_eq!(map.line_for_row(r), Some(idx));
        }
        for offset in 0..=line.len() {
            let (r, within) = map.locate(idx, offset).expect("offset in bounds");
            let seg = map.segment(r).unwrap();
            assert_eq!(seg.byte_range.start + within, offset);
        }
        row += segs.len();
    }
    assert_eq!(map.row_count(), row);
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let width = f64::from(data[0] % 32 + 1);
    let tab_width = usize::from(data[1] % 8 + 1);
    let preserve = data[2] % 2 == 0;
    let text = String::from_utf8_lossy(&data[3..]).into_owned();
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();

    let config =
        || WrapConfig::new(width, ColumnWidth::new(tab_width)).with_preserve_indent(preserve);
    let mut map = WrapMap::new(config(), lines.iter().map(String::as_str));
    check(&map, &lines);

    if !lines.is_empty() {
        let first = usize::from(data[1]) % (lines.len() + 1);
        let removed = (usize::from(data[2]) % 3).min(lines.len() - first);
        let replacement: Vec<String> = text
            .split('\n')
            .filter(|l| l.contains("edited"))
            .map(str::to_string)
            .collect();
        let mut mutated = lines.clone();
        mutated.splice(first..first + removed, replacement.clone());
        map.apply_edit(first, removed, replacement.iter().map(String::as_str));
        check(&map, &mutated);

        let fresh = WrapMap::new(config(), mutated.iter().map(String::as_str));
        assert_eq!(map.row_count(), fresh.row_count());
        for line in 0..mutated.len() {
            assert_eq!(map.segments_for_line(line), fresh.segments_for_line(line));
        }
    }
});
