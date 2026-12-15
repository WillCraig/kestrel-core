//! Incremental tree-sitter parsing and the language registry.
//!
//! A [`LanguageDefinition`] bundles everything one grammar plugs into the
//! engine: its [`Language`], how to obtain its tree-sitter language, and its
//! highlight query source. [`LanguageRegistry`] collects definitions (one
//! module per language lives under [`crate::languages`]) and hands out
//! [`Parser`]s and highlighters.
//!
//! Parsing is incremental: keep the previous [`SyntaxTree`], tell it about
//! an edit with [`SyntaxTree::edit_for_replacement`], then re-parse the new
//! source passing the old tree. tree-sitter only redoes the work around the
//! edit, which is what keeps a keystroke-to-rehighlight cycle inside the
//! frame budget (see ARCHITECTURE.md, "Incremental reparse after one edit").
//!
//! `Parser` wraps a tree-sitter parser, which is neither `Sync` nor meant to
//! be shared between threads. Create one parser per thread (or per editor
//! view) and keep it alive across parses; [`SyntaxTree`]s are owned values
//! that can be moved to a background thread for highlighting.

use crate::highlight::Highlighter;
use crate::Language;
use std::fmt;
use std::ops::Range;
use std::path::Path;

/// Loads a grammar's tree-sitter language.
pub type TreeSitterLanguageFn = fn() -> tree_sitter::Language;

/// Everything the engine needs to parse and highlight one language.
///
/// Definitions are plain values built from function pointers and string
/// literals, so a per-language module can hand out a `const`-friendly
/// definition (see `crate::languages::rust::definition`).
#[derive(Debug, Clone, Copy)]
pub struct LanguageDefinition {
    language: Language,
    tree_sitter_language: TreeSitterLanguageFn,
    highlight_query: &'static str,
}

/// Two definitions are equal when they serve the same language with the same
/// highlight query. The loader function pointer is deliberately not compared:
/// function-pointer addresses are not guaranteed unique across codegen units.
impl PartialEq for LanguageDefinition {
    fn eq(&self, other: &Self) -> bool {
        self.language == other.language && self.highlight_query == other.highlight_query
    }
}

impl Eq for LanguageDefinition {}

impl LanguageDefinition {
    /// Creates a definition from a language, a loader for its tree-sitter
    /// language, and its highlight query source.
    pub const fn new(
        language: Language,
        tree_sitter_language: TreeSitterLanguageFn,
        highlight_query: &'static str,
    ) -> Self {
        Self {
            language,
            tree_sitter_language,
            highlight_query,
        }
    }

    /// The [`Language`] this definition serves.
    pub fn language(&self) -> Language {
        self.language
    }

    /// Display name (`"Rust"`, `"Swift"`, ...). See [`Language::name`].
    pub fn name(&self) -> &'static str {
        self.language.name()
    }

    /// The tree-sitter language for this definition.
    pub fn tree_sitter_language(&self) -> tree_sitter::Language {
        (self.tree_sitter_language)()
    }

    /// Highlight query source (the contents of `queries/<lang>/highlights.scm`).
    pub fn highlight_query(&self) -> &'static str {
        self.highlight_query
    }

    /// Compiles this definition's highlight query into a [`Highlighter`].
    pub fn highlighter(&self) -> Result<Highlighter, SyntaxError> {
        Highlighter::from_query(self.tree_sitter_language(), self.highlight_query)
    }

    /// Creates a [`Parser`] bound to this definition's grammar.
    pub fn parser(&self) -> Result<Parser, SyntaxError> {
        Parser::new(*self)
    }
}

/// A collection of [`LanguageDefinition`]s other grammars plug into.
///
/// Register a definition per language with [`LanguageRegistry::register`];
/// registering the same language twice replaces the previous definition.
/// [`LanguageRegistry::builtin`] returns the registry shipped with
/// kestrel-core (see [`crate::languages`]).
#[derive(Debug, Clone, Default)]
pub struct LanguageRegistry {
    definitions: Vec<LanguageDefinition>,
}

impl LanguageRegistry {
    /// An empty registry (no grammars).
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_syntax::{Language, LanguageRegistry};
    ///
    /// let registry = LanguageRegistry::new();
    /// assert!(registry.get(Language::Rust).is_none());
    /// assert_eq!(registry.definition_for_path("main.rs"), None);
    /// ```
    pub fn new() -> Self {
        Self {
            definitions: Vec::new(),
        }
    }

