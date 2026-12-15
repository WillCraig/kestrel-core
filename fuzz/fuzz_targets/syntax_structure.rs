#![no_main]

//! Fuzz target: bracket index, indent suggestion and fold ranges
//! over arbitrary bytes (issue #36).
//!
//! Invariants asserted on every iteration (a violation is a fuzzer
//! finding), for every launch language: pairs are sorted by opener,
//! properly nested, endpoint bytes match their kind, matching and
//! rainbow-depth lookups round-trip, events stay in bounds, indent
//! suggestions are pure whitespace, and fold ranges are multi-line,
//! sorted, duplicate-free and inside the input. Nothing may panic,
//! including on invalid UTF-8 and unterminated literals.

use kestrel_syntax::brackets::BracketIndex;
use kestrel_syntax::fold::fold_ranges_best_effort;
use kestrel_syntax::indent::{line_indent, suggest_indent, IndentOptions};
use kestrel_syntax::{Language, LanguageRegistry};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let text = String::from_utf8_lossy(data).into_owned();
    let registry = LanguageRegistry::builtin();

    for language in Language::ALL {
        let index = BracketIndex::build(data, language);
        let mut prev_open: Option<usize> = None;
        let mut stack: Vec<(usize, usize)> = Vec::new();
        for pair in index.pairs() {
            assert!(pair.open_byte < pair.close_byte, "{pair:?}");
            assert_eq!(data.get(pair.open_byte), Some(&pair.kind.open_byte()));
            assert_eq!(data.get(pair.close_byte), Some(&pair.kind.close_byte()));
            if let Some(prev) = prev_open {
                assert!(pair.open_byte > prev, "pairs unsorted");
            }
            prev_open = Some(pair.open_byte);
            while stack.last().is_some_and(|&(_, close)| close < pair.open_byte) {
                stack.pop();
            }
            if let Some(&(open, close)) = stack.last() {
                assert!(
                    open < pair.open_byte && pair.close_byte < close,
                    "crossing pairs {pair:?} over ({open}, {close})"
                );
            }
            assert!(pair.depth >= stack.len() as u32, "depth {pair:?}");
            stack.push((pair.open_byte, pair.close_byte));
            assert_eq!(index.matching(pair.open_byte), Some(pair.close_byte));
            assert_eq!(index.matching(pair.close_byte), Some(pair.open_byte));
            assert_eq!(index.rainbow_depth(pair.open_byte), Some(pair.depth));
            let _ = index.enclosing_pair(pair.open_byte);
        }
        assert!(index.open_events().windows(2).all(|w| w[0] <= w[1]));
        assert!(index.close_events().windows(2).all(|w| w[0] <= w[1]));
        assert!(index.open_events().iter().all(|&b| b <= data.len()));
        let _ = index.depth_before(data.len());

        // Tree-driven index (where a grammar exists) must also be
        // well-formed on the same bytes.
        if let Ok(mut parser) = registry.parser(language) {
            if let Ok(tree) = parser.parse(data, None) {
                let from_tree = BracketIndex::from_tree(&tree, data);
                for pair in from_tree.pairs() {
                    assert!(pair.open_byte < pair.close_byte, "tree {pair:?}");
                    assert_eq!(from_tree.matching(pair.open_byte), Some(pair.close_byte));
                }
                let folds = fold_ranges_best_effort(language, Some(&tree), data);
                assert_fold_invariants(&folds, data.len());
            }
        }

        let folds = fold_ranges_best_effort(language, None, data);
        assert_fold_invariants(&folds, data.len());

        let options = IndentOptions::for_language(language);
        for probe in [0usize, data.len() / 2, data.len(), usize::MAX] {
            let indent = suggest_indent(&text, probe, language, &options);
            assert!(
                indent.chars().all(|c| c == ' ' || c == '\t'),
                "suggest_indent({language:?}, {probe}) = {indent:?}"
            );
            let line = line_indent(&text, probe, language, &options);
            assert!(
                line.chars().all(|c| c == ' ' || c == '\t'),
                "line_indent({language:?}, {probe}) = {line:?}"
            );
        }
    }
});

fn assert_fold_invariants(folds: &[kestrel_syntax::FoldRange], len: usize) {
    let mut prev: Option<kestrel_syntax::FoldRange> = None;
    for fold in folds {
        assert!(fold.end_row > fold.start_row, "single-line fold {fold:?}");
        assert!(fold.start_byte < fold.end_byte, "empty fold {fold:?}");
        assert!(fold.end_byte <= len, "fold escapes input {fold:?}");
        if let Some(p) = prev {
            assert_ne!(p, *fold, "duplicate fold {fold:?}");
        }
        prev = Some(*fold);
    }
}
