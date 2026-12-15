//! Document outline symbols (issue #194).
//!
//! An [`Outliner`] compiles one language's outline query
//! (`queries/<language>/outline.scm`, hand-written for Kestrel — see
//! LICENSING.md) once and runs it over a [`SyntaxTree`] to produce
//! [`OutlineSymbol`]s: each declaration's name, its kind, the byte
//! range of the name, and the byte span of the whole declaration.
//! This is the local, offline source for a symbol picker / outline
//! list; when a language server is connected, the richer LSP
//! `documentSymbol` path (`kestrel-lsp::navigation`) wins.
//!
//! Query convention (shared shape, per-language captures): every
//! pattern captures the declaration node as `@range` and its name
//! identifier as `@name.<kind>`, where `<kind>` is one of
//! `class`, `interface`, `enum`, `record`, `annotation`, `method`,
//! `constructor` (see [`OutlineKind`]). Matches missing either
//! capture, or with an unrecognised kind, are skipped rather than
//! guessed at.
//!
//! ```
//! use kestrel_syntax::{Language, LanguageRegistry};
//!
//! let registry = LanguageRegistry::builtin();
//! let outliner = registry.outliner(Language::Java).unwrap();
//! let mut parser = registry.parser(Language::Java).unwrap();
//! let source = "class Day01 {\n    int solve() { return 1; }\n}\n";
//! let tree = parser.parse_str(source, None).unwrap();
//! let symbols = outliner.symbols(&tree, source.as_bytes());
//! let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
//! assert_eq!(names, ["Day01", "solve"]);
//! ```
use crate::parser::{LanguageDefinition, LanguageRegistry, SyntaxError, SyntaxTree};
use crate::Language;
use streaming_iterator::StreamingIterator;

/// What kind of declaration an [`OutlineSymbol`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutlineKind {
    /// `class` declaration.
    Class,
    /// `interface` declaration.
    Interface,
    /// `enum` declaration.
    Enum,
    /// `record` declaration.
    Record,
    /// `@interface` annotation-type declaration.
    Annotation,
    /// Method declaration.
    Method,
    /// Constructor or compact-constructor declaration.
    Constructor,
}

impl OutlineKind {
    /// Every kind, in declaration order.
    pub const ALL: [OutlineKind; 7] = [
        OutlineKind::Class,
        OutlineKind::Interface,
        OutlineKind::Enum,
        OutlineKind::Record,
        OutlineKind::Annotation,
        OutlineKind::Method,
        OutlineKind::Constructor,
    ];

    /// The query-capture suffix naming this kind (`"class"`, …).
    pub const fn capture_suffix(self) -> &'static str {
        match self {
            OutlineKind::Class => "class",
            OutlineKind::Interface => "interface",
            OutlineKind::Enum => "enum",
            OutlineKind::Record => "record",
            OutlineKind::Annotation => "annotation",
            OutlineKind::Method => "method",
            OutlineKind::Constructor => "constructor",
        }
    }

    /// The kind named by a capture suffix, if this runner knows it.
    pub fn from_capture_suffix(suffix: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.capture_suffix() == suffix)
    }
}

/// One declaration in a document outline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineSymbol {
    /// The declared name, decoded lossily from the source slice.
    pub name: String,
    /// What kind of declaration this is.
    pub kind: OutlineKind,
    /// Byte range of the name identifier within the source.
    pub name_start_byte: usize,
    /// Exclusive end byte of the name identifier.
    pub name_end_byte: usize,
    /// Byte offset of the whole declaration node.
    pub start_byte: usize,
    /// Exclusive end byte of the whole declaration node.
    pub end_byte: usize,
}

impl OutlineSymbol {
    /// Whether `byte` lies within the declaration's span.
    pub fn contains_byte(&self, byte: usize) -> bool {
        self.start_byte <= byte && byte < self.end_byte
    }

