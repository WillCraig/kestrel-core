//! Highlight queries: turning parse trees into styled spans.
//!
//! A [`Highlighter`] runs a tree-sitter highlight query (see
//! `queries/rust/highlights.scm`) over a [`SyntaxTree`] and produces
//! [`HighlightSpan`]s: disjoint byte ranges tagged with a [`Scope`]. The
//! editor only ever asks for the visible viewport ([`Highlighter::highlight`]
//! with a byte range), which keeps highlighting off the full-file path; the
//! query cursor is byte-range limited and every capture is clipped to the
//! requested range.
//!
//! Capture names (`@keyword.control`, `@function.call`, ...) map onto the
//! stable [`Scope`] enum via [`Scope::from_capture_name`]. Unknown capture
//! names are dropped, so grammars may annotate captures the theme does not
//! style yet without breaking highlighting.
//!
//! Overlapping captures resolve deterministically: the shortest (most
//! specific) capture wins a byte, and ties on identical ranges go to the
//! capture defined later in the query. Adjacent spans with the same scope
//! are coalesced, so output is sorted, disjoint, and ready to hand to the
//! renderer or `kestrel-theme`.
//!
//! All entry points are panic-free for arbitrary `source` bytes and byte
//! ranges (ranges are clamped to the source): source text is untrusted
//! input. `source` must be the text `tree` was parsed from (the current
//! version of the document).

use crate::parser::{LanguageDefinition, SyntaxError, SyntaxTree};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use streaming_iterator::StreamingIterator;

/// A stable highlighting scope: the vocabulary capture names map onto and
/// `kestrel-theme` styles.
///
/// Stability contract: variants are append-only. Never rename, remove, or
/// reorder existing variants, and never change what
/// [`Scope::capture_name`] or [`Scope::palette_slot`] returns for one —
/// themes and saved settings may persist those strings. New scopes are
/// added at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Scope {
    /// Unstyled/default text. Never emitted in spans; the scope a theme
    /// falls back to for plain text.
    None = 0,
    /// Comments, including doc comments.
    Comment,
    /// String literals (the quotes and contents).
    String,
    /// Escape sequences inside strings and characters.
    StringEscape,
    /// Integer and floating-point literals.
    Number,
    /// Character literals.
    Character,
    /// Boolean literals (`true` / `false`).
    Bool,
    /// Keywords (`fn`, `let`, `pub`, ...).
    Keyword,
    /// Control-flow keywords (`if`, `match`, `return`, ...).
    KeywordControl,
    /// User-defined types.
    Type,
    /// Built-in types (`i64`, `String`, ...).
    TypeBuiltin,
    /// Function definitions.
    Function,
    /// Function calls.
    FunctionCall,
    /// Plain variables and pattern bindings.
    Variable,
    /// Function parameters (including `self`).
    VariableParameter,
    /// Fields and properties.
    Property,
    /// Constants (const/static items, enum variants).
    Constant,
    /// Macro names.
    Macro,
    /// Attributes (`#[derive]`).
    Attribute,
    /// Lifetimes (`'a`).
    Lifetime,
    /// Modules and namespaces.
    Module,
    /// Operators.
    Operator,
    /// Punctuation. Reserved for grammars that style it; Rust does not.
    Punctuation,
}

