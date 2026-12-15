//! C++ grammar definition.
//!
//! Grammar: `tree-sitter-cpp` (MIT, tree-sitter/tree-sitter-cpp).
//! Highlight query: `queries/cpp/highlights.scm`, hand-written for
//! Kestrel against that grammar's node kinds — not copied from any
//! other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for C++, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/cpp/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_cpp::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for C++.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Cpp, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpp_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::Cpp);
        let highlighter = definition.highlighter().unwrap();
        for expected in [
            "comment",
            "keyword",
            "keyword.control",
            "function",
            "function.call",
            "type",
            "type.builtin",
            "string",
            "string.escape",
            "character",
            "number",
            "constant.builtin",
            "variable.parameter",
            "property",
            "constant",
            "macro",
            "module",
            "operator",
        ] {
            assert!(
                highlighter.capture_names().contains(&expected),
                "missing capture @{expected}"
            );
        }
    }
}
