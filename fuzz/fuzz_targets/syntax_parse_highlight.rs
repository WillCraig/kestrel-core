#![no_main]

//! Fuzz target: parse arbitrary bytes as Rust and highlight them.
//!
//! Invariants asserted on every iteration (a violation is a fuzzer
//! finding): highlight spans are sorted, disjoint, non-empty, inside the
//! requested byte range, and never panic on invalid UTF-8, out-of-range
//! ranges, or inverted ranges. Highlights both the full input and an
//! inner subrange derived from the input length.

use kestrel_syntax::{Language, LanguageRegistry};
use libfuzzer_sys::fuzz_target;

fn assert_invariants(
    source_len: usize,
    start: usize,
    end: usize,
    spans: &[kestrel_syntax::HighlightSpan],
) {
    let start = start.min(source_len);
    let end = end.min(source_len);
    let mut previous_end = start;
    for span in spans {
        assert!(
            span.start_byte >= previous_end,
            "overlap/unsorted: {spans:?}"
        );
        assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
        assert!(
            span.start_byte >= start && span.end_byte <= end,
            "span {span:?} escapes {start}..{end}"
        );
        previous_end = span.end_byte;
    }
}

fuzz_target!(|data: &[u8]| {
    // Keep iterations fast; libFuzzer's own input-size handling applies
    // on top of this.
    if data.len() > 64 * 1024 {
        return;
    }
    let registry = LanguageRegistry::builtin();
    let Ok(mut parser) = registry.parser(Language::Rust) else {
        return;
    };
    let Ok(highlighter) = registry.highlighter(Language::Rust) else {
        return;
    };
    let Ok(tree) = parser.parse(data, None) else {
        return;
    };

    let full = highlighter.highlight_all(&tree, data);
    assert_invariants(data.len(), 0, data.len(), &full);

    let third = data.len() / 3;
    let sub = highlighter.highlight(&tree, data, third..data.len() - third);
    assert_invariants(data.len(), third, data.len() - third, &sub);

    // Hostile ranges: beyond EOF and inverted. Must clamp, never panic.
    let clamped = highlighter.highlight(&tree, data, usize::MAX / 2..usize::MAX);
    assert_invariants(data.len(), usize::MAX / 2, usize::MAX, &clamped);
    let inverted = highlighter.highlight(&tree, data, data.len()..0);
    assert!(
        inverted.is_empty(),
        "inverted range must be empty: {inverted:?}"
    );
});