    /// The source slice of the name, when `source` covers it.
    pub fn name_in<'a>(&self, source: &'a [u8]) -> Option<&'a [u8]> {
        source.get(self.name_start_byte..self.name_end_byte)
    }
}

/// The outline query source shipped for `language`, if one exists.
pub fn outline_query_for(language: Language) -> Option<&'static str> {
    Some(match language {
        Language::Java => include_str!("../queries/java/outline.scm"),
        Language::Swift
        | Language::Blood
        | Language::Rust
        | Language::Cpp
        | Language::C
        | Language::Python
        | Language::TypeScript
        | Language::Tsx => return None,
    })
}

impl LanguageDefinition {
    /// Compiles this language's shipped outline query into an
    /// [`Outliner`].
    ///
    /// # Errors
    ///
    /// [`SyntaxError::NoOutlineQuery`] for languages without a query
    /// (everything but Java today), [`SyntaxError::OutlineQuery`]
    /// when the shipped query fails to compile against the grammar.
    pub fn outliner(&self) -> Result<Outliner, SyntaxError> {
        let source = outline_query_for(self.language())
            .ok_or(SyntaxError::NoOutlineQuery(self.language()))?;
        Outliner::from_query(self.tree_sitter_language(), source)
    }
}

impl LanguageRegistry {
    /// Compiles the [`Outliner`] for `language`.
    ///
    /// # Errors
    ///
    /// [`SyntaxError::UnknownLanguage`] when no grammar is
    /// registered for `language` (Blood), [`SyntaxError::NoOutlineQuery`]
    /// when the language ships no outline query,
    /// [`SyntaxError::OutlineQuery`] when the shipped query fails
    /// to compile.
    pub fn outliner(&self, language: Language) -> Result<Outliner, SyntaxError> {
        self.get(language)
            .ok_or(SyntaxError::UnknownLanguage(language))?
            .outliner()
    }
}

/// A compiled outline query for one grammar.
///
/// Safe to share between threads for outlining different trees.
pub struct Outliner {
    query: tree_sitter::Query,
}

impl std::fmt::Debug for Outliner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outliner")
            .field("captures", &self.query.capture_names())
            .finish_non_exhaustive()
    }
}

impl Outliner {
    /// Compiles `definition`'s shipped outline query; see
    /// [`LanguageDefinition::outliner`].
    pub fn new(definition: &LanguageDefinition) -> Result<Self, SyntaxError> {
        definition.outliner()
    }

    /// Compiles an arbitrary outline query `source` against
    /// `language`, following the `@range` / `@name.<kind>`
    /// convention in the module docs.
    ///
    /// # Errors
    ///
    /// [`SyntaxError::OutlineQuery`] with tree-sitter's error
    /// row/column/kind if the query is invalid for the grammar, or
    /// when it defines no `@range` capture (a programming error the
    /// caller should see immediately rather than silently getting
    /// no symbols).
    pub fn from_query(language: tree_sitter::Language, source: &str) -> Result<Self, SyntaxError> {
        let query = tree_sitter::Query::new(&language, source).map_err(|error| {
            SyntaxError::OutlineQuery {
                row: error.row,
                column: error.column,
                kind: format!("{:?}", error.kind),
            }
        })?;
        if !query.capture_names().contains(&"range") {
            return Err(SyntaxError::OutlineQuery {
                row: 0,
                column: 0,
                kind: "MissingCapture(@range)".to_owned(),
            });
        }
        Ok(Self { query })
    }

    /// Capture names defined by the query, in capture-index order.
    pub fn capture_names(&self) -> &[&str] {
        self.query.capture_names()
    }