impl Scope {
    /// Every scope, in declaration order.
    pub const ALL: &'static [Scope] = &[
        Scope::None,
        Scope::Comment,
        Scope::String,
        Scope::StringEscape,
        Scope::Number,
        Scope::Character,
        Scope::Bool,
        Scope::Keyword,
        Scope::KeywordControl,
        Scope::Type,
        Scope::TypeBuiltin,
        Scope::Function,
        Scope::FunctionCall,
        Scope::Variable,
        Scope::VariableParameter,
        Scope::Property,
        Scope::Constant,
        Scope::Macro,
        Scope::Attribute,
        Scope::Lifetime,
        Scope::Module,
        Scope::Operator,
        Scope::Punctuation,
    ];

    /// Maps a query capture name to a scope.
    ///
    /// Accepts the name with or without its leading `@`. Exact
    /// (possibly dotted) names match first; otherwise the component
    /// before the first `.` decides, so `@keyword.function` maps to
    /// [`Scope::Keyword`] and `@comment.doc` to [`Scope::Comment`].
    /// Unknown names return `None`.
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_syntax::Scope;
    ///
    /// assert_eq!(Scope::from_capture_name("@function.call"), Some(Scope::FunctionCall));
    /// assert_eq!(Scope::from_capture_name("keyword.control"), Some(Scope::KeywordControl));
    /// assert_eq!(Scope::from_capture_name("@nope"), None);
    /// ```
    pub fn from_capture_name(name: &str) -> Option<Self> {
        let name = name.strip_prefix('@').unwrap_or(name);
        match name {
            "comment" => Some(Scope::Comment),
            "string" => Some(Scope::String),
            "string.escape" => Some(Scope::StringEscape),
            "number" => Some(Scope::Number),
            "character" => Some(Scope::Character),
            "constant.builtin" => Some(Scope::Bool),
            "keyword" => Some(Scope::Keyword),
            "keyword.control" => Some(Scope::KeywordControl),
            "type" => Some(Scope::Type),
            "type.builtin" => Some(Scope::TypeBuiltin),
            "function" => Some(Scope::Function),
            "function.call" => Some(Scope::FunctionCall),
            "variable" => Some(Scope::Variable),
            "variable.parameter" => Some(Scope::VariableParameter),
            "property" => Some(Scope::Property),
            "constant" => Some(Scope::Constant),
            "macro" => Some(Scope::Macro),
            "attribute" => Some(Scope::Attribute),
            "lifetime" => Some(Scope::Lifetime),
            "module" => Some(Scope::Module),
            "operator" => Some(Scope::Operator),
            "punctuation" => Some(Scope::Punctuation),
            // Dotted fallback: `keyword.function`, `comment.doc`, ...
            _ => match name.split('.').next() {
                Some("comment") => Some(Scope::Comment),
                Some("string") => Some(Scope::String),
                Some("keyword") => Some(Scope::Keyword),
                Some("type") => Some(Scope::Type),
                Some("function") => Some(Scope::Function),
                Some("variable") => Some(Scope::Variable),
                Some("constant") => Some(Scope::Constant),
                Some("number") => Some(Scope::Number),
                Some("character") => Some(Scope::Character),
                Some("property") => Some(Scope::Property),
                Some("macro") => Some(Scope::Macro),
                Some("attribute") => Some(Scope::Attribute),
                Some("lifetime") => Some(Scope::Lifetime),
                Some("module") => Some(Scope::Module),
                Some("operator") => Some(Scope::Operator),
                Some("punctuation") => Some(Scope::Punctuation),
                _ => None,
            },
        }
    }

    /// The primary capture name for this scope (without `@`).
    ///
    /// [`Scope::from_capture_name`] of the result is always `Some(self)`,
    /// except for [`Scope::None`], which has no capture name and returns
    /// `"none"` for documentation purposes.
    pub fn capture_name(self) -> &'static str {
        match self {
            Scope::None => "none",
            Scope::Comment => "comment",
            Scope::String => "string",
            Scope::StringEscape => "string.escape",
            Scope::Number => "number",
            Scope::Character => "character",
            Scope::Bool => "constant.builtin",
            Scope::Keyword => "keyword",
            Scope::KeywordControl => "keyword.control",
            Scope::Type => "type",
            Scope::TypeBuiltin => "type.builtin",
            Scope::Function => "function",
            Scope::FunctionCall => "function.call",
            Scope::Variable => "variable",
            Scope::VariableParameter => "variable.parameter",
            Scope::Property => "property",
            Scope::Constant => "constant",
            Scope::Macro => "macro",
            Scope::Attribute => "attribute",
            Scope::Lifetime => "lifetime",
            Scope::Module => "module",
            Scope::Operator => "operator",
            Scope::Punctuation => "punctuation",
        }
    }

    /// The `kestrel-theme` palette slot this scope uses today.
    ///
    /// Slot names match `kestrel_theme::KESTREL_NIGHT` (`"pink"`,
    /// `"cyan"`, ...), so a theme can style scopes before it grows a
    /// direct `Scope -> color` table. Stable like [`Scope::capture_name`].
    pub fn palette_slot(self) -> &'static str {
        match self {
            Scope::None | Scope::Variable | Scope::Operator | Scope::Punctuation => "foreground",
            Scope::Comment => "comment",
            Scope::String | Scope::Character => "yellow",
            Scope::StringEscape => "orange",
            Scope::Number | Scope::Bool | Scope::Constant => "purple",
            Scope::Keyword | Scope::KeywordControl | Scope::Macro => "pink",
            Scope::Type | Scope::TypeBuiltin | Scope::Property | Scope::Module => "cyan",
            Scope::Function | Scope::FunctionCall => "green",
            Scope::VariableParameter => "orange",
            Scope::Attribute | Scope::Lifetime => "purple",
        }
    }

    /// Whether this is the plain-text scope ([`Scope::None`]).
    pub fn is_plain(self) -> bool {
        self == Scope::None
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.capture_name())
    }
}