    /// The registry shipped with kestrel-core: every grammar that has
    /// landed (Blood plugs in the same way when its compiler ships).
    pub fn builtin() -> Self {
        let mut registry = Self::new();
        for definition in crate::languages::builtin_definitions() {
            registry.register(definition);
        }
        registry
    }

    /// Adds (or replaces) the definition for `definition.language()`.
    pub fn register(&mut self, definition: LanguageDefinition) {
        if let Some(existing) = self
            .definitions
            .iter_mut()
            .find(|d| d.language() == definition.language())
        {
            *existing = definition;
        } else {
            self.definitions.push(definition);
        }
    }

    /// The definition for `language`, if one is registered.
    pub fn get(&self, language: Language) -> Option<&LanguageDefinition> {
        self.definitions.iter().find(|d| d.language() == language)
    }

    /// All registered definitions, in registration order.
    pub fn definitions(&self) -> &[LanguageDefinition] {
        &self.definitions
    }

    /// Whether a definition for `language` is registered.
    pub fn is_registered(&self, language: Language) -> bool {
        self.get(language).is_some()
    }

    /// Number of registered definitions.
    pub fn len(&self) -> usize {
        self.definitions.len()
    }

    /// Whether no definitions are registered.
    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    /// The definition for the language detected from `path`'s extension,
    /// if that language has a grammar registered.
    pub fn definition_for_path(&self, path: impl AsRef<Path>) -> Option<&LanguageDefinition> {
        Language::from_path(path.as_ref()).and_then(|language| self.get(language))
    }

    /// Creates a [`Parser`] for `language`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::UnknownLanguage`] when no definition is
    /// registered for `language`.
    pub fn parser(&self, language: Language) -> Result<Parser, SyntaxError> {
        self.get(language)
            .ok_or(SyntaxError::UnknownLanguage(language))?
            .parser()
    }

    /// Compiles the [`Highlighter`] for `language`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::UnknownLanguage`] when no definition is
    /// registered for `language`.
    pub fn highlighter(&self, language: Language) -> Result<Highlighter, SyntaxError> {
        self.get(language)
            .ok_or(SyntaxError::UnknownLanguage(language))?
            .highlighter()
    }
}

/// Errors from parsing, query compilation and registry lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxError {
    /// No grammar is registered for this language.
    UnknownLanguage(Language),
    /// The grammar's tree-sitter language could not be loaded (usually a
    /// grammar/core version mismatch). The payload is a human-readable
    /// description.
    Language(String),
    /// A highlight query failed to compile against its grammar.
    HighlightQuery {
        /// Zero-based query row containing the error.
        row: usize,
        /// Zero-based query column containing the error.
        column: usize,
        /// tree-sitter's error kind (`NodeType`, `Field`, `Capture`, ...).
        kind: String,
    },
    /// tree-sitter refused to produce a tree (no language set, or the
    /// parse was cancelled). With a successfully constructed [`Parser`]
    /// this does not happen for ordinary input.
    ParseFailed,
    /// A fold query failed to compile against its grammar (issue #36).
    FoldQuery {
        /// Zero-based query row containing the error.
        row: usize,
        /// Zero-based query column containing the error.
        column: usize,
        /// tree-sitter's error kind (`NodeType`, `Field`, `Capture`, ...).
        kind: String,
    },
    /// No fold query is registered for this language (Blood today:
    /// folding falls back to lexical bracket pairs, see
    /// `crate::fold::fold_ranges_best_effort`).
    NoFoldQuery(Language),
    /// An outline query failed to compile against its grammar
    /// (issue #194).
    OutlineQuery {
        /// Zero-based query row containing the error.
        row: usize,
        /// Zero-based query column containing the error.
        column: usize,
        /// tree-sitter's error kind (`NodeType`, `Field`, `Capture`, ...).
        kind: String,
    },
    /// No outline query is registered for this language (every
    /// language but Java today; see `crate::outline`).
    NoOutlineQuery(Language),
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyntaxError::UnknownLanguage(language) => {
                write!(f, "no grammar registered for {}", language.name())
            }
            SyntaxError::Language(message) => {
                write!(f, "could not load tree-sitter language: {message}")
            }
            SyntaxError::HighlightQuery { row, column, kind } => {
                write!(f, "highlight query error ({kind}) at {row}:{column}")
            }
            SyntaxError::ParseFailed => write!(f, "tree-sitter produced no tree"),
            SyntaxError::FoldQuery { row, column, kind } => {
                write!(f, "fold query error ({kind}) at {row}:{column}")
            }
            SyntaxError::NoFoldQuery(language) => {
                write!(f, "no fold query for {}", language.name())
            }
            SyntaxError::OutlineQuery { row, column, kind } => {
                write!(f, "outline query error ({kind}) at {row}:{column}")
            }
            SyntaxError::NoOutlineQuery(language) => {
                write!(f, "no outline query for {}", language.name())
            }
        }
    }
}