    /// All outline symbols in `tree` (the parse of `source`),
    /// sorted by name position with exact duplicates removed.
    /// Ranges are clamped to `source`; garbage input yields
    /// whatever declarations the (possibly error) tree still
    /// contains, never a panic. Names decode lossily, so invalid
    /// UTF-8 in a name slice cannot panic either.
    pub fn symbols(&self, tree: &SyntaxTree, source: &[u8]) -> Vec<OutlineSymbol> {
        let root = tree.root_node();
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&self.query, root, source);
        let mut symbols: Vec<OutlineSymbol> = Vec::new();
        while let Some(query_match) = matches.next() {
            let mut range: Option<(usize, usize)> = None;
            let mut name: Option<(OutlineKind, usize, usize)> = None;
            for capture in query_match.captures {
                let Some(capture_name) = self
                    .query
                    .capture_names()
                    .get(capture.index as usize)
                    .copied()
                else {
                    continue;
                };
                if capture_name == "range" {
                    range = Some((capture.node.start_byte(), capture.node.end_byte()));
                } else if let Some(suffix) = capture_name.strip_prefix("name.") {
                    if let Some(kind) = OutlineKind::from_capture_suffix(suffix) {
                        name = Some((kind, capture.node.start_byte(), capture.node.end_byte()));
                    }
                }
            }
            let (Some((start_byte, end_byte)), Some((kind, name_start, name_end))) = (range, name)
            else {
                continue;
            };
            let name_start_byte = name_start.min(source.len());
            let name_end_byte = name_end.min(source.len()).max(name_start_byte);
            let name =
                String::from_utf8_lossy(&source[name_start_byte..name_end_byte]).into_owned();
            symbols.push(OutlineSymbol {
                name,
                kind,
                name_start_byte,
                name_end_byte,
                start_byte: start_byte.min(source.len()),
                end_byte: end_byte.min(source.len()),
            });
        }
        symbols.sort_by_key(|s| (s.name_start_byte, s.start_byte, s.end_byte));
        symbols.dedup();
        symbols
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AOC_SOURCE: &str = "package aoc.day01;\n\npublic sealed class Day01 permits Day01A {\n    public record Point(int x, int y) {\n        public Point {\n            if (x < 0) { throw new IllegalArgumentException(); }\n        }\n        public Point add(Point o) { return new Point(x + o.x, y + o.y); }\n    }\n\n    public enum Mode { FAST, SLOW }\n\n    @interface Tag { String value(); }\n\n    interface Solver { int solve(String input); }\n\n    Day01() {}\n\n    public int solve(String input) { return input.length(); }\n}\n\nfinal class Day01A extends Day01 {}\n";

    fn java_symbols(source: &str) -> Vec<OutlineSymbol> {
        let registry = LanguageRegistry::builtin();
        let outliner = registry.outliner(Language::Java).unwrap();
        let mut parser = registry.parser(Language::Java).unwrap();
        let tree = parser.parse_str(source, None).unwrap();
        assert!(
            !tree.has_error(),
            "snippet must parse cleanly:\n{source}\n{}",
            tree.to_sexp()
        );
        outliner.symbols(&tree, source.as_bytes())
    }

    #[test]
    fn shipped_java_query_compiles_and_declares_captures() {
        let registry = LanguageRegistry::builtin();
        let outliner = registry.outliner(Language::Java).unwrap();
        assert!(outliner.capture_names().contains(&"range"));
        for kind in OutlineKind::ALL {
            let expected = format!("name.{}", kind.capture_suffix());
            assert!(
                outliner.capture_names().contains(&expected.as_str()),
                "missing @{expected}"
            );
        }
        assert!(outline_query_for(Language::Java).is_some());
        // Languages without a shipped query say so, distinctly from
        // an unknown language.
        assert_eq!(outline_query_for(Language::Rust), None);
        assert_eq!(
            registry.outliner(Language::Rust).map(|_| ()),
            Err(SyntaxError::NoOutlineQuery(Language::Rust))
        );
        assert_eq!(
            registry.outliner(Language::Blood).map(|_| ()),
            Err(SyntaxError::UnknownLanguage(Language::Blood))
        );
    }

