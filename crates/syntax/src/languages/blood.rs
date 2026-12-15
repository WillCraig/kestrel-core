//! Blood fallback highlighting (no tree-sitter grammar exists yet).
//!
//! As of 2026-12-15 there is no public Blood grammar: no
//! `tree-sitter-blood` crate, no grammar repository, and the public
//! blood-lang.org pages publish no syntax documentation or code
//! samples yet (see `docs/blood.md`). Inventing a tree-sitter
//! grammar from nothing would bake guesses into a parser, so until
//! the compiler ships, Blood files get this lexer-based fallback
//! (issue #37): a single-pass, byte-oriented scanner producing the
//! same [`HighlightSpan`]/[`Scope`] output as the tree-sitter
//! languages. It never panics on arbitrary bytes and its spans are
//! sorted, disjoint and on char boundaries.
//!
//! What it understands is deliberately conservative and lexical:
//! `//` and `/* */` comments, `"..."` strings with escapes,
//! `'c'` character literals, numeric literals (decimal/hex/binary/
//! octal, fractions, exponents, suffixes), `@attribute` names,
//! operators, identifiers (plain → variable, `Uppercase` → type,
//! `name(` → function call, `.name` → property, the name after
//! `fn`/type keywords → function/type), and a small provisional
//! keyword table ([`KEYWORDS`]/[`CONTROL_KEYWORDS`]) of words common
//! to every systems language Blood could plausibly resemble. Every
//! keyword is provisional pending compiler docs; correcting the
//! guess is a one-table edit here, then delete this module when a
//! real grammar lands (checklist in `docs/blood.md`).

use crate::highlight::{HighlightSpan, Scope};
use crate::parser::LanguageRegistry;
use crate::Language;

/// Provisional Blood keywords (declaration/misc). Public Blood
/// material says the language has "zero `unsafe`", so `unsafe` is
/// deliberately absent. Correct this table when syntax docs land.
const KEYWORDS: &[&[u8]] = &[
    b"fn", b"let", b"mut", b"const", b"var", b"struct", b"enum", b"trait", b"impl", b"pub", b"mod",
    b"use", b"type", b"where", b"async", b"await", b"move", b"ref", b"as", b"static", b"self",
    b"super", b"crate",
];

/// Provisional Blood control-flow keywords.
const CONTROL_KEYWORDS: &[&[u8]] = &[
    b"if",
    b"else",
    b"match",
    b"while",
    b"for",
    b"return",
    b"break",
    b"continue",
    b"in",
];

/// Boolean literals.
const BOOL_KEYWORDS: &[&[u8]] = &[b"true", b"false"];

/// Lowercase builtin type names common to Rust-family languages.
/// Provisional like the keyword tables; capitalized type names are
/// handled by the uppercase rule in `classify`.
const BUILTIN_TYPES: &[&[u8]] = &[
    b"i8", b"i16", b"i32", b"i64", b"i128", b"isize", b"u8", b"u16", b"u32", b"u64", b"u128",
    b"usize", b"f32", b"f64", b"bool", b"str", b"char",
];

/// Keywords after which an identifier names a type
/// (`struct Foo`, `enum Bar`, ...).
const TYPE_INTRODUCERS: &[&[u8]] = &[b"struct", b"enum", b"trait", b"type"];

/// Highlights Blood `source` with the fallback lexer.
///
/// Returns the same sorted, disjoint, coalesced [`HighlightSpan`]s
/// the tree-sitter highlighter produces. `source` may be arbitrary
/// bytes (invalid UTF-8 is skipped byte-wise outside tokens, never
/// panics); spans only ever cover ASCII-delimited tokens, so they
/// always fall on char boundaries of valid UTF-8 input.
///
/// # Example
///
/// ```
/// use kestrel_syntax::languages::blood::highlight;
/// use kestrel_syntax::Scope;
///
/// let spans = highlight(b"fn main() { let x = 42; } // hi\n");
/// assert!(spans.iter().any(|s| s.scope == Scope::Number));
/// assert!(spans.iter().any(|s| s.scope == Scope::Comment));
/// ```
pub fn highlight(source: &[u8]) -> Vec<HighlightSpan> {
    let mut lexer = Lexer {
        source,
        pos: 0,
        spans: Vec::new(),
        prev_word: None,
        prev_was_dot: false,
    };
    lexer.run();
    lexer.spans
}

