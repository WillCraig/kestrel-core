//! Fuzz target for the JUnit XML / Gradle console test-result
//! parsers (`kestrel-tasks::test_results`).
//!
//! Report files (`build/test-results/test/TEST-*.xml`) and console
//! output arrive from a remote host and are untrusted: arbitrary
//! bytes, hostile nesting, huge attribute values. Both parsers must
//! be total (never panic), malformed XML must be a typed error, and
//! anything accepted must satisfy the invariants the test list UI
//! relies on (non-empty names/messages, positive line numbers).
//!
//! Run: `cargo fuzz run junit_xml` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_tasks::test_results::{parse_gradle_console_tests, parse_junit_xml};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text: String = String::from_utf8_lossy(data).chars().take(16384).collect();

    if let Ok(suites) = parse_junit_xml(&text) {
        assert!(!suites.is_empty(), "accepted XML must contain a suite");
        for suite in &suites {
            assert_eq!(
                suite.passed() + suite.failed() + suite.errors() + suite.skipped(),
                suite.total(),
                "counts must sum to total: {suite:?}"
            );
            for result in &suite.results {
                assert!(!result.name.is_empty(), "empty name: {result:?}");
                assert!(
                    !result.name.contains('\n'),
                    "newline in name: {result:?}"
                );
                if let Some(failure) = &result.failure {
                    assert!(!failure.message.is_empty(), "empty message: {failure:?}");
                    assert!(
                        failure.line.is_none_or(|n| n > 0),
                        "line must be positive: {failure:?}"
                    );
                    if let Some(file) = &failure.file {
                        assert!(!file.is_empty(), "empty file: {failure:?}");
                        assert!(!file.contains('\n'), "newline in file: {failure:?}");
                    }
                }
            }
        }
    }

    for result in parse_gradle_console_tests(&text) {
        assert!(!result.name.is_empty(), "empty console name: {result:?}");
        if let Some(failure) = &result.failure {
            assert!(!failure.message.is_empty(), "empty message: {failure:?}");
            assert!(
                failure.line.is_none_or(|n| n > 0),
                "line must be positive: {failure:?}"
            );
        }
    }
});
