#![no_main]

//! Fuzz target: incremental reparse after a fuzzed single edit.
//!
//! The input is split at its midpoint: the first half is the old source,
//! an edit replaces a middle slice of it with a slice of the second half,
//! and the tree is told about the edit via
//! `SyntaxTree::edit_for_replacement`. Invariant: the incrementally
//! produced tree is identical (S-expression, error-ness, highlighting) to
//! a fresh parse of the new source.

use kestrel_syntax::{Language, LanguageRegistry};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let mid = data.len() / 2;
    let old_source = &data[..mid];
    let inserted = &data[mid..];
    let edit_start = old_source.len() / 3;
    let edit_end = edit_start + old_source.len() / 4;

    let registry = LanguageRegistry::builtin();
    let Ok(mut parser) = registry.parser(Language::Rust) else {
        return;
    };
    let Ok(highlighter) = registry.highlighter(Language::Rust) else {
        return;
    };
    let Ok(mut tree) = parser.parse(old_source, None) else {
        return;
    };
    tree.edit_for_replacement(old_source, edit_start..edit_end, inserted);

    let mut new_source = Vec::with_capacity(old_source.len() + inserted.len());
    new_source.extend_from_slice(&old_source[..edit_start]);
    new_source.extend_from_slice(inserted);
    new_source.extend_from_slice(&old_source[edit_end..]);

    let Ok(incremental) = parser.parse(&new_source, Some(&tree)) else {
        return;
    };
    let Ok(fresh) = parser.parse(&new_source, None) else {
        return;
    };
    assert_eq!(
        incremental.to_sexp(),
        fresh.to_sexp(),
        "incremental tree diverged from fresh parse"
    );
    assert_eq!(incremental.has_error(), fresh.has_error());
    assert_eq!(
        highlighter.highlight_all(&incremental, &new_source),
        highlighter.highlight_all(&fresh, &new_source),
        "highlighting diverged after incremental reparse"
    );
});
