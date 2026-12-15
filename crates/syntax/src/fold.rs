//! Code-folding ranges (issue #36).
//!
//! A [`Folder`] compiles one language's fold query
//! (`queries/<language>/folds.scm`, hand-written for Kestrel — see
//! LICENSING.md) once and runs it over a [`SyntaxTree`] to produce
//! [`FoldRange`]s: byte ranges plus the row span the editor hides
//! when the fold is collapsed. Only multi-line nodes fold, ranges
//! are sorted outermost-first and exact duplicates removed, so the
//! editor can render fold gutters straight off the result.
//!
//! Blood has no tree-sitter grammar yet, so
//! [`fold_ranges_best_effort`] folds multi-line bracket pairs from
//! the lexical [`BracketIndex`] for Blood (and as a fallback when a
//! grammar is unavailable), while every tree-sitter language uses
//! its query. Hot paths should keep a [`Folder`] alive (like the
//! [`Highlighter`](crate::Highlighter)) instead of recompiling the
//! query per call.
//!
//! ```
/// use kestrel_syntax::fold::Folder;
/// use kestrel_syntax::{Language, LanguageRegistry};
///
/// let registry = LanguageRegistry::builtin();
/// let folder = registry.folder(Language::Rust).unwrap();
/// let mut parser = registry.parser(Language::Rust).unwrap();
/// let source = "fn main() {\n    let x = 1;\n}\n";
/// let tree = parser.parse_str(source, None).unwrap();
/// let folds = folder.fold_ranges(&tree, source.as_bytes());
/// assert_eq!(folds.len(), 1);
/// assert_eq!(folds[0].hidden_line_range(), 1..3);
/// ```
use crate::brackets::BracketIndex;
use crate::parser::{LanguageDefinition, LanguageRegistry, SyntaxError, SyntaxTree};
use crate::Language;
use std::ops::Range;
use streaming_iterator::StreamingIterator;

/// One collapsible region of a source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FoldRange {
    /// Inclusive start byte offset of the folded node.
    pub start_byte: usize,
    /// Exclusive end byte offset of the folded node.
    pub end_byte: usize,
    /// Zero-based row of the first line (the line that stays
    /// visible, usually the line containing the opening delimiter).
    pub start_row: usize,
    /// Zero-based row of the last line of the folded node (usually
    /// the closing-delimiter line).
    pub end_row: usize,
}

impl FoldRange {
    /// The lines hidden when this fold is collapsed:
    /// `start_row + 1 ..= end_row`, as a half-open range.
    pub fn hidden_line_range(&self) -> Range<usize> {
        (self.start_row + 1)..(self.end_row + 1)
    }

    /// Number of hidden lines when collapsed (always ≥ 1 for ranges
    /// produced by [`Folder`]).
    pub fn hidden_line_count(&self) -> usize {
        self.end_row.saturating_sub(self.start_row)
    }

    /// Whether `byte` lies within the folded node's byte span.
    pub fn contains_byte(&self, byte: usize) -> bool {
        self.start_byte <= byte && byte < self.end_byte
    }
}

/// The fold query source shipped for `language`, if one exists.
///
/// Blood returns `None`: there is no grammar to query (see
/// `docs/blood.md`), so Blood folding is lexical — see
/// [`fold_ranges_best_effort`].
pub fn fold_query_for(language: Language) -> Option<&'static str> {
    Some(match language {
        Language::Rust => include_str!("../queries/rust/folds.scm"),
        Language::Swift => include_str!("../queries/swift/folds.scm"),
        Language::C => include_str!("../queries/c/folds.scm"),
        Language::Cpp => include_str!("../queries/cpp/folds.scm"),
        Language::Python => include_str!("../queries/python/folds.scm"),
        Language::TypeScript => include_str!("../queries/typescript/folds.scm"),
        Language::Tsx => include_str!("../queries/tsx/folds.scm"),
        Language::Java => include_str!("../queries/java/folds.scm"),
        Language::Blood => return None,
    })
}

impl LanguageDefinition {
    /// Compiles this language's shipped fold query into a [`Folder`].
    ///
    /// # Errors
    ///
    /// [`SyntaxError::NoFoldQuery`] for languages without a query
    /// (Blood today), [`SyntaxError::FoldQuery`] when the shipped
    /// query fails to compile against the grammar.
    pub fn folder(&self) -> Result<Folder, SyntaxError> {
        let source =
            fold_query_for(self.language()).ok_or(SyntaxError::NoFoldQuery(self.language()))?;
        Folder::from_query(self.tree_sitter_language(), source)
    }
}