impl std::error::Error for SyntaxError {}

/// A tree-sitter parser bound to one grammar.
///
/// Reuse a single `Parser` across parses of the same document: incremental
/// parsing needs the previous tree, and constructing a parser is cheap but
/// not free. A `Parser` is not `Sync`; background highlighting works on
/// [`SyntaxTree`] snapshots instead (see the module docs).
pub struct Parser {
    inner: tree_sitter::Parser,
    definition: LanguageDefinition,
}

impl Parser {
    /// Creates a parser for `definition`'s grammar.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::Language`] if the grammar cannot be loaded.
    pub fn new(definition: LanguageDefinition) -> Result<Self, SyntaxError> {
        let mut inner = tree_sitter::Parser::new();
        inner
            .set_language(&definition.tree_sitter_language())
            .map_err(|error| SyntaxError::Language(format!("{error:?}")))?;
        Ok(Self { inner, definition })
    }

    /// The definition this parser was created from.
    pub fn definition(&self) -> LanguageDefinition {
        self.definition
    }

    /// The language this parser parses.
    pub fn language(&self) -> Language {
        self.definition.language()
    }

    /// Parses `source`, reusing `old_tree` for an incremental reparse when
    /// given. A `None` old tree means a full parse.
    ///
    /// If `old_tree` contains `ERROR` (or `MISSING`) nodes, it is not
    /// reused: tree-sitter resumes error recovery from the old tree's
    /// parse stack, which can produce a different tree from a fresh
    /// parse of the same text (issue #128). Falling back to a full parse
    /// in that case keeps the invariant that an incremental reparse
    /// always produces exactly the tree a fresh parse produces, at the
    /// cost of a full parse only while the document is in a broken
    /// state. Error-free old trees are always reused.
    ///
    /// `source` may be arbitrary bytes, including invalid UTF-8: untrusted
    /// file contents must never panic the engine. Syntactically invalid
    /// input still yields a tree (with `ERROR` nodes); inspect it with
    /// [`SyntaxTree::has_error`].
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_syntax::{Language, LanguageRegistry};
    ///
    /// let registry = LanguageRegistry::builtin();
    /// let mut parser = registry.parser(Language::Rust).unwrap();
    /// let tree = parser.parse(b"fn main() {}", None).unwrap();
    /// assert_eq!(tree.root_node().kind(), "source_file");
    /// assert!(!tree.has_error());
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::ParseFailed`] if tree-sitter produces no tree.
    pub fn parse(
        &mut self,
        source: &[u8],
        old_tree: Option<&SyntaxTree>,
    ) -> Result<SyntaxTree, SyntaxError> {
        let reusable = reusable_tree(old_tree);
        let tree = self
            .inner
            .parse(source, reusable.map(|tree| tree.tree_sitter_tree()))
            .ok_or(SyntaxError::ParseFailed)?;
        Ok(SyntaxTree { inner: tree })
    }

    /// Like [`Parser::parse`], but polls `should_continue` from
    /// tree-sitter's parse-progress callback and abandons the parse
    /// (returning [`SyntaxError::ParseFailed`]) as soon as it returns
    /// `false`. Background reparses pass a cancellation-token check
    /// (and optional deadline) here so superseded work stops instead
    /// of running to completion (see `crate::incremental`).
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::ParseFailed`] if tree-sitter produces no
    /// tree, including when `should_continue` stops the parse.
    pub fn parse_cancellable(
        &mut self,
        source: &[u8],
        old_tree: Option<&SyntaxTree>,
        should_continue: &mut dyn FnMut() -> bool,
    ) -> Result<SyntaxTree, SyntaxError> {
        let reusable = reusable_tree(old_tree);
        let mut input_callback = |byte_offset: usize, _position: tree_sitter::Point| -> &[u8] {
            source.get(byte_offset..).unwrap_or(&[])
        };
        // tree-sitter 0.25's progress callback returns true to *stop*
        // the parse, so invert `should_continue` here to keep this
        // API's meaning natural.
        let mut progress = |_state: &tree_sitter::ParseState| !should_continue();
        let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
        let tree = self
            .inner
            .parse_with_options(
                &mut input_callback,
                reusable.map(|tree| tree.tree_sitter_tree()),
                Some(options),
            )
            .ok_or(SyntaxError::ParseFailed)?;
        Ok(SyntaxTree { inner: tree })
    }

    /// Parses UTF-8 `source`; see [`Parser::parse`].
    pub fn parse_str(
        &mut self,
        source: &str,
        old_tree: Option<&SyntaxTree>,
    ) -> Result<SyntaxTree, SyntaxError> {
        self.parse(source.as_bytes(), old_tree)
    }
}