/// One styled byte range of a source text.
///
/// Spans produced by [`Highlighter`] are sorted by `start_byte`, disjoint
/// (`start_byte` of each span is at or after the previous span's
/// `end_byte`), non-empty, and contained in the requested highlight range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HighlightSpan {
    /// Inclusive start byte offset in the source.
    pub start_byte: usize,
    /// Exclusive end byte offset in the source.
    pub end_byte: usize,
    /// Scope styling this range.
    pub scope: Scope,
}

impl HighlightSpan {
    /// Creates a span over `start_byte..end_byte`.
    pub const fn new(start_byte: usize, end_byte: usize, scope: Scope) -> Self {
        Self {
            start_byte,
            end_byte,
            scope,
        }
    }

    /// Length in bytes (`end_byte - start_byte`, saturating).
    pub fn len(&self) -> usize {
        self.end_byte.saturating_sub(self.start_byte)
    }

    /// Whether the span covers no bytes.
    pub fn is_empty(&self) -> bool {
        self.end_byte <= self.start_byte
    }

    /// Whether `byte` falls in `start_byte..end_byte`.
    pub fn contains_byte(&self, byte: usize) -> bool {
        self.start_byte <= byte && byte < self.end_byte
    }

    /// The covered source slice, or `None` if the span falls outside
    /// `source` (possible for hand-built spans).
    pub fn text<'a>(&self, source: &'a [u8]) -> Option<&'a [u8]> {
        source.get(self.start_byte..self.end_byte)
    }
}

/// Compiled highlight query for one grammar.
///
/// Construction compiles the query once; highlighting a viewport is then
/// a bounded tree walk. A `Highlighter` is safe to share between threads
/// for concurrent highlighting of different trees.
pub struct Highlighter {
    query: tree_sitter::Query,
    scopes_by_capture: Vec<Option<Scope>>,
}

impl fmt::Debug for Highlighter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Highlighter")
            .field("captures", &self.query.capture_names())
            .finish_non_exhaustive()
    }
}

impl Highlighter {
    /// Compiles `definition`'s highlight query.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::HighlightQuery`] if the query does not
    /// compile against the definition's grammar.
    pub fn new(definition: &LanguageDefinition) -> Result<Self, SyntaxError> {
        Self::from_query(
            definition.tree_sitter_language(),
            definition.highlight_query(),
        )
    }

    /// Compiles an arbitrary highlight `source` against `language`.
    ///
    /// This is the plug-in point for grammars that load queries at
    /// runtime, and for tests.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::HighlightQuery`] with tree-sitter's error
    /// row/column/kind if the query is invalid for the grammar.
    pub fn from_query(language: tree_sitter::Language, source: &str) -> Result<Self, SyntaxError> {
        let query = tree_sitter::Query::new(&language, source).map_err(|error| {
            SyntaxError::HighlightQuery {
                row: error.row,
                column: error.column,
                kind: format!("{:?}", error.kind),
            }
        })?;
        let scopes_by_capture = query
            .capture_names()
            .iter()
            .map(|name| Scope::from_capture_name(name))
            .collect();
        Ok(Self {
            query,
            scopes_by_capture,
        })
    }

    /// Capture names defined by the query, in capture-index order.
    pub fn capture_names(&self) -> &[&str] {
        self.query.capture_names()
    }

    /// The scope `name` maps to, per [`Scope::from_capture_name`].
    pub fn scope_for_capture_name(&self, name: &str) -> Option<Scope> {
        Scope::from_capture_name(name)
    }