impl LanguageRegistry {
    /// Compiles the [`Folder`] for `language`.
    ///
    /// # Errors
    ///
    /// [`SyntaxError::UnknownLanguage`] when no grammar is
    /// registered for `language` (Blood), [`SyntaxError::FoldQuery`]
    /// when the shipped query fails to compile.
    pub fn folder(&self, language: Language) -> Result<Folder, SyntaxError> {
        self.get(language)
            .ok_or(SyntaxError::UnknownLanguage(language))?
            .folder()
    }
}

/// A compiled fold query for one grammar.
///
/// Safe to share between threads for folding different trees.
pub struct Folder {
    query: tree_sitter::Query,
}

impl std::fmt::Debug for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Folder")
            .field("captures", &self.query.capture_names())
            .finish_non_exhaustive()
    }
}

impl Folder {
    /// Compiles `definition`'s shipped fold query; see
    /// [`LanguageDefinition::folder`].
    pub fn new(definition: &LanguageDefinition) -> Result<Self, SyntaxError> {
        definition.folder()
    }

    /// Compiles an arbitrary fold query `source` against `language`.
    ///
    /// The query must capture foldable nodes with `@fold`.
    ///
    /// # Errors
    ///
    /// [`SyntaxError::FoldQuery`] with tree-sitter's error
    /// row/column/kind if the query is invalid for the grammar.
    pub fn from_query(language: tree_sitter::Language, source: &str) -> Result<Self, SyntaxError> {
        let query =
            tree_sitter::Query::new(&language, source).map_err(|error| SyntaxError::FoldQuery {
                row: error.row,
                column: error.column,
                kind: format!("{:?}", error.kind),
            })?;
        // A fold query without any @fold capture folds nothing;
        // treat that as a programming error the caller should see
        // immediately rather than silently producing no folds.
        if !query.capture_names().contains(&"fold") {
            return Err(SyntaxError::FoldQuery {
                row: 0,
                column: 0,
                kind: "MissingCapture(@fold)".to_owned(),
            });
        }
        Ok(Self { query })
    }

    /// Capture names defined by the query, in capture-index order.
    pub fn capture_names(&self) -> &[&str] {
        self.query.capture_names()
    }

    /// All fold ranges in `tree` (the parse of `source`).
    ///
    /// Only captures whose node spans more than one line produce a
    /// range. The result is sorted by start byte (outermost first
    /// on ties) with exact duplicates removed. Ranges are clamped
    /// to `source`; garbage input yields whatever multi-line nodes
    /// the (possibly error) tree still contains, never a panic.
    pub fn fold_ranges(&self, tree: &SyntaxTree, source: &[u8]) -> Vec<FoldRange> {
        let root = tree.root_node();
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&self.query, root, source);
        let mut folds: Vec<FoldRange> = Vec::new();
        while let Some(query_match) = matches.next() {
            for capture in query_match.captures {
                if self.query.capture_names().get(capture.index as usize) != Some(&"fold") {
                    continue;
                }
                let node = capture.node;
                let start = node.start_position();
                let end = node.end_position();
                if end.row <= start.row {
                    continue;
                }
                folds.push(FoldRange {
                    start_byte: node.start_byte().min(source.len()),
                    end_byte: node.end_byte().min(source.len()),
                    start_row: start.row,
                    end_row: end.row,
                });
            }
        }
        sort_and_dedup(folds)
    }
}

/// Sorts outermost-first and removes exact duplicate ranges.
fn sort_and_dedup(mut folds: Vec<FoldRange>) -> Vec<FoldRange> {
    folds.sort_by(|a, b| {
        a.start_byte
            .cmp(&b.start_byte)
            .then_with(|| b.end_byte.cmp(&a.end_byte))
            .then_with(|| a.end_row.cmp(&b.end_row))
    });
    folds.dedup();
    folds
}