    #[test]
    fn aoc_snippet_outlines_types_methods_and_constructors() {
        let symbols = java_symbols(AOC_SOURCE);
        let got: Vec<(&str, OutlineKind)> =
            symbols.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert_eq!(
            got,
            [
                ("Day01", OutlineKind::Class),
                ("Point", OutlineKind::Record),
                ("Point", OutlineKind::Constructor),
                ("add", OutlineKind::Method),
                ("Mode", OutlineKind::Enum),
                ("Tag", OutlineKind::Annotation),
                ("value", OutlineKind::Method),
                ("Solver", OutlineKind::Interface),
                ("solve", OutlineKind::Method),
                ("Day01", OutlineKind::Constructor),
                ("solve", OutlineKind::Method),
                ("Day01A", OutlineKind::Class),
            ]
        );
        // Name ranges slice back to the name; declaration spans
        // contain their names; symbols are in document order.
        let mut prev: Option<(usize, usize)> = None;
        for symbol in &symbols {
            assert_eq!(
                symbol.name_in(AOC_SOURCE.as_bytes()),
                Some(symbol.name.as_bytes()),
                "{symbol:?}"
            );
            assert!(symbol.start_byte <= symbol.name_start_byte);
            assert!(symbol.name_end_byte <= symbol.end_byte);
            assert!(symbol.end_byte <= AOC_SOURCE.len());
            assert!(symbol.contains_byte(symbol.name_start_byte));
            if let Some(p) = prev {
                assert!((symbol.name_start_byte, symbol.start_byte) > p, "sorted");
            }
            prev = Some((symbol.name_start_byte, symbol.start_byte));
        }
    }

    #[test]
    fn invalid_query_and_missing_range_capture_error() {
        let definition = LanguageRegistry::builtin()
            .get(Language::Java)
            .copied()
            .unwrap();
        let err = Outliner::from_query(definition.tree_sitter_language(), "(no_such_node) @range")
            .unwrap_err();
        assert!(
            matches!(err, SyntaxError::OutlineQuery { row: 0, .. }),
            "{err:?}"
        );
        let err = Outliner::from_query(definition.tree_sitter_language(), "(block) @name.class")
            .unwrap_err();
        assert!(
            matches!(err, SyntaxError::OutlineQuery { .. }),
            "missing @range must error: {err:?}"
        );
    }

    #[test]
    fn symbols_never_panic_on_garbage() {
        let registry = LanguageRegistry::builtin();
        let outliner = registry.outliner(Language::Java).unwrap();
        let mut parser = registry.parser(Language::Java).unwrap();
        for source in [&b""[..], b"\xff\xfe class {", b"class Broken(\n"] {
            let tree = parser.parse(source, None).unwrap();
            let symbols = outliner.symbols(&tree, source);
            for symbol in &symbols {
                assert!(symbol.end_byte <= source.len());
                assert!(symbol.name_end_byte <= symbol.end_byte);
            }
        }
    }

    mod proptest_cases {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn arbitrary_java_soup_keeps_invariants(data in proptest::collection::vec(any::<u8>(), 0..256)) {
                let registry = LanguageRegistry::builtin();
                let outliner = registry.outliner(Language::Java).unwrap();
                let mut parser = registry.parser(Language::Java).unwrap();
                let tree = parser.parse(&data, None).unwrap();
                let symbols = outliner.symbols(&tree, &data);
                let mut prev: Option<(usize, usize)> = None;
                for symbol in &symbols {
                    prop_assert!(symbol.name_start_byte <= symbol.name_end_byte);
                    prop_assert!(symbol.name_end_byte <= symbol.end_byte);
                    prop_assert!(symbol.end_byte <= data.len());
                    if let Some(p) = prev {
                        prop_assert!((symbol.name_start_byte, symbol.start_byte) > p);
                    }
                    prev = Some((symbol.name_start_byte, symbol.start_byte));
                }
            }
        }
    }
}