    /// Highlights `source[range]` of `tree` (the tree parse of `source`).
    ///
    /// Only captures intersecting the range are considered, and spans are
    /// clipped to the range, so highlighting a viewport never touches the
    /// rest of the file. `range` is clamped to `source`'s length; empty
    /// or inverted ranges yield no spans. Never panics, including on
    /// invalid UTF-8.
    pub fn highlight(
        &self,
        tree: &SyntaxTree,
        source: &[u8],
        range: Range<usize>,
    ) -> Vec<HighlightSpan> {
        let start = range.start.min(source.len());
        let end = range.end.min(source.len());
        if start >= end {
            return Vec::new();
        }

        let mut cursor = tree_sitter::QueryCursor::new();
        cursor.set_byte_range(start..end);
        let mut raw: Vec<(usize, usize, Scope, u32)> = Vec::new();
        let mut matches = cursor.matches(&self.query, tree.root_node(), source);
        while let Some(query_match) = matches.next() {
            for capture in query_match.captures {
                let Some(scope) = self
                    .scopes_by_capture
                    .get(capture.index as usize)
                    .copied()
                    .flatten()
                else {
                    continue;
                };
                let capture_start = capture.node.start_byte().max(start);
                let capture_end = capture.node.end_byte().min(end);
                if capture_start < capture_end {
                    raw.push((capture_start, capture_end, scope, capture.index));
                }
            }
        }
        if raw.is_empty() {
            return Vec::new();
        }
        resolve_overlaps(raw, start, end)
    }

    /// Highlights the whole of `source`; see [`Highlighter::highlight`].
    pub fn highlight_all(&self, tree: &SyntaxTree, source: &[u8]) -> Vec<HighlightSpan> {
        self.highlight(tree, source, 0..source.len())
    }
}

