//! Java grammar definition.
//!
//! Grammar: `tree-sitter-java` (MIT, tree-sitter/tree-sitter-java).
//! Highlight query: `queries/java/highlights.scm`, hand-written for
//! Kestrel against that grammar's node kinds — not copied from any
//! other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for Java, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/java/highlights.scm");

fn load_language() -> tree_sitter::Language {
    tree_sitter_java::LANGUAGE.into()
}

/// The [`LanguageDefinition`] for Java.
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Java, load_language, HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_query_compiles_against_grammar() {
        let definition = definition();
        assert_eq!(definition.language(), Language::Java);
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
            "number",
            "constant.builtin",
            "variable.parameter",
            "property",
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

    #[test]
    fn java_fold_query_compiles_and_folds() {
        use crate::LanguageRegistry;
        let registry = LanguageRegistry::builtin();
        let folder = registry.folder(Language::Java).unwrap();
        let mut parser = definition().parser().unwrap();
        let source = "class Day01 {\n    int solve() {\n        return 1;\n    }\n}\n";
        let tree = parser.parse_str(source, None).unwrap();
        assert!(!tree.has_error());
        let folds = folder.fold_ranges(&tree, source.as_bytes());
        assert!(
            folds
                .iter()
                .any(|f| f.end_row > f.start_row && f.end_byte <= source.len()),
            "expected a multi-line fold: {folds:?}"
        );
    }

    #[test]
    fn parses_java_source_without_error() {
        let mut parser = definition().parser().unwrap();
        let source = "package aoc.day01;\n\npublic class Day01 {\n    public static void main(String[] args) {\n        int day = 1;\n    }\n}\n";
        let tree = parser.parse_str(source, None).unwrap();
        assert_eq!(tree.root_node().kind(), "program");
        assert!(!tree.has_error(), "sexp: {}", tree.to_sexp());
    }
}
