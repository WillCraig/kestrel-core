//! C grammar definition.
//!
//! Grammar: `tree-sitter-c` (MIT, tree-sitter/tree-sitter-c).
//! Highlight query: `queries/c/highlights.scm`, hand-written for
//! Kestrel against that grammar's node kinds — not copied from any
//! other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for C, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/c/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_c::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for C.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::C, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::C);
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
            "operator",
        ] {
            assert!(
                highlighter.capture_names().contains(&expected),
                "missing capture @{expected}"
            );
        }
    }
}
