#![no_main]

//! Fuzz target: Blood fallback lexer over arbitrary bytes.
//!
//! Invariants asserted on every iteration (a violation is a fuzzer
//! finding): spans are sorted, disjoint, non-empty, inside the
//! input, on char boundaries when the input is valid UTF-8, and the
//! lexer never panics — including on invalid UTF-8, unterminated
//! strings/comments, and stray quotes.

use kestrel_syntax::{Language, LanguageRegistry};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Keep iterations fast; libFuzzer's own input-size handling applies
    // on top of this.
    if data.len() > 64 * 1024 {
        return;
    }
    let registry = LanguageRegistry::builtin();
    let Some(spans) = registry.fallback_highlight(Language::Blood, data) else {
        panic!("Blood must always have a fallback highlighter");
    };
    let text = std::str::from_utf8(data).ok();
    let mut previous_end = 0;
    for span in &spans {
        assert!(
            span.start_byte >= previous_end,
            "overlap/unsorted: {spans:?}"
        );
        assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
        assert!(
            span.end_byte <= data.len(),
            "span {span:?} escapes input of {} bytes",
            data.len()
        );
        assert!(!span.scope.is_plain(), "plain spans emitted: {span:?}");
        if let Some(text) = text {
            assert!(
                text.is_char_boundary(span.start_byte) && text.is_char_boundary(span.end_byte),
                "span {span:?} splits a char in {text:?}"
            );
        }
        previous_end = span.end_byte;
    }
    // Determinism: same input, same spans.
    assert_eq!(
        spans,
        registry.fallback_highlight(Language::Blood, data).unwrap()
    );
});
