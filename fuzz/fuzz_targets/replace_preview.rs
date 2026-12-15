#![no_main]

//! Fuzz target: hand-built (potentially nonsensical) search matches through
//! the replace-preview builder.
//!
//! The preview builder must never panic — overlapping, zero-width,
//! out-of-bounds, and unsorted ranges are all handled defensively — and
//! its totals must always agree with the ranges it was given.

use kestrel_search::project::{
    preview_replace, preview_replace_with_options, MatchRange, SearchMatch, SearchOptions,
};
use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    // A single-line string derived from the fuzz bytes (line breaks and
    // NULs neutralised so the line is one displayable line).
    let line: String = String::from_utf8_lossy(data)
        .chars()
        .take(200)
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\0' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let replacement: String = String::from_utf8_lossy(&data[data.len() / 2..])
        .chars()
        .take(32)
        .collect();

    // Derive up to four ranges from the fuzz bytes themselves, snapped to
    // char boundaries; sorting is deliberately left to the builder's
    // inputs being arbitrary — ranges may overlap or exceed the line when
    // the byte arithmetic below goes out of bounds... it cannot: offsets
    // are taken modulo the line length and snapped inwards.
    let mut ranges = Vec::new();
    if !line.is_empty() {
        for chunk in data.chunks(16).take(4) {
            let mut offset = 0usize;
            for byte in chunk {
                offset = offset.wrapping_mul(31).wrapping_add(*byte as usize);
            }
            let start = line.floor_char_boundary(offset % line.len());
            let end = line.ceil_char_boundary(line.len().min(start + chunk.len()));
            ranges.push(MatchRange::new(start, end));
        }
    }

    let matches = vec![SearchMatch {
        path: PathBuf::from("fuzz.txt"),
        line_number: 1,
        line: line.clone(),
        ranges: ranges.clone(),
    }];

    let preview = preview_replace(&matches, &replacement);
    assert_eq!(preview.total_matches, ranges.len());
    assert_eq!(preview.total_files, 1);
    assert_eq!(preview.files[0].lines.len(), 1);
    assert_eq!(preview.files[0].lines[0].original, line);

    let options = SearchOptions::regex("(fuzz|\\w+)");
    let preview = preview_replace_with_options(&matches, &options, &replacement).unwrap();
    assert_eq!(preview.total_matches, ranges.len());
});
