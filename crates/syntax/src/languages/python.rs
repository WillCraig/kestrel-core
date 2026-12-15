//! Python grammar definition.
//!
//! Grammar: `tree-sitter-python` (MIT, tree-sitter/tree-sitter-python).
//! Highlight query: `queries/python/highlights.scm`, hand-written for
//! Kestrel against that grammar's node kinds — not copied from any
//! other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for Python, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/python/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_python::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for Python.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Python, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::Python);
        let highlighter = definition.highlighter().unwrap();
        for expected in [
            "comment",
            "keyword",
            "keyword.control",
            "function",
            "function.call",
            "type",
            "string",
            "string.escape",
            "number",
            "constant.builtin",
            "variable.parameter",
            "property",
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