/// The old tree to reuse for an incremental parse, if any. Issue
/// #128: an old tree with `ERROR` (or `MISSING`) nodes must not be
/// reused — tree-sitter would resume its error-recovery stack from
/// that tree and can then produce a different tree than a fresh parse
/// of the same text (same S-expression and highlighting are part of
/// the contract callers rely on). A full parse is slower, but only
/// broken documents pay it, and only until an edit makes the document
/// parse cleanly again. Error-free trees are always reused.
fn reusable_tree(old_tree: Option<&SyntaxTree>) -> Option<&SyntaxTree> {
    old_tree.filter(|tree| !tree.has_error())
}

/// An owned parse tree.
///
/// Keep the tree from the previous version of a document around, tell it
/// about your edit with [`SyntaxTree::edit_for_replacement`], and pass it
/// back to [`Parser::parse`] so tree-sitter can reuse unchanged subtrees.
///
/// Cloning is cheap (tree-sitter reference-counts the underlying tree),
/// which lets callers fork an edited tree for a background reparse while
/// keeping the committed tree for display.
#[derive(Clone)]
pub struct SyntaxTree {
    inner: tree_sitter::Tree,
}

impl fmt::Debug for SyntaxTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntaxTree")
            .field("len_bytes", &self.len_bytes())
            .field("has_error", &self.has_error())
            .finish_non_exhaustive()
    }
}

impl SyntaxTree {
    /// The root node of the tree.
    pub fn root_node(&self) -> tree_sitter::Node<'_> {
        self.inner.root_node()
    }

    /// The underlying tree-sitter tree, for callers that need raw
    /// tree-sitter APIs (cursors, node fields) not surfaced here.
    pub fn tree_sitter_tree(&self) -> &tree_sitter::Tree {
        &self.inner
    }

    /// S-expression rendering of the tree; handy for tests and debugging.
    pub fn to_sexp(&self) -> String {
        self.root_node().to_sexp()
    }

    /// Whether the tree contains any `ERROR` nodes.
    pub fn has_error(&self) -> bool {
        self.root_node().has_error()
    }

    /// Byte length of the parsed source (the root node's end byte).
    pub fn len_bytes(&self) -> usize {
        self.root_node().end_byte()
    }

    /// Tells this tree that `old_source[range]` was replaced by `inserted`,
    /// in preparation for an incremental reparse of the new source.
    ///
    /// `old_source` is the text this tree was parsed from and `inserted` is
    /// the replacement text alone (not the whole new document), so the new
    /// source is `old_source[..range.start] + inserted + old_source[range.end..]`.
    /// Ranges past the end of `old_source` are clamped; an inverted range
    /// is treated as empty at its clamped start. This never panics.
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_syntax::{Language, LanguageRegistry};
    ///
    /// let registry = LanguageRegistry::builtin();
    /// let mut parser = registry.parser(Language::Rust).unwrap();
    /// let mut tree = parser.parse_str("fn main() { let x = 1; }", None).unwrap();
    /// tree.edit_for_replacement(b"fn main() { let x = 1; }", 19..20, b"2");
    /// let reparsed = parser
    ///     .parse_str("fn main() { let x = 2; }", Some(&tree))
    ///     .unwrap();
    /// assert!(!reparsed.has_error());
    /// ```
    pub fn edit_for_replacement(
        &mut self,
        old_source: &[u8],
        range: Range<usize>,
        inserted: &[u8],
    ) {
        let start_byte = range.start.min(old_source.len());
        let old_end_byte = range.end.min(old_source.len()).max(start_byte);
        let start_position = point_at(old_source, start_byte);
        // Pure insertions (the per-keystroke case) have
        // `old_end_byte == start_byte`: reuse the point instead of
        // rescanning the whole prefix a second time.
        let old_end_position = if old_end_byte == start_byte {
            start_position
        } else {
            point_at(old_source, old_end_byte)
        };
        let new_end_position = advance_point(start_position, inserted);
        self.inner.edit(&tree_sitter::InputEdit {
            start_byte,
            old_end_byte,
            new_end_byte: start_byte + inserted.len(),
            start_position,
            old_end_position,
            new_end_position,
        });
    }

    /// Applies a raw tree-sitter [`tree_sitter::InputEdit`]. Prefer
    /// [`SyntaxTree::edit_for_replacement`] unless you already track edits
    /// in tree-sitter terms.
    pub fn edit(&mut self, edit: &tree_sitter::InputEdit) {
        self.inner.edit(edit);
    }

    /// Byte ranges of `other` (the newer tree) whose nodes differ from
    /// this tree (the older tree), as reported by tree-sitter's changed
    /// ranges. Ranges are in `other`'s source coordinates, sorted and
    /// disjoint. This is the invalidation set for caches keyed by byte
    /// range (highlight spans): anything outside these ranges rendered
    /// identically in both trees.
    ///
    /// The edit(s) that produced `other` must have been applied to this
    /// tree with [`SyntaxTree::edit`] or
    /// [`SyntaxTree::edit_for_replacement`] before `other` was parsed
    /// from it (the usual incremental flow).
    pub fn changed_ranges(&self, other: &SyntaxTree) -> Vec<Range<usize>> {
        self.inner
            .changed_ranges(other.tree_sitter_tree())
            .map(|range| range.start_byte..range.end_byte)
            .collect()
    }
}

