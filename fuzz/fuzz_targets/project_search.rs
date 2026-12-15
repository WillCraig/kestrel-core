#![no_main]

//! Fuzz target: untrusted file contents + untrusted pattern bytes through
//! the project search engine.
//!
//! Invariants asserted on every run:
//! * the search never panics, whatever the content/pattern bytes are;
//! * every reported range lies within its line, on char boundaries, in
//!   ascending order, and its line number is >= 1;
//! * the replace preview's match total equals the number of ranges found.

use kestrel_search::project::{
    collect_matches, preview_replace, preview_replace_with_options, CancellationToken,
    CaseSensitivity, SearchOptions,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    // First half (bounded) is the pattern; the rest is file content.
    let split = data.len() / 2;
    let pattern: String = String::from_utf8_lossy(&data[..split])
        .chars()
        .take(32)
        .collect();
    if pattern.is_empty() {
        return;
    }
    let content = &data[split..];

    let dir = std::env::temp_dir().join(format!(
        "kestrel-fuzz-project-search-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if std::fs::write(dir.join("fuzz.txt"), content).is_err() {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let option_sets = [
        SearchOptions::literal(&pattern).with_case(CaseSensitivity::Sensitive),
        SearchOptions::regex(&pattern).with_case(CaseSensitivity::Sensitive),
        SearchOptions::literal(&pattern).with_whole_word(true),
    ];
    for options in &option_sets {
        // Invalid regexes / empty patterns are fine; panics are not.
        let Ok((matches, _stats)) = collect_matches(&dir, options, &CancellationToken::new())
        else {
            continue;
        };
        let mut range_total = 0usize;
        for matched in &matches {
            assert!(matched.line_number >= 1);
            let mut previous_end = 0usize;
            for range in &matched.ranges {
                range_total += 1;
                assert!(range.start >= previous_end);
                assert!(range.end >= range.start && range.end <= matched.line.len());
                assert!(matched.line.is_char_boundary(range.start));
                assert!(matched.line.is_char_boundary(range.end));
                previous_end = range.end;
            }
        }
        let preview = preview_replace(&matches, "$1 replacement");
        assert_eq!(preview.total_matches, range_total);
        if let Ok(preview) = preview_replace_with_options(&matches, options, "$0-$1-$$") {
            assert_eq!(preview.total_matches, range_total);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
});
