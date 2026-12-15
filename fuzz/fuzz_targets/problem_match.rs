//! Fuzz target for the problem matchers (`kestrel-tasks::problems`).
//!
//! Compiler output arrives from a remote host and is untrusted:
//! arbitrary bytes, ANSI escapes, paths with hostile shapes. The
//! parser must be total, chunk-split-invariant (streamed `Output`
//! frames split anywhere), and every emitted problem must satisfy
//! the field invariants the editor UI relies on (positive positions,
//! non-empty files, no newlines in single-line fields, bounded
//! context).
//!
//! Run: `cargo fuzz run problem_match` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_tasks::problems::{parse_problems, strip_ansi, ProblemParser};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let text: String = String::from_utf8_lossy(&data[1..]).chars().take(8192).collect();
    let chunk_bytes = usize::from(data[0]) % 64 + 1;

    let expected = parse_problems(&text);
    for p in &expected {
        assert!(p.line.is_none_or(|n| n > 0), "line must be positive: {p:?}");
        assert!(p.col.is_none_or(|n| n > 0), "col must be positive: {p:?}");
        if let Some(f) = &p.file {
            assert!(!f.is_empty(), "file must be non-empty: {p:?}");
            assert!(!f.contains('\n'), "file must not contain newline: {p:?}");
        }
        assert!(!p.message.contains('\n'), "message newline: {p:?}");
        assert!(p.context.len() <= 16, "context cap: {p:?}");
        for line in &p.context {
            assert!(!line.contains('\n'), "context newline: {p:?}");
        }
    }

    // Chunked feeding at arbitrary byte offsets (snapped to char
    // boundaries, as real &str chunks must be) equals one-shot.
    let mut parser = ProblemParser::default();
    let mut at = 0;
    while at < text.len() {
        let mut end = (at + chunk_bytes).min(text.len());
        while end < text.len() && !text.is_char_boundary(end) {
            end += 1;
        }
        parser.feed(&text[at..end]);
        at = end;
    }
    parser.finish();
    assert_eq!(
        parser.problems(),
        expected.as_slice(),
        "chunked feed diverged from one-shot parse"
    );

    // ANSI stripping is total and idempotent, and no ESC survives.
    let stripped = strip_ansi(&text);
    assert!(!stripped.contains('\u{1b}'), "ESC survived stripping");
    assert_eq!(strip_ansi(&stripped), stripped, "strip_ansi not idempotent");
});
