//! Rust grammar definition.
//!
//! Grammar: `tree-sitter-rust` (MIT, tree-sitter community). Highlight
//! query: `queries/rust/highlights.scm`, hand-written for Kestrel against
//! that grammar's node kinds — not copied from any other editor (see
//! LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for Rust, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/rust/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for Rust.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Rust, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::Rust);
        let highlighter = definition.highlighter().unwrap();
        // Spot-check the capture vocabulary the query is built around.
        for expected in [
            "comment",
            "keyword",
            "keyword.control",
            "function",
            "function.call",
            "type",
            "type.builtin",
            "string",
            "number",
            "macro",
            "attribute",
            "lifetime",
            "variable.parameter",
            "property",
            "constant",
            "constant.builtin",
            "operator",
            "module",
        ] {
            assert!(
                highlighter.capture_names().contains(&expected),
                "missing capture @{expected}"
            );
        }
    }
}