impl LanguageRegistry {
    /// Highlights `source` for `language` with a non-tree-sitter
    /// fallback highlighter, if one exists.
    ///
    /// Today only Blood has a fallback (see
    /// [`crate::languages::blood`]); every other language — wired
    /// or not — returns `None`, so callers can fall back to no
    /// highlighting or to the tree-sitter [`crate::parser::Parser`]
    /// path respectively.
    pub fn fallback_highlight(
        &self,
        language: Language,
        source: &[u8],
    ) -> Option<Vec<HighlightSpan>> {
        match language {
            Language::Blood => Some(highlight(source)),
            _ => None,
        }
    }
}

/// The previous significant word, for `fn name` / `struct Name`
/// classification. Only the last identifier-sized token is kept.
#[derive(Clone, Copy)]
enum Prev {
    /// `fn` — next identifier is a function definition name.
    Fn,
    /// `struct`/`enum`/`trait`/`type` — next identifier is a type.
    TypeIntro,
    /// Any other identifier/keyword (stored for completeness).
    Other,
}

struct Lexer<'a> {
    source: &'a [u8],
    pos: usize,
    spans: Vec<HighlightSpan>,
    prev_word: Option<Prev>,
    prev_was_dot: bool,
}

impl Lexer<'_> {
    fn run(&mut self) {
        while self.pos < self.source.len() {
            let byte = self.source[self.pos];
            match byte {
                b'/' if self.peek(1) == Some(b'/') => self.line_comment(),
                b'/' if self.peek(1) == Some(b'*') => self.block_comment(),
                b'"' => self.string(),
                b'\'' => self.character(),
                b'0'..=b'9' => self.number(),
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => self.word(),
                b'@' => self.attribute(),
                b'.' if self.peek(1).is_some_and(|b| b.is_ascii_digit()) => {
                    // `.5`-style fraction without an integer part.
                    let start = self.pos;
                    self.pos += 1;
                    self.number_body(false, start);
                    self.spans_mark();
                }
                _ => self.operator_or_skip(),
            }
        }
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.source.get(self.pos + offset).copied()
    }

    /// Emits a span, coalescing with the previous span when adjacent
    /// and same-scope (mirrors the tree-sitter highlighter's output
    /// shape: sorted, disjoint, non-empty).
    fn emit(&mut self, start: usize, end: usize, scope: Scope) {
        if start >= end {
            return;
        }
        if let Some(last) = self.spans.last_mut() {
            if last.scope == scope && last.end_byte == start {
                last.end_byte = end;
                return;
            }
        }
        self.spans.push(HighlightSpan::new(start, end, scope));
    }

    /// Marks the last significant token as "other" (used after
    /// literals, operators and comments so `fn`/`struct` context
    /// does not leak across them).
    fn spans_mark(&mut self) {
        self.prev_word = Some(Prev::Other);
        self.prev_was_dot = false;
    }

    fn line_comment(&mut self) {
        let start = self.pos;
        while self.pos < self.source.len() && self.source[self.pos] != b'\n' {
            self.pos += 1;
        }
        self.emit(start, self.pos, Scope::Comment);
        self.spans_mark();
    }

    fn block_comment(&mut self) {
        let start = self.pos;
        self.pos += 2;
        while self.pos < self.source.len() {
            if self.source[self.pos] == b'*' && self.peek(1) == Some(b'/') {
                self.pos += 2;
                break;
            }
            self.pos += 1;
        }
        self.emit(start, self.pos, Scope::Comment);
        self.spans_mark();
    }

    /// Scans a `"..."` string, splitting escape sequences into
    /// their own spans (the tree-sitter highlighter resolves the
    /// same overlap by shortest-span-wins). An unterminated string
    /// ends at the newline or EOF.
    fn string(&mut self) {
        let start = self.pos;
        self.pos += 1;
        let mut segment = start;
        while self.pos < self.source.len() {
            match self.source[self.pos] {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\n' => break,
                b'\\' => {
                    let escape_start = self.pos;
                    self.pos += 1;
                    // Consume one ASCII byte after the backslash
                    // (a multibyte char stays in the string span,
                    // keeping spans on char boundaries).
                    if self.peek(0).is_some_and(|b| b.is_ascii()) {
                        self.pos += 1;
                    }
                    self.emit(segment, escape_start, Scope::String);
                    self.emit(escape_start, self.pos, Scope::StringEscape);
                    segment = self.pos;
                }
                _ => self.pos += 1,
            }
        }
        self.emit(segment, self.pos, Scope::String);
        self.spans_mark();
    }

    /// Scans a `'c'`/`'\n'` character literal when one is really
    /// there. Anything else starting with `'` (a lifetime-style
    /// `'a`, an apostrophe) is left plain: we require a closing
    /// quote after exactly one character or escape, on the same
    /// token scan, so stray quotes never swallow code.
    fn character(&mut self) {
        let start = self.pos;
        // Candidate exclusive end if a closing quote is present.
        let candidate = if self.peek(1) == Some(b'\\') {
            if self.peek(2) == Some(b'u') && self.peek(3) == Some(b'{') {
                // `\u{...}` shape, best-effort.
                let mut j = start + 4;
                while j < self.source.len() && self.source[j] != b'}' && self.source[j] != b'\n' {
                    j += 1;
                }
                Some(j + 1).filter(|&end| self.source.get(end) == Some(&b'\''))
            } else if self.peek(2).is_some_and(|b| b.is_ascii()) && self.peek(3) == Some(b'\'') {
                // '\x' — quote, backslash, escaped byte, quote.
                Some(start + 4)
            } else {
                None
            }
        } else if self.peek(1).is_some_and(|b| b.is_ascii() && b != b'\'')
            && self.peek(2) == Some(b'\'')
        {
            Some(start + 3)
        } else {
            None
        };
        match candidate {
            Some(end) => {
                self.emit(start, end, Scope::Character);
                self.pos = end;
            }
            // Not a character literal: leave the quote plain.
            None => self.pos = start + 1,
        }
        self.spans_mark();
    }

    fn number(&mut self) {
        let start = self.pos;
        self.number_body(true, start);
        self.spans_mark();
    }

    /// Consumes a numeric literal starting at `pos` (which is at a
    /// digit, or just past a leading `.` when `integer_part` is
    /// false); the emitted span starts at `start`. Handles
    /// `0x`/`0b`/`0o` prefixes, `_` separators, one fraction, an
    /// exponent, and an alphanumeric suffix.
    fn number_body(&mut self, integer_part: bool, start: usize) {
        if integer_part
            && self.source[self.pos] == b'0'
            && matches!(self.peek(1), Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O'))
        {
            let kind = self.peek(1).unwrap().to_ascii_lowercase();
            self.pos += 2;
            while self.pos < self.source.len() {
                let b = self.source[self.pos];
                let valid = match kind {
                    b'x' => b.is_ascii_hexdigit(),
                    b'b' => b == b'0' || b == b'1',
                    _ => (b'0'..=b'7').contains(&b),
                };
                if valid || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        } else {
            while self.pos < self.source.len()
                && (self.source[self.pos].is_ascii_digit() || self.source[self.pos] == b'_')
            {
                self.pos += 1;
            }
            // Fraction: only when a digit follows the dot, so
            // `1.method()` and `1..2` keep their operator dots.
            if self.peek(0) == Some(b'.') && self.peek(1).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
                while self.pos < self.source.len()
                    && (self.source[self.pos].is_ascii_digit() || self.source[self.pos] == b'_')
                {
                    self.pos += 1;
                }
            }
            // Exponent: e/E [+-] digits.
            if matches!(self.peek(0), Some(b'e' | b'E')) {
                let mut j = self.pos + 1;
                if matches!(self.source.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if self.source.get(j).is_some_and(|b| b.is_ascii_digit()) {
                    self.pos = j;
                    while self.pos < self.source.len()
                        && (self.source[self.pos].is_ascii_digit() || self.source[self.pos] == b'_')
                    {
                        self.pos += 1;
                    }
                }
            }
        }
        // Suffix such as `i64`, `f32`, `u8` (immediately adjacent).
        while self.pos < self.source.len()
            && (self.source[self.pos].is_ascii_alphanumeric() || self.source[self.pos] == b'_')
        {
            self.pos += 1;
        }
        self.emit(start, self.pos, Scope::Number);
    }

    fn word(&mut self) {
        let start = self.pos;
        while self.pos < self.source.len()
            && (self.source[self.pos].is_ascii_alphanumeric() || self.source[self.pos] == b'_')
        {
            self.pos += 1;
        }
        let word = &self.source[start..self.pos];
        let followed_by_paren = self.peek(0) == Some(b'(');
        let scope = classify(word, self.prev_word, self.prev_was_dot, followed_by_paren);
        self.emit(start, self.pos, scope);
        self.prev_word = Some(if word == b"fn" {
            Prev::Fn
        } else if TYPE_INTRODUCERS.contains(&word) {
            Prev::TypeIntro
        } else {
            Prev::Other
        });
        self.prev_was_dot = false;
    }

    /// `@name` — the name takes the attribute scope.
    fn attribute(&mut self) {
        self.pos += 1; // consume '@'
        if self
            .peek(0)
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        {
            let start = self.pos;
            while self.pos < self.source.len()
                && (self.source[self.pos].is_ascii_alphanumeric() || self.source[self.pos] == b'_')
            {
                self.pos += 1;
            }
            self.emit(start, self.pos, Scope::Attribute);
        }
        self.spans_mark();
    }

    fn operator_or_skip(&mut self) {
        let start = self.pos;
        let rest = &self.source[start..];
        const OPS3: &[&[u8]] = &[b"<<=", b">>=", b"..=", b"**=", b"//=", b"&&=", b"||="];
        const OPS2: &[&[u8]] = &[
            b"->", b"=>", b"==", b"!=", b"<=", b">=", b"&&", b"||", b"<<", b">>", b"+=", b"-=",
            b"*=", b"/=", b"%=", b"&=", b"|=", b"^=", b"..", b"::", b"?.", b"??", b":=", b"**",
        ];
        let matched = OPS3
            .iter()
            .chain(OPS2.iter())
            .find(|op| rest.starts_with(op));
        if let Some(op) = matched {
            self.pos += op.len();
            self.emit(start, self.pos, Scope::Operator);
        } else if matches!(
            self.source[start],
            b'+' | b'-'
                | b'*'
                | b'/'
                | b'%'
                | b'='
                | b'<'
                | b'>'
                | b'!'
                | b'&'
                | b'|'
                | b'^'
                | b'~'
                | b'?'
                | b':'
                | b'.'
        ) {
            let is_dot = self.source[start] == b'.';
            self.pos += 1;
            self.emit(start, self.pos, Scope::Operator);
            self.prev_was_dot = is_dot;
            self.prev_word = Some(Prev::Other);
            return;
        } else if self.source[start].is_ascii_whitespace() {
            // Whitespace is insignificant: keep prev-word context
            // so `fn\n    main` and `struct\n    Counter` still
            // classify the name that follows.
            self.pos += 1;
            return;
        } else {
            // Punctuation and non-token bytes: plain. (Bytes
            // >= 0x80 step one byte at a time; spans never start
            // or end inside them because tokens are ASCII.)
            self.pos += 1;
        }
        self.prev_was_dot = false;
        self.prev_word = Some(Prev::Other);
    }
}

/// Scope for an identifier-shaped word given its lexical context.
fn classify(word: &[u8], prev: Option<Prev>, after_dot: bool, followed_by_paren: bool) -> Scope {
    if CONTROL_KEYWORDS.contains(&word) {
        return Scope::KeywordControl;
    }
    if KEYWORDS.contains(&word) {
        return Scope::Keyword;
    }
    if BOOL_KEYWORDS.contains(&word) {
        return Scope::Bool;
    }
    if BUILTIN_TYPES.contains(&word) {
        return Scope::TypeBuiltin;
    }
    match prev {
        Some(Prev::Fn) => return Scope::Function,
        Some(Prev::TypeIntro) => return Scope::Type,
        _ => {}
    }
    if followed_by_paren {
        return Scope::FunctionCall;
    }
    if after_dot {
        return Scope::Property;
    }
    if word.first().is_some_and(|b| b.is_ascii_uppercase()) {
        return Scope::Type;
    }
    Scope::Variable
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(source: &[u8]) -> Vec<HighlightSpan> {
        highlight(source)
    }

    fn scope_of(source: &[u8], needle: &[u8]) -> Option<Scope> {
        let at = source
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap_or_else(|| panic!("{needle:?} not in source"));
        spans(source)
            .iter()
            .find(|s| s.contains_byte(at))
            .map(|s| s.scope)
    }

    fn assert_invariants(source: &[u8]) {
        let result = spans(source);
        let mut prev_end = 0;
        for span in &result {
            assert!(span.start_byte >= prev_end, "overlap/unsorted: {result:?}");
            assert!(span.start_byte < span.end_byte, "empty: {span:?}");
            assert!(span.end_byte <= source.len(), "escapes: {span:?}");
            // Spans must sit on char boundaries for valid UTF-8.
            if let Ok(text) = std::str::from_utf8(source) {
                assert!(text.is_char_boundary(span.start_byte));
                assert!(text.is_char_boundary(span.end_byte));
            }
            prev_end = span.end_byte;
        }
    }

    #[test]
    fn highlights_keywords_literals_and_names() {
        let source = b"fn main() { let mut total: i64 = 42; total += 1; } // done\n";
        assert_eq!(scope_of(source, b"fn"), Some(Scope::Keyword));
        assert_eq!(scope_of(source, b"main"), Some(Scope::Function));
        assert_eq!(scope_of(source, b"let"), Some(Scope::Keyword));
        assert_eq!(scope_of(source, b"mut"), Some(Scope::Keyword));
        assert_eq!(scope_of(source, b"42"), Some(Scope::Number));
        assert_eq!(scope_of(source, b"+="), Some(Scope::Operator));
        assert_eq!(scope_of(source, b"done"), Some(Scope::Comment));
        assert_eq!(scope_of(source, b"total"), Some(Scope::Variable));
        assert_invariants(source);
    }

    #[test]
    fn types_calls_properties_and_attributes() {
        let source = b"struct Counter { value: i64 }\nlet c = Counter { value: 0 };\nc.value += compute(1);\nstd.text.push_byte(65);\n@derive(Debug)\n";
        assert_eq!(scope_of(source, b"struct"), Some(Scope::Keyword));
        assert_eq!(scope_of(source, b"Counter"), Some(Scope::Type));
        assert_eq!(scope_of(source, b"compute"), Some(Scope::FunctionCall));
        assert_eq!(scope_of(source, b"push_byte"), Some(Scope::FunctionCall));
        assert_eq!(scope_of(source, b"derive"), Some(Scope::Attribute));
        // `value` after a dot is a property; the field decl is not
        // after a dot, so it stays a variable (lexer limitation).
        let dot_value = source.windows(6).position(|w| w == b".value").unwrap() + 1;
        let spans = spans(source);
        assert_eq!(
            spans
                .iter()
                .find(|s| s.contains_byte(dot_value))
                .map(|s| s.scope),
            Some(Scope::Property)
        );
        assert_invariants(source);
    }

    #[test]
    fn strings_split_escapes_and_chars() {
        let source = b"let s = \"a\\nb\"; let c = 'x'; let t = '\\t';\n";
        let result = spans(source);
        let esc = result
            .iter()
            .find(|s| s.scope == Scope::StringEscape)
            .expect("escape span");
        assert_eq!(esc.text(source), Some(br"\n".as_slice()));
        assert_eq!(scope_of(source, b"'x'"), Some(Scope::Character));
        assert_eq!(scope_of(source, b"'\\t'"), Some(Scope::Character));
        assert_invariants(source);
    }

    #[test]
    fn unterminated_and_garbage_never_panic() {
        for source in [
            &b""[..],
            b"\"unterminated",
            b"/* unterminated comment",
            b"'a",
            b"\xff\xfe\x80 garbage \x00",
            b"fn ((( let = ;;;",
            "let café = \"héllo\"; let π = 3.14;\n".as_bytes(),
        ] {
            assert_invariants(source);
        }
        // A lifetime-shaped quote is not swallowed as a char literal.
        let source = b"fn f<'a>(x: &'a str) {}";
        let result = spans(source);
        assert!(
            !result.iter().any(|s| s.scope == Scope::Character),
            "'a must not become a char literal: {result:?}"
        );
        // The multibyte case: spans stay on char boundaries.
        assert_invariants("let café = \"héllo\";".as_bytes());
    }

    #[test]
    fn numbers_cover_bases_fractions_exponents_suffixes() {
        let source =
            b"let a = 0xFF; let b = 0b1010; let c = 1_000; let d = 1.5e-3f32; let e = 42i64;\n";
        let result = spans(source);
        for needle in [&b"0xFF"[..], b"0b1010", b"1_000", b"1.5e-3f32", b"42i64"] {
            let at = source
                .windows(needle.len())
                .position(|w| w == needle)
                .unwrap();
            assert_eq!(
                result.iter().find(|s| s.contains_byte(at)).map(|s| s.scope),
                Some(Scope::Number),
                "{needle:?}"
            );
        }
        assert_invariants(source);
    }

    #[test]
    fn registry_fallback_only_covers_blood() {
        let registry = LanguageRegistry::builtin();
        assert!(registry
            .fallback_highlight(Language::Blood, b"fn main() {}")
            .is_some());
        assert!(registry
            .fallback_highlight(Language::Rust, b"fn main() {}")
            .is_none());
        assert!(registry
            .fallback_highlight(Language::Swift, b"func main() {}")
            .is_none());
        // Blood deliberately has no tree-sitter definition.
        assert!(!registry.is_registered(Language::Blood));
    }
}