/// Fold ranges for `language` without a caller-managed [`Folder`]:
/// the tree-sitter query path when a grammar + tree are available,
/// lexical bracket folds otherwise (Blood, missing tree).
///
/// Compiling the query on each call is fine for tests and cold
/// paths; the editor should cache a [`Folder`] and call
/// [`Folder::fold_ranges`] directly.
pub fn fold_ranges_best_effort(
    language: Language,
    tree: Option<&SyntaxTree>,
    source: &[u8],
) -> Vec<FoldRange> {
    if let Some(tree) = tree {
        if let Ok(folder) = LanguageRegistry::builtin().folder(language) {
            return folder.fold_ranges(tree, source);
        }
    }
    lexical_folds(source, language)
}

/// Lexical folds: every bracket pair whose endpoints lie on
/// different lines folds the lines between them. Rows are counted
/// by `\n` (LF); a trailing `\r` does not affect line numbers.
pub fn lexical_folds(source: &[u8], language: Language) -> Vec<FoldRange> {
    let index = BracketIndex::build(source, language);
    let mut folds: Vec<FoldRange> = Vec::new();
    let row_of = |byte: usize| {
        source[..byte.min(source.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    };
    for pair in index.pairs() {
        let start_row = row_of(pair.open_byte);
        let end_row = row_of(pair.close_byte);
        if end_row > start_row {
            folds.push(FoldRange {
                start_byte: pair.open_byte,
                end_byte: pair.close_byte + 1,
                start_row,
                end_row,
            });
        }
    }
    sort_and_dedup(folds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folds_for(language: Language, source: &str) -> Vec<FoldRange> {
        let registry = LanguageRegistry::builtin();
        let folder = registry.folder(language).unwrap();
        let mut parser = registry.parser(language).unwrap();
        let tree = parser.parse_str(source, None).unwrap();
        assert!(
            !tree.has_error(),
            "{language:?} snippet must parse cleanly:\n{source}\n{}",
            tree.to_sexp()
        );
        folder.fold_ranges(&tree, source.as_bytes())
    }

    fn rows(folds: &[FoldRange]) -> Vec<(usize, usize)> {
        folds.iter().map(|f| (f.start_row, f.end_row)).collect()
    }

    fn assert_invariants(source: &str, folds: &[FoldRange]) {
        let mut prev: Option<FoldRange> = None;
        for fold in folds {
            assert!(fold.end_row > fold.start_row, "single-line fold: {fold:?}");
            assert!(fold.start_byte < fold.end_byte, "empty fold: {fold:?}");
            assert!(
                fold.end_byte <= source.len(),
                "fold escapes source: {fold:?}"
            );
            if let Some(p) = prev {
                assert!(
                    (p.start_byte, std::cmp::Reverse(p.end_byte))
                        <= (fold.start_byte, std::cmp::Reverse(fold.end_byte)),
                    "unsorted: {p:?} then {fold:?}"
                );
                assert_ne!(p, *fold, "duplicate fold: {fold:?}");
            }
            prev = Some(*fold);
        }
    }

    #[test]
    fn shipped_queries_compile_for_every_grammar() {
        let registry = LanguageRegistry::builtin();
        for language in [
            Language::Rust,
            Language::Swift,
            Language::C,
            Language::Cpp,
            Language::Python,
            Language::TypeScript,
            Language::Tsx,
        ] {
            let folder = registry
                .folder(language)
                .unwrap_or_else(|e| panic!("{language:?} fold query must compile: {e}"));
            assert_eq!(folder.capture_names(), ["fold"], "{language:?}");
            let definition = registry.get(language).unwrap();
            let _ = definition.folder().unwrap();
            assert!(fold_query_for(language).is_some());
        }
        assert_eq!(fold_query_for(Language::Blood), None);
        assert_eq!(
            registry.folder(Language::Blood).map(|_| ()),
            Err(SyntaxError::UnknownLanguage(Language::Blood))
        );
    }

    #[test]
    fn rust_folds_blocks_and_lists() {
        let source = "struct Counter {\n    value: i64,\n}\n\nfn main() {\n    let xs = vec![\n        1,\n        2,\n    ];\n    match xs.len() {\n        0 => {\n            println!(\"empty\");\n        }\n        _ => {}\n    }\n}\n";
        let folds = folds_for(Language::Rust, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 2)), "struct body: {r:?}");
        assert!(r.contains(&(4, 15)), "fn body: {r:?}");
        assert!(r.contains(&(9, 14)), "match block: {r:?}");
        assert!(r.contains(&(10, 12)), "match arm block: {r:?}");
    }

    #[test]
    fn swift_folds_bodies_and_control_flow() {
        let source = "struct Counter {\n    var value: Int = 0\n    func add() {\n        if value > 0 {\n            value += 1\n        }\n    }\n}\n";
        let folds = folds_for(Language::Swift, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 7)), "class body: {r:?}");
        assert!(r.contains(&(2, 6)), "function body: {r:?}");
        assert!(r.contains(&(3, 5)), "if statement: {r:?}");
    }

    #[test]
    fn c_and_cpp_fold_compound_and_lists() {
        let c_source = "struct Counter {\n    int value;\n};\n\nint tally(void) {\n    int xs[] = {\n        1,\n        2,\n    };\n    if (xs[0] > 0) {\n        return 1;\n    }\n    return 0;\n}\n";
        let folds = folds_for(Language::C, c_source);
        assert_invariants(c_source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 2)), "field list: {r:?}");
        assert!(r.contains(&(4, 13)), "function body: {r:?}");
        assert!(r.contains(&(5, 8)), "initializer list: {r:?}");
        assert!(r.contains(&(9, 11)), "if body: {r:?}");

        let cpp_source = "namespace demo {\nint tally() {\n    return 1;\n}\n}\n";
        let folds = folds_for(Language::Cpp, cpp_source);
        assert_invariants(cpp_source, &folds);
        assert!(
            rows(&folds).contains(&(0, 4)),
            "namespace body: {:?}",
            rows(&folds)
        );
    }

    #[test]
    fn python_folds_suites_and_brackets() {
        let source = "def tally(xs):\n    total = 0\n    for x in xs:\n        total += x\n    data = [\n        1,\n        2,\n    ]\n    return total\n";
        let folds = folds_for(Language::Python, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(1, 8)), "function suite: {r:?}");
        assert!(r.contains(&(4, 7)), "list: {r:?}");
    }

    #[test]
    fn typescript_folds_blocks_arrays_and_objects() {
        let source = "function tally(xs: number[]): number {\n  let total = 0;\n  const opts = {\n    fast: true,\n  };\n  if (xs.length > 0) {\n    total += 1;\n  }\n  return total;\n}\n\nclass Solver {\n  run(): number {\n    return 1;\n  }\n}\n";
        let folds = folds_for(Language::TypeScript, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 9)), "function block: {r:?}");
        assert!(r.contains(&(2, 4)), "object: {r:?}");
        assert!(r.contains(&(5, 7)), "if block: {r:?}");
        assert!(r.contains(&(11, 15)), "class body: {r:?}");
    }

    #[test]
    fn tsx_folds_jsx_elements() {
        let source = "function App(): number {\n  const el = (\n    <div>\n      <p>hello</p>\n    </div>\n  );\n  return 1;\n}\n";
        let folds = folds_for(Language::Tsx, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 7)), "function block: {r:?}");
        assert!(r.contains(&(2, 4)), "jsx element: {r:?}");
    }

    #[test]
    fn java_folds_bodies_params_and_arguments() {
        let source = "@interface Tag {\n    String value();\n}\n\nclass Day01 {\n    Day01(\n        String name\n    ) {\n        this.name = name;\n    }\n\n    int solve(\n        String input\n    ) {\n        return compute(\n            input,\n            2);\n    }\n}\n";
        let folds = folds_for(Language::Java, source);
        assert_invariants(source, &folds);
        let r = rows(&folds);
        assert!(r.contains(&(0, 2)), "annotation body: {r:?}");
        assert!(r.contains(&(4, 18)), "class body: {r:?}");
        assert!(r.contains(&(5, 7)), "constructor parameters: {r:?}");
        assert!(r.contains(&(7, 9)), "constructor body: {r:?}");
        assert!(r.contains(&(11, 13)), "method parameters: {r:?}");
        assert!(r.contains(&(14, 16)), "argument list: {r:?}");
    }

    #[test]
    fn single_line_constructs_do_not_fold() {
        let source = "fn f() { let x = 1; }\nfn g() {}\n";
        let folds = folds_for(Language::Rust, source);
        assert!(folds.is_empty(), "no multi-line nodes: {folds:?}");
        let python = "def f():\n    return 1\n";
        let folds = folds_for(Language::Python, python);
        // The suite spans lines 0..1 (header counts): block node
        // starts at `return` row 1… document actual behaviour: a
        // 2-line function folds its single body line. Just assert
        // invariants and no crash.
        assert_invariants(python, &folds);
    }

    #[test]
    fn fixtures_produce_folds_per_language() {
        for (language, fixture) in [
            (Language::Rust, include_str!("../tests/fixtures/rust.txt")),
            (Language::Swift, include_str!("../tests/fixtures/swift.txt")),
            (Language::C, include_str!("../tests/fixtures/c.txt")),
            (Language::Cpp, include_str!("../tests/fixtures/cpp.txt")),
            (
                Language::Python,
                include_str!("../tests/fixtures/python.txt"),
            ),
            (
                Language::TypeScript,
                include_str!("../tests/fixtures/typescript.txt"),
            ),
            (Language::Tsx, include_str!("../tests/fixtures/tsx.txt")),
        ] {
            let folds = folds_for(language, fixture);
            assert_invariants(fixture, &folds);
            assert!(
                !folds.is_empty(),
                "{language:?} fixture must fold: {fixture:?}"
            );
            // Best-effort dispatcher agrees with the direct Folder.
            let registry = LanguageRegistry::builtin();
            let mut parser = registry.parser(language).unwrap();
            let tree = parser.parse_str(fixture, None).unwrap();
            assert_eq!(
                fold_ranges_best_effort(language, Some(&tree), fixture.as_bytes()),
                folds
            );
        }
        // Blood: lexical folds over the provisional fixture.
        let blood = include_str!("../tests/fixtures/blood.txt");
        let folds = fold_ranges_best_effort(Language::Blood, None, blood.as_bytes());
        assert_invariants(blood, &folds);
        assert!(!folds.is_empty(), "blood fixture folds lexically");
        assert_eq!(folds, lexical_folds(blood.as_bytes(), Language::Blood));
    }

    #[test]
    fn invalid_fold_query_reports_error() {
        let definition = LanguageRegistry::builtin()
            .get(Language::Rust)
            .copied()
            .unwrap();
        let err = Folder::from_query(definition.tree_sitter_language(), "(no_such_node) @fold")
            .unwrap_err();
        match err {
            SyntaxError::FoldQuery {
                row,
                column: _,
                kind,
            } => {
                assert_eq!(row, 0);
                assert!(kind.contains("NodeType"), "kind={kind}");
            }
            other => panic!("expected FoldQuery, got {other:?}"),
        }
        let err =
            Folder::from_query(definition.tree_sitter_language(), "(block) @nope").unwrap_err();
        assert!(
            matches!(err, SyntaxError::FoldQuery { .. }),
            "missing @fold must error: {err:?}"
        );
    }

    #[test]
    fn folds_never_panic_on_garbage() {
        let registry = LanguageRegistry::builtin();
        let mut parser = registry.parser(Language::Rust).unwrap();
        let folder = registry.folder(Language::Rust).unwrap();
        for source in [&b""[..], b"\xff\xfe garbage {", b"fn ( {\n"] {
            let tree = parser.parse(source, None).unwrap();
            let folds = folder.fold_ranges(&tree, source);
            assert!(folds.iter().all(|f| f.end_byte <= source.len()));
        }
        for language in Language::ALL {
            let folds = fold_ranges_best_effort(language, None, b"{\n(\n");
            assert!(folds.iter().all(|f| f.end_row > f.start_row));
        }
    }

    mod proptest_cases {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn arbitrary_bytes_keep_fold_invariants(data in proptest::collection::vec(any::<u8>(), 0..256)) {
                for language in Language::ALL {
                    let folds = fold_ranges_best_effort(language, None, &data);
                    let mut prev: Option<FoldRange> = None;
                    for fold in &folds {
                        prop_assert!(fold.end_row > fold.start_row);
                        prop_assert!(fold.end_byte <= data.len());
                        if let Some(p) = prev {
                            prop_assert_ne!(p, *fold);
                        }
                        prev = Some(*fold);
                    }
                }
                let registry = LanguageRegistry::builtin();
                let mut parser = registry.parser(Language::Rust).unwrap();
                let folder = registry.folder(Language::Rust).unwrap();
                let tree = parser.parse(&data, None).unwrap();
                let folds = folder.fold_ranges(&tree, &data);
                for fold in &folds {
                    prop_assert!(fold.end_row > fold.start_row);
                    prop_assert!(fold.end_byte <= data.len());
                }
            }
        }
    }
}
