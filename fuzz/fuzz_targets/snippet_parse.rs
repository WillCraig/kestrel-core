//! Fuzz target for the LSP snippet parser (untrusted server bytes):
//! completion `insertText` values are server-controlled, so a hostile
//! or buggy server must not be able to panic the editor, overflow the
//! stack with deep nesting, or expand to out-of-bounds tabstops.
//!
//! Invariants checked on every iteration: expansion is total (no
//! panic), every tabstop is a valid char-boundary byte range inside
//! the expanded text, tab order is 1..n then 0, and re-expanding the
//! parse of the same input is deterministic. Crashes found by
//! cargo-fuzz become regression tests in
//! `crates/lsp/src/completion.rs`.

#![no_main]

use kestrel_lsp::completion::snippet::{expand_snippet, Snippet};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    let expanded = expand_snippet(input);

    for stop in &expanded.tabstops {
        assert!(stop.start <= stop.end, "tabstop range inverted: {stop:?}");
        assert!(
            stop.end <= expanded.text.len(),
            "tabstop past end of text: {stop:?} vs {:?}",
            expanded.text
        );
        assert!(
            expanded.text.is_char_boundary(stop.start),
            "tabstop start not a char boundary: {stop:?}"
        );
        assert!(
            expanded.text.is_char_boundary(stop.end),
            "tabstop end not a char boundary: {stop:?}"
        );
        if let Some(choices) = &stop.choices {
            assert!(!choices.is_empty(), "choice tabstop with no choices");
        }
    }

    // Tab order: non-zero indices ascending, then the final 0.
    let keys: Vec<(bool, u32)> = expanded
        .tabstops
        .iter()
        .map(|t| (t.index == 0, t.index))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "tabstops out of tab order");

    // Parsing is a pure function of the input: two runs agree.
    let reparsed = Snippet::parse(input);
    let again = reparsed.expand(&|_| None);
    assert_eq!(again.text, expanded.text);
    assert_eq!(again.tabstops, expanded.tabstops);
});
