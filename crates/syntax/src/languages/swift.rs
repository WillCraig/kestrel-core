//! Swift grammar definition.
//!
//! Grammar: `tree-sitter-swift` (MIT, alex-pinkus/tree-sitter-swift).
//! Highlight query: `queries/swift/highlights.scm`, hand-written for
//! Kestrel against that grammar's node kinds — not copied from any
//! other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for Swift, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/swift/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_swift::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for Swift.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Swift, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swift_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::Swift);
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
            "constant",
            "attribute",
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