/// Resolves overlapping `(start, end, scope, capture_index)` captures
/// into sorted, disjoint, coalesced spans clipped to
/// `range_start..range_end`.
///
/// Sweep-line over capture endpoints sorted once into a single
/// events vector (ends before starts at each position). This
/// replaced two `HashMap<pos, Vec<…>>` indexes plus a separate
/// boundaries vector: on the 50-line viewport path the maps and
/// their per-position allocations cost more than the sort.
fn resolve_overlaps(
    raw: Vec<(usize, usize, Scope, u32)>,
    range_start: usize,
    range_end: usize,
) -> Vec<HighlightSpan> {
    // (position, kind, length, index, scope); kind 0 = end, 1 = start,
    // so sorting by (position, kind) applies ends before starts.
    type Event = (usize, u8, usize, Reverse<u32>, Scope);
    let mut events: Vec<Event> = Vec::with_capacity(raw.len() * 2);
    for (span_start, span_end, scope, capture_index) in raw {
        let key = (span_end - span_start, Reverse(capture_index));
        events.push((span_start, 1, key.0, key.1, scope));
        events.push((span_end, 0, key.0, key.1, scope));
    }
    events.sort_unstable_by_key(|event| (event.0, event.1));

    // Winner key: (length, Reverse(capture_index)) ascending. Scope rides
    // along in the value; counts handle identical overlapping captures.
    let mut active: BTreeMap<(usize, Reverse<u32>), (Scope, usize)> = BTreeMap::new();
    let mut spans: Vec<HighlightSpan> = Vec::new();
    fn emit_segment(
        spans: &mut Vec<HighlightSpan>,
        active: &BTreeMap<(usize, Reverse<u32>), (Scope, usize)>,
        start: usize,
        end: usize,
    ) {
        let Some((scope, _)) = active.values().next() else {
            return;
        };
        let scope = *scope;
        if let Some(last) = spans.last_mut() {
            if last.scope == scope && last.end_byte == start {
                last.end_byte = end;
                return;
            }
        }
        spans.push(HighlightSpan::new(start, end, scope));
    }

    let mut segment_start = range_start;
    let mut index = 0;
    while index < events.len() {
        let pos = events[index].0;
        if pos > segment_start {
            emit_segment(&mut spans, &active, segment_start, pos);
            segment_start = pos;
        }
        // End events first, then start events at this position.
        while index < events.len() && events[index].0 == pos {
            let (_, kind, length, capture, scope) = events[index];
            let key = (length, capture);
            if kind == 0 {
                if let Some((_, count)) = active.get_mut(&key) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        active.remove(&key);
                    }
                }
            } else {
                let entry = active.entry(key).or_insert((scope, 0));
                entry.1 += 1;
            }
            index += 1;
        }
    }
    if segment_start < range_end {
        emit_segment(&mut spans, &active, segment_start, range_end);
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageRegistry;
    use crate::Language;

    /// Rust fixture exercising every capture family in highlights.scm.
    pub(crate) const RUST_FIXTURE: &str = "// greeting\n\
        #[derive(Debug)]\n\
        pub struct Counter {\n\
        \x20   value: i64,\n\
        }\n\
        const LIMIT: i64 = 42;\n\
        fn add(counter: &mut Counter, delta: i64) -> i64 {\n\
        \x20   counter.value += delta;\n\
        \x20   let label = format!(\"value={}\", 7);\n\
        \x20   if counter.value > LIMIT {\n\
        \x20       return counter.value;\n\
        \x20   }\n\
        \x20   true\n\
        }\n";

    fn rust_highlighter() -> Highlighter {
        LanguageRegistry::builtin()
            .highlighter(Language::Rust)
            .unwrap()
    }

    fn parse(source: &str) -> (crate::parser::Parser, SyntaxTree) {
        let mut parser = LanguageRegistry::builtin().parser(Language::Rust).unwrap();
        let tree = parser.parse_str(source, None).unwrap();
        (parser, tree)
    }

    fn scope_at(source: &str, spans: &[HighlightSpan], needle: &str) -> Option<Scope> {
        let at = source.find(needle)?;
        spans
            .iter()
            .find(|span| span.contains_byte(at))
            .map(|span| span.scope)
    }

    fn assert_invariants(source_len: usize, range: Range<usize>, spans: &[HighlightSpan]) {
        let start = range.start.min(source_len);
        let end = range.end.min(source_len);
        let mut previous_end = start;
        for span in spans {
            assert!(
                span.start_byte >= previous_end,
                "spans overlap or are unsorted: {spans:?}"
            );
            assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
            assert!(
                span.start_byte >= start && span.end_byte <= end,
                "span escapes range: {span:?} not in {start}..{end}"
            );
            assert!(
                !span.scope.is_plain(),
                "plain spans must not be emitted: {span:?}"
            );
            previous_end = span.end_byte;
        }
    }

    #[test]
    fn every_rust_capture_maps_to_a_scope() {
        let highlighter = rust_highlighter();
        assert!(!highlighter.capture_names().is_empty());
        for name in highlighter.capture_names() {
            assert!(
                Scope::from_capture_name(name).is_some(),
                "capture @{name} has no scope"
            );
        }
    }

    #[test]
    fn scope_mapping_table_is_stable() {
        // (scope, primary capture name, palette slot) — pinning this
        // table is the stability contract for themes.
        let table: &[(Scope, &str, &str)] = &[
            (Scope::None, "none", "foreground"),
            (Scope::Comment, "comment", "comment"),
            (Scope::String, "string", "yellow"),
            (Scope::StringEscape, "string.escape", "orange"),
            (Scope::Number, "number", "purple"),
            (Scope::Character, "character", "yellow"),
            (Scope::Bool, "constant.builtin", "purple"),
            (Scope::Keyword, "keyword", "pink"),
            (Scope::KeywordControl, "keyword.control", "pink"),
            (Scope::Type, "type", "cyan"),
            (Scope::TypeBuiltin, "type.builtin", "cyan"),
            (Scope::Function, "function", "green"),
            (Scope::FunctionCall, "function.call", "green"),
            (Scope::Variable, "variable", "foreground"),
            (Scope::VariableParameter, "variable.parameter", "orange"),
            (Scope::Property, "property", "cyan"),
            (Scope::Constant, "constant", "purple"),
            (Scope::Macro, "macro", "pink"),
            (Scope::Attribute, "attribute", "purple"),
            (Scope::Lifetime, "lifetime", "purple"),
            (Scope::Module, "module", "cyan"),
            (Scope::Operator, "operator", "foreground"),
            (Scope::Punctuation, "punctuation", "foreground"),
        ];
        assert_eq!(Scope::ALL.len(), table.len());
        for (scope, capture_name, slot) in table {
            assert_eq!(scope.capture_name(), *capture_name, "{scope:?}");
            assert_eq!(scope.palette_slot(), *slot, "{scope:?}");
            assert_eq!(scope.to_string(), *capture_name, "{scope:?}");
            if !scope.is_plain() {
                assert_eq!(Scope::from_capture_name(capture_name), Some(*scope));
                assert_eq!(
                    Scope::from_capture_name(&format!("@{capture_name}")),
                    Some(*scope)
                );
            }
        }
        // Dotted fallbacks and unknowns.
        assert_eq!(
            Scope::from_capture_name("keyword.function"),
            Some(Scope::Keyword)
        );
        assert_eq!(
            Scope::from_capture_name("@comment.doc"),
            Some(Scope::Comment)
        );
        assert_eq!(
            Scope::from_capture_name("string.special"),
            Some(Scope::String)
        );
        assert_eq!(Scope::from_capture_name("bogus"), None);
        assert_eq!(Scope::from_capture_name(""), None);
    }

    #[test]
    fn highlights_rust_fixture() {
        let (_parser, tree) = parse(RUST_FIXTURE);
        assert!(!tree.has_error(), "fixture must parse cleanly");
        let spans = rust_highlighter().highlight_all(&tree, RUST_FIXTURE.as_bytes());
        assert_invariants(RUST_FIXTURE.len(), 0..RUST_FIXTURE.len(), &spans);
        let at = |needle: &str| scope_at(RUST_FIXTURE, &spans, needle);
        assert_eq!(at("// greeting"), Some(Scope::Comment));
        assert_eq!(at("derive"), Some(Scope::Attribute));
        assert_eq!(at("pub"), Some(Scope::Keyword));
        assert_eq!(at("struct"), Some(Scope::Keyword));
        assert_eq!(at("Counter"), Some(Scope::Type));
        assert_eq!(at("value: i64"), Some(Scope::Property));
        assert_eq!(at("i64"), Some(Scope::TypeBuiltin));
        assert_eq!(at("const"), Some(Scope::Keyword));
        assert_eq!(at("LIMIT"), Some(Scope::Constant));
        assert_eq!(at("42"), Some(Scope::Number));
        assert_eq!(at("fn add"), Some(Scope::Keyword));
        assert_eq!(at("add("), Some(Scope::Function));
        assert_eq!(at("counter: &mut"), Some(Scope::VariableParameter));
        assert_eq!(at("delta: i64"), Some(Scope::VariableParameter));
        assert_eq!(at("counter.value +="), Some(Scope::Variable));
        assert_eq!(at("value +="), Some(Scope::Property));
        assert_eq!(at("+="), Some(Scope::Operator));
        assert_eq!(at("let label"), Some(Scope::Keyword));
        assert_eq!(at("format!"), Some(Scope::Macro));
        assert_eq!(at("\"value={}\""), Some(Scope::String));
        assert_eq!(at("7);"), Some(Scope::Number));
        assert_eq!(at("if counter"), Some(Scope::KeywordControl));
        assert_eq!(at("return counter"), Some(Scope::KeywordControl));
        assert_eq!(at("true"), Some(Scope::Bool));
        assert_eq!(at("HashMap"), None, "no HashMap in fixture");
    }

    /// Full-span snapshot for [`RUST_FIXTURE`]. Every offset below was
    /// hand-checked against the fixture text; if a grammar or query
    /// change alters highlighting intentionally, update this table and
    /// say why in the PR.
    #[test]
    fn highlight_snapshot_rust_fixture() {
        use Scope::*;
        let span = HighlightSpan::new;
        let expected = vec![
            span(0, 11, Comment),              // // greeting
            span(14, 20, Attribute),           // derive
            span(21, 26, Variable),            // Debug (attribute argument)
            span(29, 32, Keyword),             // pub
            span(33, 39, Keyword),             // struct
            span(40, 47, Type),                // Counter
            span(54, 59, Property),            // value (field declaration)
            span(61, 64, TypeBuiltin),         // i64
            span(68, 73, Keyword),             // const
            span(74, 79, Constant),            // LIMIT (definition)
            span(81, 84, TypeBuiltin),         // i64
            span(85, 86, Operator),            // =
            span(87, 89, Number),              // 42
            span(91, 93, Keyword),             // fn
            span(94, 97, Function),            // add
            span(98, 105, VariableParameter),  // counter
            span(107, 108, Operator),          // &
            span(108, 111, Keyword),           // mut
            span(112, 119, Type),              // Counter
            span(121, 126, VariableParameter), // delta
            span(128, 131, TypeBuiltin),       // i64
            span(133, 135, Operator),          // ->
            span(136, 139, TypeBuiltin),       // i64
            span(146, 153, Variable),          // counter
            span(154, 159, Property),          // value (field access)
            span(160, 162, Operator),          // +=
            span(163, 168, Variable),          // delta
            span(174, 177, Keyword),           // let
            span(178, 183, Variable),          // label
            span(184, 185, Operator),          // =
            span(186, 192, Macro),             // format
            span(192, 193, Operator),          // !
            span(194, 204, String),            // "value={}"
            span(206, 207, Number),            // 7
            span(214, 216, KeywordControl),    // if
            span(217, 224, Variable),          // counter
            span(225, 230, Property),          // value
            span(231, 232, Operator),          // >
            span(233, 238, Variable),          // LIMIT (use)
            span(249, 255, KeywordControl),    // return
            span(256, 263, Variable),          // counter
            span(264, 269, Property),          // value
            span(281, 285, Bool),              // true
        ];
        let (_parser, tree) = parse(RUST_FIXTURE);
        let spans = rust_highlighter().highlight_all(&tree, RUST_FIXTURE.as_bytes());
        assert_eq!(spans, expected);
    }

    #[test]
    fn lifetimes_macros_and_calls_highlight() {
        let source = "fn longest<'a>(x: &'a str) -> &'a str { x }\nfn main() { let v = vec![1, 2]; let _ = compute(3); }";
        let (_parser, tree) = parse(source);
        assert!(!tree.has_error());
        let spans = rust_highlighter().highlight_all(&tree, source.as_bytes());
        assert_eq!(scope_at(source, &spans, "'a"), Some(Scope::Lifetime));
        assert_eq!(scope_at(source, &spans, "vec!"), Some(Scope::Macro));
        assert_eq!(
            scope_at(source, &spans, "compute("),
            Some(Scope::FunctionCall)
        );
        assert_eq!(scope_at(source, &spans, "longest"), Some(Scope::Function));
    }

    #[test]
    fn escape_sequences_win_inside_strings() {
        let source = r#"let s = "a\nb"; let c = '\t';"#;
        let (_parser, tree) = parse(source);
        let spans = rust_highlighter().highlight_all(&tree, source.as_bytes());
        let backslash = source.find(r"\n").unwrap();
        let escape = spans.iter().find(|s| s.contains_byte(backslash)).unwrap();
        assert_eq!(escape.scope, Scope::StringEscape);
        assert_eq!(escape.text(source.as_bytes()), Some(br"\n".as_slice()));
        let quote = spans.iter().find(|s| s.contains_byte(0)).unwrap();
        assert_eq!(quote.scope, Scope::Keyword, "let at 0");
        let string_start = source.find('"').unwrap();
        let string_span = spans
            .iter()
            .find(|s| s.contains_byte(string_start))
            .unwrap();
        assert_eq!(string_span.scope, Scope::String);
    }

    // The inverted range below is the point of that assertion.
    #[allow(clippy::reversed_empty_ranges)]
    #[test]
    fn viewport_range_clips_and_excludes_outside_spans() {
        let highlighter = rust_highlighter();
        let (_parser, tree) = parse(RUST_FIXTURE);
        // First line only.
        let first_line_end = RUST_FIXTURE.find('\n').unwrap() + 1;
        let spans = highlighter.highlight(&tree, RUST_FIXTURE.as_bytes(), 0..first_line_end);
        assert_eq!(
            spans,
            vec![HighlightSpan::new(0, first_line_end - 1, Scope::Comment)]
        );
        // A range starting mid-token clips spans to the range.
        let limit_at = RUST_FIXTURE.find("LIMIT").unwrap();
        let spans = highlighter.highlight(
            &tree,
            RUST_FIXTURE.as_bytes(),
            (limit_at + 2)..(limit_at + 4),
        );
        assert_eq!(
            spans,
            vec![HighlightSpan::new(
                limit_at + 2,
                limit_at + 4,
                Scope::Constant
            )]
        );
        // Range beyond EOF clamps to the full file.
        let full = highlighter.highlight_all(&tree, RUST_FIXTURE.as_bytes());
        assert_eq!(
            highlighter.highlight(&tree, RUST_FIXTURE.as_bytes(), 0..usize::MAX),
            full
        );
        // Empty and inverted ranges are empty, never a panic.
        assert!(highlighter
            .highlight(&tree, RUST_FIXTURE.as_bytes(), 5..5)
            .is_empty());
        assert!(highlighter
            .highlight(&tree, RUST_FIXTURE.as_bytes(), 10..2)
            .is_empty());
        assert_invariants(RUST_FIXTURE.len(), 0..RUST_FIXTURE.len(), &full);
    }

    #[test]
    fn unknown_captures_are_dropped() {
        let definition = LanguageRegistry::builtin()
            .get(Language::Rust)
            .copied()
            .unwrap();
        let highlighter = Highlighter::from_query(
            definition.tree_sitter_language(),
            "(line_comment) @bogus.name",
        )
        .unwrap();
        let source = "// hello\n";
        let (_parser, tree) = parse(source);
        assert!(highlighter
            .highlight_all(&tree, source.as_bytes())
            .is_empty());
    }

    #[test]
    fn invalid_query_reports_position_and_kind() {
        let definition = LanguageRegistry::builtin()
            .get(Language::Rust)
            .copied()
            .unwrap();
        let error = Highlighter::from_query(
            definition.tree_sitter_language(),
            "(no_such_node_kind) @comment",
        )
        .unwrap_err();
        match error {
            SyntaxError::HighlightQuery { row, column, kind } => {
                assert_eq!(row, 0);
                assert!(kind.contains("NodeType"), "kind={kind}");
                let _ = column;
            }
            other => panic!("expected HighlightQuery, got {other:?}"),
        }
    }

    #[test]
    fn highlight_never_panics_on_garbage() {
        let highlighter = rust_highlighter();
        let mut parser = LanguageRegistry::builtin().parser(Language::Rust).unwrap();
        for source in [&b""[..], b"\xff\x00garbage\x80", b"fn ("] {
            let tree = parser.parse(source, None).unwrap();
            let spans = highlighter.highlight_all(&tree, source);
            assert_invariants(source.len(), 0..source.len(), &spans);
            let clipped = highlighter.highlight(&tree, source, 1..usize::MAX);
            assert_invariants(source.len(), 1..usize::MAX, &clipped);
        }
    }

    mod proptest_cases {
        use super::*;
        use tear_pbt::prelude::*;

        fn soup() -> Gen<Vec<u8>> {
            gens::vec(
                gens::constant_from(vec![
                    b'f', b'n', b'l', b'e', b't', b' ', b'(', b')', b'{', b'}', b';', b'"', b'0',
                    b'1', b'\n', b'x', b'=', b'/', b'#', b'[', b']',
                ]),
                0..200,
            )
        }

        #[test]
        fn arbitrary_bytes_keep_span_invariants() {
            property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
                let registry = LanguageRegistry::builtin();
                let mut parser = registry.parser(Language::Rust).unwrap();
                let highlighter = registry.highlighter(Language::Rust).unwrap();
                let tree = parser.parse(&data, None).unwrap();
                let spans = highlighter.highlight_all(&tree, &data);
                assert_invariants(data.len(), 0..data.len(), &spans);
            })
            .runs(96)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn arbitrary_subranges_stay_clipped() {
            property(
                gens::tuple((
                    soup(),
                    gens::usize_range(0..=219),
                    gens::usize_range(0..=219),
                )),
                |_cx, (source, start, end): (Vec<u8>, usize, usize)| {
                    // ASCII soup is valid UTF-8; parse it as Rust-ish text.
                    let registry = LanguageRegistry::builtin();
                    let mut parser = registry.parser(Language::Rust).unwrap();
                    let highlighter = registry.highlighter(Language::Rust).unwrap();
                    let tree = parser.parse(&source, None).unwrap();
                    let spans = highlighter.highlight(&tree, &source, start..end);
                    assert_invariants(source.len(), start..end, &spans);
                },
            )
            .runs(96)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn ascii_soup_keeps_span_invariants() {
            property(soup(), |_cx, data: Vec<u8>| {
                let source = String::from_utf8(data).unwrap();
                let registry = LanguageRegistry::builtin();
                let mut parser = registry.parser(Language::Rust).unwrap();
                let highlighter = registry.highlighter(Language::Rust).unwrap();
                let tree = parser.parse_str(&source, None).unwrap();
                let spans = highlighter.highlight_all(&tree, source.as_bytes());
                assert_invariants(source.len(), 0..source.len(), &spans);
            })
            .runs(96)
            .failure_dir("none")
            .check();
        }
    }
}