/// Zero-based (row, byte-column) point at `byte` in `source`.
pub(crate) fn point_at(source: &[u8], byte: usize) -> tree_sitter::Point {
    let prefix = &source[..byte.min(source.len())];
    let row = prefix.iter().filter(|&&b| b == b'\n').count();
    let column = match prefix.iter().rposition(|&b| b == b'\n') {
        Some(newline) => prefix.len() - newline - 1,
        None => prefix.len(),
    };
    tree_sitter::Point::new(row, column)
}

/// Advances `start` by the span of `inserted` (rows count `\n` bytes,
/// columns are byte counts).
pub(crate) fn advance_point(start: tree_sitter::Point, inserted: &[u8]) -> tree_sitter::Point {
    let newlines = inserted.iter().filter(|&&b| b == b'\n').count();
    if newlines == 0 {
        tree_sitter::Point::new(start.row, start.column + inserted.len())
    } else {
        let last_newline = inserted.iter().rposition(|&b| b == b'\n').unwrap_or(0);
        tree_sitter::Point::new(start.row + newlines, inserted.len() - last_newline - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::HighlightSpan;

    fn rust_parser() -> Parser {
        LanguageRegistry::builtin().parser(Language::Rust).unwrap()
    }

    #[test]
    fn builtin_registry_has_ready_languages() {
        let registry = LanguageRegistry::builtin();
        assert!(registry.is_registered(Language::Rust));
        assert!(registry.is_registered(Language::Swift));
        assert!(registry.is_registered(Language::C));
        assert!(registry.is_registered(Language::Cpp));
        assert!(registry.is_registered(Language::Python));
        assert!(registry.is_registered(Language::TypeScript));
        assert!(registry.is_registered(Language::Tsx));
        assert!(registry.is_registered(Language::Java));
        assert!(!registry.is_registered(Language::Blood));
        assert_eq!(registry.len(), 8);
        let definition = registry.get(Language::Rust).unwrap();
        assert_eq!(definition.language(), Language::Rust);
        assert_eq!(definition.name(), "Rust");
        assert_eq!(
            registry
                .definition_for_path("src/main.rs")
                .map(|d| d.language()),
            Some(Language::Rust)
        );
        assert_eq!(
            registry
                .definition_for_path("main.swift")
                .map(|d| d.language()),
            Some(Language::Swift)
        );
        assert_eq!(
            registry
                .definition_for_path("app.tsx")
                .map(|d| d.language()),
            Some(Language::Tsx)
        );
        assert_eq!(
            registry
                .definition_for_path("src/main/java/aoc/day01/Day01.java")
                .map(|d| d.language()),
            Some(Language::Java)
        );
        assert_eq!(
            registry.parser(Language::Blood).map(|_| ()),
            Err(SyntaxError::UnknownLanguage(Language::Blood))
        );
    }

    #[test]
    fn empty_registry_and_reregistration_replaces() {
        let mut registry = LanguageRegistry::new();
        assert!(registry.is_empty());
        let definition = LanguageRegistry::builtin()
            .get(Language::Rust)
            .copied()
            .unwrap();
        registry.register(definition);
        registry.register(definition);
        assert_eq!(registry.len(), 1, "re-registering replaces, not duplicates");
    }

    #[test]
    fn parses_rust_source_file() {
        let mut parser = rust_parser();
        let tree = parser.parse_str("fn main() { let x = 1; }", None).unwrap();
        assert_eq!(tree.root_node().kind(), "source_file");
        assert!(!tree.has_error());
        assert_eq!(tree.len_bytes(), "fn main() { let x = 1; }".len());
    }

    #[test]
    fn parses_arbitrary_bytes_without_panicking() {
        let mut parser = rust_parser();
        for source in [
            &b""[..],
            b"\x00\xff\xfe not utf-8 \x80\x81",
            b"fn broken( {",
            b"{{{{",
        ] {
            let tree = parser.parse(source, None).unwrap();
            assert_eq!(tree.len_bytes(), source.len());
        }
        assert!(parser.parse(b"\xff", None).unwrap().has_error());
    }

    #[test]
    fn incremental_reparse_matches_fresh_parse() {
        let mut parser = rust_parser();
        let cases: &[(&str, Range<usize>, &str)] = &[
            // single-byte replacement inside a line
            ("fn main() { let x = 1; }", 19..20, "2"),
            // insertion at the start
            ("let x = 1;", 0..0, "// note\n"),
            // insertion at EOF
            ("fn f() {}", 9..9, "\nfn g() {}"),
            // multi-line replacement where the inserted text has newlines
            ("fn f() {\n    let a = 1;\n}", 17..18, "42;\n    let b = 2"),
            // deletion of a whole line (replaced by nothing)
            ("fn a() {}\nfn b() {}\n", 10..20, ""),
            // replacement spanning lines with no trailing newline
            ("let x = foo(\n    1,\n);", 4..21, "y = bar(2)"),
        ];
        for (old_source, range, inserted) in cases {
            let mut tree = parser.parse_str(old_source, None).unwrap();
            tree.edit_for_replacement(old_source.as_bytes(), range.clone(), inserted.as_bytes());
            let new_source = format!(
                "{}{}{}",
                &old_source[..range.start],
                inserted,
                &old_source[range.end..]
            );
            let incremental = parser.parse_str(&new_source, Some(&tree)).unwrap();
            let fresh = parser.parse_str(&new_source, None).unwrap();
            assert_eq!(
                incremental.to_sexp(),
                fresh.to_sexp(),
                "old={old_source:?} range={range:?} inserted={inserted:?}"
            );
            assert_eq!(incremental.has_error(), fresh.has_error());
            // Highlighting the incrementally built tree must agree too.
            let highlighter = LanguageRegistry::builtin()
                .highlighter(Language::Rust)
                .unwrap();
            assert_eq!(
                highlighter.highlight_all(&incremental, new_source.as_bytes()),
                highlighter.highlight_all(&fresh, new_source.as_bytes()),
                "highlight mismatch for {new_source:?}"
            );
        }
    }

    /// Regression tests for issue #128: edits applied to a tree that
    /// already contains `ERROR` nodes used to produce a different tree
    /// than a fresh parse (tree-sitter resumed the old error-recovery
    /// stack and kept stale structure spanning the edit). The first
    /// case is the minimized proptest failure from the issue: the
    /// incremental tree kept nested `index_expression`s where a fresh
    /// parse produces a flat `ERROR` of literals. The fallback in
    /// [`Parser::parse`] must make every case match a fresh parse.
    #[test]
    fn incremental_reparse_after_error_matches_fresh_parse() {
        let mut parser = rust_parser();
        let highlighter = LanguageRegistry::builtin()
            .highlighter(Language::Rust)
            .unwrap();
        let cases: &[(&str, Range<usize>, &str)] = &[
            // Issue #128 minimized case: "(" replaced by '"' after an
            // unterminated string/index expression.
            ("\"\"[0[\"f]] (", 10..11, "\""),
            // Insertion just past the end of the ERROR node (after
            // trailing whitespace), still at the end of the old tree.
            ("\"\"[0[\"f]]( ", 11..11, "\""),
            // Edit inside the call wrapping the error, past the small
            // inner ERROR node but before the MISSING node.
            ("\"\"[0[\"f]]()", 10..10, "\""),
            // Same family with an identifier base expression.
            ("a[0[\"f]] (", 9..10, "\""),
            // Edit that *fixes* the old error: the result must still be
            // the fresh-parse tree (now error-free).
            ("fn f() { let s = \"abc; }", 17..17, "\""),
        ];
        for (old_source, range, inserted) in cases {
            let mut tree = parser.parse_str(old_source, None).unwrap();
            assert!(
                tree.has_error(),
                "fixture must start broken: {old_source:?}"
            );
            tree.edit_for_replacement(old_source.as_bytes(), range.clone(), inserted.as_bytes());
            let new_source = format!(
                "{}{}{}",
                &old_source[..range.start],
                inserted,
                &old_source[range.end..]
            );
            let incremental = parser.parse_str(&new_source, Some(&tree)).unwrap();
            let fresh = parser.parse_str(&new_source, None).unwrap();
            assert_eq!(
                incremental.to_sexp(),
                fresh.to_sexp(),
                "old={old_source:?} range={range:?} inserted={inserted:?} new={new_source:?}"
            );
            assert_eq!(incremental.has_error(), fresh.has_error());
            assert_eq!(
                highlighter.highlight_all(&incremental, new_source.as_bytes()),
                highlighter.highlight_all(&fresh, new_source.as_bytes()),
                "highlight mismatch for {new_source:?}"
            );
        }
    }

    #[test]
    fn parse_cancellable_matches_plain_parse_and_honours_stop() {
        let mut parser = rust_parser();
        // Error-recovery input exercised through the progress-callback
        // path; parse_cancellable must produce the plain-parse tree.
        let source = ")f#[]le xf1}(t= =1l)";
        let mut always = || true;
        let cancellable = parser
            .parse_cancellable(source.as_bytes(), None, &mut always)
            .unwrap();
        let plain = parser.parse_str(source, None).unwrap();
        assert_eq!(cancellable.to_sexp(), plain.to_sexp());

        // A should_continue that refuses immediately stops a large
        // parse instead of returning a tree.
        let big = "fn f() { let x = compute(1, 2); }\n".repeat(20_000);
        let mut never = || false;
        let stopped = parser.parse_cancellable(big.as_bytes(), None, &mut never);
        assert_eq!(stopped.map(|_| ()), Err(SyntaxError::ParseFailed));
    }

    // The inverted range below is the point of that assertion.
    #[allow(clippy::reversed_empty_ranges)]
    #[test]
    fn edit_for_replacement_clamps_out_of_range_ranges() {
        let mut parser = rust_parser();
        let source = "fn f() {}";
        let mut tree = parser.parse_str(source, None).unwrap();
        // Entirely past EOF and inverted: must not panic.
        tree.edit_for_replacement(source.as_bytes(), 999..3, b"x");
        tree.edit_for_replacement(source.as_bytes(), 5..999, b"");
        let _ = tree.len_bytes();
        let _span = HighlightSpan {
            start_byte: 0,
            end_byte: 0,
            scope: crate::highlight::Scope::None,
        };
    }

    /// Deterministic expected S-expressions for the fixture in
    /// `crate::highlight::tests`, cross-checked here via a fresh parse.
    #[test]
    fn point_helpers_count_rows_and_columns() {
        let source = b"ab\ncde\n";
        assert_eq!(point_at(source, 0), tree_sitter::Point::new(0, 0));
        assert_eq!(point_at(source, 2), tree_sitter::Point::new(0, 2));
        assert_eq!(point_at(source, 3), tree_sitter::Point::new(1, 0));
        assert_eq!(point_at(source, 7), tree_sitter::Point::new(2, 0));
        assert_eq!(point_at(source, 999), tree_sitter::Point::new(2, 0));
        assert_eq!(
            advance_point(tree_sitter::Point::new(1, 2), b"xy"),
            tree_sitter::Point::new(1, 4)
        );
        assert_eq!(
            advance_point(tree_sitter::Point::new(1, 2), b"xy\nz"),
            tree_sitter::Point::new(2, 1)
        );
        assert_eq!(
            advance_point(tree_sitter::Point::new(1, 2), b"\n"),
            tree_sitter::Point::new(2, 0)
        );
    }

    mod proptest_cases {
        use super::*;
        use proptest::prelude::*;
        use std::time::{Duration, Instant};

        /// Hard per-parse deadline for generated inputs (issue #809):
        /// some ~200-byte bracket/quote soups make a plain tree-sitter
        /// parse run for minutes while allocating gigabytes (seed
        /// reproduced Dec 15). The parse-progress callback is polled
        /// throughout such an explosion, so a deadline aborts the
        /// parse promptly and the case fails fast (then shrinks)
        /// instead of wedging CI. Ordinary parses of these inputs
        /// take milliseconds, so 5s is a wide margin, not a target.
        const PARSE_DEADLINE: Duration = Duration::from_secs(5);

        /// Shrinking guard (issue #809): cap shrink wall-clock so a
        /// failing pathological case cannot re-wedge the run.
        fn bounded_config(cases: u32) -> ProptestConfig {
            let mut config = ProptestConfig::with_cases(cases);
            config.max_shrink_time = 10_000;
            config.max_shrink_iters = 512;
            config
        }

        fn parse_bounded(
            parser: &mut Parser,
            source: &str,
            old_tree: Option<&SyntaxTree>,
        ) -> Result<SyntaxTree, SyntaxError> {
            let deadline = Instant::now() + PARSE_DEADLINE;
            let mut should_continue = || Instant::now() < deadline;
            parser.parse_cancellable(source.as_bytes(), old_tree, &mut should_continue)
        }

        fn soup() -> impl Strategy<Value = Vec<u8>> {
            // Bounded at 0..32 bytes per soup (was 0..120; issue #809):
            // old/new texts are now at most ~93 bytes, which keeps
            // ordinary cases fast and the shrink space small. The
            // deadline above is the hard guard.
            prop::collection::vec(
                prop::sample::select(vec![
                    b'f', b'n', b'l', b'e', b't', b' ', b'(', b')', b'{', b'}', b';', b'"', b'0',
                    b'1', b'\n', b'x', b'=', b'/', b'#', b'[', b']',
                ]),
                0..32,
            )
        }

        proptest! {
            #![proptest_config(bounded_config(64))]

            /// The core incremental invariant: editing the old tree and
            /// re-parsing the new source must produce exactly the tree a
            /// fresh parse of the new source produces — same S-expression,
            /// same error-ness, same highlighting.
            #[test]
            fn incremental_reparse_matches_fresh_for_random_edits(
                prefix in soup(),
                removed in soup(),
                suffix in soup(),
                inserted in soup(),
            ) {
                // ASCII soup is always valid UTF-8, so byte ranges are
                // also char ranges.
                let old_source = String::from_utf8(
                    [prefix.as_slice(), removed.as_slice(), suffix.as_slice()].concat(),
                )
                .unwrap();
                let inserted = String::from_utf8(inserted).unwrap();
                let range = prefix.len()..prefix.len() + removed.len();
                let new_source = format!(
                    "{}{}{}",
                    &old_source[..range.start],
                    inserted,
                    &old_source[range.end..]
                );

                let registry = LanguageRegistry::builtin();
                let mut parser = registry.parser(Language::Rust).unwrap();
                let highlighter = registry.highlighter(Language::Rust).unwrap();
                let old_parse = parse_bounded(&mut parser, &old_source, None);
                prop_assert!(
                    old_parse.is_ok(),
                    "old-source parse exceeded {PARSE_DEADLINE:?} deadline \
                     (issue #809 pathological parse?): old={old_source:?}"
                );
                let mut tree = old_parse.unwrap();
                tree.edit_for_replacement(old_source.as_bytes(), range, inserted.as_bytes());
                let incremental_parse = parse_bounded(&mut parser, &new_source, Some(&tree));
                prop_assert!(
                    incremental_parse.is_ok(),
                    "incremental parse exceeded {PARSE_DEADLINE:?} deadline \
                     (issue #809 pathological parse?): new={new_source:?}"
                );
                let incremental = incremental_parse.unwrap();
                let fresh_parse = parse_bounded(&mut parser, &new_source, None);
                prop_assert!(
                    fresh_parse.is_ok(),
                    "fresh parse exceeded {PARSE_DEADLINE:?} deadline \
                     (issue #809 pathological parse?): new={new_source:?}"
                );
                let fresh = fresh_parse.unwrap();
                prop_assert_eq!(incremental.to_sexp(), fresh.to_sexp());
                prop_assert_eq!(incremental.has_error(), fresh.has_error());
                prop_assert_eq!(
                    highlighter.highlight_all(&incremental, new_source.as_bytes()),
                    highlighter.highlight_all(&fresh, new_source.as_bytes())
                );
            }
        }
    }
}
