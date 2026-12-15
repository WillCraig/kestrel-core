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
    use crate::Scope;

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

    /// Scope of the span covering `text` at its first occurrence in
    /// `source` (the golden fixture pins the full span list; this
    /// pins the *intent* of the #395 captures). Adjacent same-scope
    /// spans coalesce, so the covering span may be wider than
    /// `text` (e.g. `<?`).
    fn scope_of(source: &str, text: &str) -> Scope {
        scope_of_nth(source, text, 0)
    }

    fn scope_of_nth(source: &str, text: &str, nth: usize) -> Scope {
        let definition = definition();
        let mut parser = definition.parser().unwrap();
        let tree = parser.parse_str(source, None).unwrap();
        assert!(!tree.has_error(), "sexp: {}", tree.to_sexp());
        let spans = definition
            .highlighter()
            .unwrap()
            .highlight_all(&tree, source.as_bytes());
        let mut at = 0;
        for i in 0..=nth {
            at = source[at..].find(text).unwrap() + at;
            if i < nth {
                at += 1;
            }
        }
        spans
            .iter()
            .find(|s| s.start_byte <= at && at + text.len() <= s.end_byte)
            .map(|s| s.scope)
            .unwrap_or_else(|| panic!("no span covering {text:?} at {at}; spans: {spans:?}"))
    }

    #[test]
    fn modern_java_constructs_highlight_with_intended_scopes() {
        // Records: keyword, declaration name and compact-constructor
        // name are type-shaped, not plain variables (#395).
        let record = "record Point(int x) {\n    public Point { }\n}\n";
        assert_eq!(scope_of(record, "record"), Scope::Keyword);
        assert_eq!(scope_of(record, "Point"), Scope::Type);
        assert_eq!(scope_of_nth(record, "Point", 1), Scope::Type);

        // Switch-expression guard (`when`, Java 21) is a control
        // keyword; the pattern variable stays a variable.
        let switch = "class A { int f(Object o) { return switch (o) { case String s when s.isEmpty() -> 1; default -> 0; }; } }\n";
        assert_eq!(scope_of(switch, "when"), Scope::KeywordControl);

        // Inferred multi-parameter lambda parameters are parameters,
        // like the typed and single-identifier forms.
        let lambda = "class A { void f() { Object g = (alpha, beta) -> alpha; } }\n";
        assert_eq!(scope_of(lambda, "alpha"), Scope::VariableParameter);
        assert_eq!(scope_of(lambda, "beta"), Scope::VariableParameter);

        // Method-reference targets are calls.
        let reference =
            "class A { void f() { Object r = String::valueOf; Object s = this::toString; } }\n";
        assert_eq!(scope_of(reference, "valueOf"), Scope::FunctionCall);
        assert_eq!(scope_of(reference, "toString"), Scope::FunctionCall);

        // Annotation types and their elements.
        let ann = "@interface Ann { String value() default \"\"; }\n";
        assert_eq!(scope_of(ann, "Ann"), Scope::Type);
        assert_eq!(scope_of(ann, "value"), Scope::Function);

        // Wildcard `?` is an operator.
        let wildcard = "class A { Object f(List<? extends Number> xs) { return xs; } }\n";
        assert_eq!(scope_of(wildcard, "?"), Scope::Operator);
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
