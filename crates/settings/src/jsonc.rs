//! A small, dependency-free JSONC parser that keeps source spans.
//!
//! JSONC here is JSON plus `//` line comments, `/* … */` block comments and
//! trailing commas — the dialect editors use for settings files. It is a
//! hand-written recursive-descent parser over the input characters; unlike a
//! strip-comments-then-`serde_json` pipeline it retains the exact byte range
//! and line/column of every value and object key, which is what lets
//! [`crate::layers`] point at the precise character that is wrong in a
//! settings file. A leading UTF-8 BOM is accepted and skipped.
//!
//! Grammar notes (all deviations from strict JSON are deliberate):
//!
//! * comments may appear anywhere whitespace may;
//! * one trailing comma is allowed before `]` or `}` — `[1,,2]` is an error;
//! * duplicate object keys are an error, reported at the second key with a
//!   pointer back to the first;
//! * nesting deeper than [`MAX_DEPTH`] is an error, so hostile input cannot
//!   overflow the stack;
//! * numbers follow the JSON grammar (`01`, `1.`, `.5`, `+1` are rejected).
//!
//! # Examples
//!
//! ```
//! use kestrel_settings::jsonc::{parse, JsoncValue};
//!
//! let parsed = parse("{\n  // user prefs\n  \"tab_width\": 2,\n}").unwrap();
//! match &parsed.value {
//!     JsoncValue::Object(members) => {
//!         let (key, value) = &members[0];
//!         assert_eq!(key.value, "tab_width");
//!         assert_eq!(parsed.span.start_line, 1);
//!         assert_eq!(value.span.start_line, 3);
//!     }
//!     other => panic!("expected object, got {other:?}"),
//! }
//! ```

use std::fmt;

/// Maximum nesting depth accepted by the parser.
pub const MAX_DEPTH: usize = 128;

/// A source range in the parsed text.
///
/// Offsets are byte offsets into the original `&str` (so
/// `&text[span.start_offset..span.end_offset]` is the covered source).
/// Lines and columns are 1-based; columns count Unicode scalar values,
/// not bytes or UTF-16 code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    /// Byte offset of the first covered byte.
    pub start_offset: usize,
    /// Byte offset one past the last covered byte.
    pub end_offset: usize,
    /// 1-based line of the first covered character.
    pub start_line: u32,
    /// 1-based column (in chars) of the first covered character.
    pub start_col: u32,
    /// 1-based line of the character just past the span.
    pub end_line: u32,
    /// 1-based column (in chars) just past the span.
    pub end_col: u32,
}

impl Span {
    /// The zero span used for values with no source (e.g. coded defaults).
    pub const UNKNOWN: Span = Span {
        start_offset: 0,
        end_offset: 0,
        start_line: 0,
        start_col: 0,
        end_line: 0,
        end_col: 0,
    };

    /// Whether this span came from actual source text.
    pub fn is_known(&self) -> bool {
        self.start_line != 0
    }

    /// Human-readable `line:col` of the start, or `?` when unknown.
    pub fn location(&self) -> String {
        if self.is_known() {
            format!("{}:{}", self.start_line, self.start_col)
        } else {
            "?".to_string()
        }
    }
}

/// A value paired with the source span it was parsed from.
#[derive(Debug, Clone, PartialEq)]
pub struct Spanned<T> {
    /// The parsed value.
    pub value: T,
    /// Where the value appeared in the source.
    pub span: Span,
}

impl<T> Spanned<T> {
    /// Pairs `value` with `span`.
    pub fn new(value: T, span: Span) -> Self {
        Self { value, span }
    }
}

/// A JSON number kept in its source form so no precision is lost silently.
#[derive(Debug, Clone, PartialEq)]
pub struct JsoncNumber {
    raw: String,
}

impl JsoncNumber {
    /// The number exactly as written in the source.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Parses the number as `f64` (always succeeds for parser-produced
    /// values; extremely large exponents saturate to infinity).
    pub fn as_f64(&self) -> f64 {
        self.raw.parse::<f64>().unwrap_or(f64::INFINITY)
    }

    /// The integer value, if it is integral and fits in `i64`.
    /// `2.0` and `1e2` count as integers here.
    pub fn as_i64(&self) -> Option<i64> {
        if let Ok(v) = self.raw.parse::<i64>() {
            return Some(v);
        }
        let f = self.as_f64();
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            Some(f as i64)
        } else {
            None
        }
    }

    /// The integer value, if it is a non-negative integer fitting in `u32`.
    pub fn as_u32(&self) -> Option<u32> {
        let v = self.as_i64()?;
        u32::try_from(v).ok()
    }

    /// Whether this number has an integral value.
    pub fn is_integer(&self) -> bool {
        self.as_i64().is_some()
    }
}

impl std::fmt::Display for JsoncNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// A parsed JSONC value. Object members keep source order.
#[derive(Debug, Clone, PartialEq)]
pub enum JsoncValue {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// A number (see [`JsoncNumber`]).
    Number(JsoncNumber),
    /// A decoded string (escapes already resolved).
    String(String),
    /// `[ … ]`, elements in source order.
    Array(Vec<Spanned<JsoncValue>>),
    /// `{ … }`, members in source order; keys are duplicate-free.
    Object(Vec<(Spanned<String>, Spanned<JsoncValue>)>),
}

impl JsoncValue {
    /// Short lowercase name of the value's kind, for error messages.
    pub fn kind_name(&self) -> &'static str {
        match self {
            JsoncValue::Null => "null",
            JsoncValue::Bool(_) => "boolean",
            JsoncValue::Number(_) => "number",
            JsoncValue::String(_) => "string",
            JsoncValue::Array(_) => "array",
            JsoncValue::Object(_) => "object",
        }
    }

    /// The members if this is an object.
    pub fn as_object(&self) -> Option<&[(Spanned<String>, Spanned<JsoncValue>)]> {
        match self {
            JsoncValue::Object(members) => Some(members),
            _ => None,
        }
    }

    /// The elements if this is an array.
    pub fn as_array(&self) -> Option<&[Spanned<JsoncValue>]> {
        match self {
            JsoncValue::Array(items) => Some(items),
            _ => None,
        }
    }

    /// The string if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsoncValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// The boolean if this is a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsoncValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The number if this is a number.
    pub fn as_number(&self) -> Option<&JsoncNumber> {
        match self {
            JsoncValue::Number(n) => Some(n),
            _ => None,
        }
    }

    /// The value for `key` if this is an object containing it.
    pub fn get(&self, key: &str) -> Option<&Spanned<JsoncValue>> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k.value == key)
            .map(|(_, v)| v)
    }

    /// Converts to a `serde_json::Value`. Integers that fit in `i64`/`u64`
    /// stay exact; anything larger degrades to `f64` precision.
    pub fn to_serde_value(&self) -> serde_json::Value {
        match self {
            JsoncValue::Null => serde_json::Value::Null,
            JsoncValue::Bool(b) => serde_json::Value::Bool(*b),
            JsoncValue::Number(n) => {
                if let Ok(v) = n.raw().parse::<i64>() {
                    serde_json::Value::Number(v.into())
                } else if let Ok(v) = n.raw().parse::<u64>() {
                    serde_json::Value::Number(v.into())
                } else {
                    match serde_json::Number::from_f64(n.as_f64()) {
                        Some(parsed) => serde_json::Value::Number(parsed),
                        None => serde_json::Value::Null,
                    }
                }
            }
            JsoncValue::String(s) => serde_json::Value::String(s.clone()),
            JsoncValue::Array(items) => {
                serde_json::Value::Array(items.iter().map(|i| i.value.to_serde_value()).collect())
            }
            JsoncValue::Object(members) => serde_json::Value::Object(
                members
                    .iter()
                    .map(|(k, v)| (k.value.clone(), v.value.to_serde_value()))
                    .collect(),
            ),
        }
    }
}

/// A parse failure with the exact source span that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsoncError {
    message: String,
    span: Span,
}

impl JsoncError {
    /// Creates an error pointing at `span`.
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }

    /// What went wrong, without location decoration.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Where it went wrong.
    pub fn span(&self) -> Span {
        self.span
    }

    /// 1-based line of the failure.
    pub fn line(&self) -> u32 {
        self.span.start_line
    }

    /// 1-based column (in chars) of the failure.
    pub fn column(&self) -> u32 {
        self.span.start_col
    }
}

impl fmt::Display for JsoncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at line {} column {}",
            self.message, self.span.start_line, self.span.start_col
        )
    }
}

impl std::error::Error for JsoncError {}

/// Parses `input` as one JSONC value, rejecting trailing content.
/// Whitespace and comments around the value are allowed.
pub fn parse(input: &str) -> Result<Spanned<JsoncValue>, JsoncError> {
    let mut parser = Parser::new(input);
    parser.skip_ws_and_comments()?;
    if parser.peek().is_none() {
        return Err(parser.error_here("expected a JSON value, found end of input"));
    }
    let value = parser.parse_value(0)?;
    parser.skip_ws_and_comments()?;
    if parser.peek().is_some() {
        return Err(parser.error_here("unexpected trailing content after value"));
    }
    Ok(value)
}

struct Parser {
    chars: Vec<char>,
    /// Byte offset of each char index, plus a sentinel for EOF.
    offsets: Vec<usize>,
    pos: usize,
    line: u32,
    col: u32,
}

type ParseResult<T> = Result<T, JsoncError>;

impl Parser {
    fn new(input: &str) -> Self {
        let mut chars = Vec::with_capacity(input.len());
        let mut offsets = Vec::with_capacity(input.len() + 1);
        for (offset, ch) in input.char_indices() {
            offsets.push(offset);
            chars.push(ch);
        }
        offsets.push(input.len());
        let mut parser = Self {
            chars,
            offsets,
            pos: 0,
            line: 1,
            col: 1,
        };
        // Accept (and skip) one leading UTF-8 BOM; byte offsets still
        // index the original input, the BOM just is not a column.
        if parser.peek() == Some('\u{FEFF}') {
            parser.pos += 1;
        }
        parser
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_nth(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }

    fn offset(&self) -> usize {
        self.offsets[self.pos]
    }

    fn here(&self) -> (usize, u32, u32) {
        (self.offset(), self.line, self.col)
    }

    fn span_since(&self, start: (usize, u32, u32)) -> Span {
        Span {
            start_offset: start.0,
            end_offset: self.offset(),
            start_line: start.1,
            start_col: start.2,
            end_line: self.line,
            end_col: self.col,
        }
    }

    fn error_here(&self, message: &str) -> JsoncError {
        let start = self.here();
        // Point at the offending character when there is one.
        let span = if self.peek().is_some() {
            let mut end = start;
            end.0 = self.offsets[self.pos + 1];
            end.2 = self.col + 1;
            Span {
                start_offset: start.0,
                end_offset: end.0,
                start_line: start.1,
                start_col: start.2,
                end_line: start.1,
                end_col: end.2,
            }
        } else {
            self.span_since(start)
        };
        JsoncError::new(message, span)
    }

    fn error_span(&self, message: impl Into<String>, span: Span) -> JsoncError {
        JsoncError::new(message, span)
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        match ch {
            '\n' => {
                self.line += 1;
                self.col = 1;
            }
            '\r' => {
                // Treat CRLF as a single newline.
                if self.peek() == Some('\n') {
                    self.pos += 1;
                }
                self.line += 1;
                self.col = 1;
            }
            _ => self.col += 1,
        }
        Some(ch)
    }

    fn skip_ws_and_comments(&mut self) -> ParseResult<()> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.advance();
                }
                Some('/') if self.peek_nth(1) == Some('/') => {
                    self.advance();
                    self.advance();
                    while let Some(c) = self.peek() {
                        if c == '\n' || c == '\r' {
                            break;
                        }
                        self.advance();
                    }
                }
                Some('/') if self.peek_nth(1) == Some('*') => {
                    let start = self.here();
                    self.advance();
                    self.advance();
                    let mut closed = false;
                    while let Some(c) = self.peek() {
                        if c == '*' && self.peek_nth(1) == Some('/') {
                            self.advance();
                            self.advance();
                            closed = true;
                            break;
                        }
                        self.advance();
                    }
                    if !closed {
                        return Err(
                            self.error_span("unterminated block comment", self.span_since(start))
                        );
                    }
                }
                Some('/') => {
                    return Err(self.error_here("unexpected '/'"));
                }
                _ => return Ok(()),
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> ParseResult<Spanned<JsoncValue>> {
        let start = self.here();
        let value = match self.peek() {
            Some('{') => {
                if depth >= MAX_DEPTH {
                    return Err(self.error_here("nesting is too deep"));
                }
                self.parse_object(depth)?
            }
            Some('[') => {
                if depth >= MAX_DEPTH {
                    return Err(self.error_here("nesting is too deep"));
                }
                self.parse_array(depth)?
            }
            Some('"') => JsoncValue::String(self.parse_string()?),
            Some('t') => {
                self.parse_literal("true")?;
                JsoncValue::Bool(true)
            }
            Some('f') => {
                self.parse_literal("false")?;
                JsoncValue::Bool(false)
            }
            Some('n') => {
                self.parse_literal("null")?;
                JsoncValue::Null
            }
            Some('-') => JsoncValue::Number(self.parse_number()?),
            Some(c) if c.is_ascii_digit() => JsoncValue::Number(self.parse_number()?),
            Some(_) => return Err(self.error_here("expected a JSON value")),
            None => return Err(self.error_here("expected a JSON value, found end of input")),
        };
        Ok(Spanned::new(value, self.span_since(start)))
    }

    fn parse_literal(&mut self, literal: &str) -> ParseResult<()> {
        let start = self.here();
        for expected in literal.chars() {
            if self.peek() != Some(expected) {
                return Err(self.error_span(
                    format!("invalid literal, expected `{literal}`"),
                    self.span_since(start),
                ));
            }
            self.advance();
        }
        Ok(())
    }

    fn parse_number(&mut self) -> ParseResult<JsoncNumber> {
        let start = self.here();
        let mut raw = String::new();
        if self.peek() == Some('-') {
            raw.push(self.advance().unwrap_or_default());
        }
        // Integer part: `0` alone or a non-zero digit followed by digits.
        match self.peek() {
            Some('0') => {
                raw.push(self.advance().unwrap_or_default());
                if matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    return Err(self
                        .error_span("numbers may not have leading zeros", self.span_since(start)));
                }
            }
            Some(c) if ('1'..='9').contains(&c) => {
                while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    raw.push(self.advance().unwrap_or_default());
                }
            }
            _ => return Err(self.error_span("expected a digit in number", self.span_since(start))),
        }
        if self.peek() == Some('.') {
            raw.push(self.advance().unwrap_or_default());
            if !matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                return Err(self.error_span(
                    "expected a digit after decimal point",
                    self.span_since(start),
                ));
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                raw.push(self.advance().unwrap_or_default());
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            raw.push(self.advance().unwrap_or_default());
            if matches!(self.peek(), Some('+' | '-')) {
                raw.push(self.advance().unwrap_or_default());
            }
            if !matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                return Err(self.error_span("expected a digit in exponent", self.span_since(start)));
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                raw.push(self.advance().unwrap_or_default());
            }
        }
        Ok(JsoncNumber { raw })
    }

    fn parse_string(&mut self) -> ParseResult<String> {
        let start = self.here();
        // Caller guarantees the current char is the opening quote.
        self.advance();
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.error_span("unterminated string", self.span_since(start)));
            };
            match c {
                '"' => {
                    self.advance();
                    return Ok(out);
                }
                '\\' => {
                    self.advance();
                    self.parse_escape(start, &mut out)?;
                }
                c if (c as u32) < 0x20 => {
                    return Err(self.error_here("unescaped control character in string"));
                }
                _ => {
                    out.push(c);
                    self.advance();
                }
            }
        }
    }

    fn parse_escape(
        &mut self,
        string_start: (usize, u32, u32),
        out: &mut String,
    ) -> ParseResult<()> {
        let Some(e) = self.peek() else {
            return Err(self.error_span("unterminated string", self.span_since(string_start)));
        };
        self.advance();
        match e {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let first = self.parse_hex4(string_start)?;
                if (0xD800..0xDC00).contains(&first) {
                    // High surrogate: a low surrogate must follow.
                    if self.peek() == Some('\\') && self.peek_nth(1) == Some('u') {
                        self.advance();
                        self.advance();
                        let second = self.parse_hex4(string_start)?;
                        if !(0xDC00..0xE000).contains(&second) {
                            return Err(self.error_span(
                                "high surrogate not followed by a low surrogate",
                                self.span_since(string_start),
                            ));
                        }
                        let combined = 0x10000
                            + (((first - 0xD800) as u32) << 10)
                            + ((second - 0xDC00) as u32);
                        out.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                    } else {
                        return Err(self.error_span(
                            "lone high surrogate in string escape",
                            self.span_since(string_start),
                        ));
                    }
                } else if (0xDC00..0xE000).contains(&first) {
                    return Err(self.error_span(
                        "lone low surrogate in string escape",
                        self.span_since(string_start),
                    ));
                } else {
                    out.push(char::from_u32(first as u32).unwrap_or('\u{FFFD}'));
                }
            }
            _ => {
                return Err(self.error_span(
                    format!("invalid string escape `\\{e}`"),
                    self.span_since(string_start),
                ));
            }
        }
        Ok(())
    }

    fn parse_hex4(&mut self, string_start: (usize, u32, u32)) -> ParseResult<u16> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let Some(c) = self.peek() else {
                return Err(self.error_span("unterminated string", self.span_since(string_start)));
            };
            let Some(digit) = c.to_digit(16) else {
                return Err(self.error_here("invalid hex digit in \\u escape"));
            };
            value = value * 16 + digit;
            self.advance();
        }
        Ok(value as u16)
    }

    fn parse_array(&mut self, depth: usize) -> ParseResult<JsoncValue> {
        self.advance(); // '['
        let mut items = Vec::new();
        self.skip_ws_and_comments()?;
        if self.peek() == Some(']') {
            self.advance();
            return Ok(JsoncValue::Array(items));
        }
        loop {
            self.skip_ws_and_comments()?;
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(',') => {
                    self.advance();
                    self.skip_ws_and_comments()?;
                    if self.peek() == Some(']') {
                        // Trailing comma.
                        self.advance();
                        return Ok(JsoncValue::Array(items));
                    }
                }
                Some(']') => {
                    self.advance();
                    return Ok(JsoncValue::Array(items));
                }
                _ => return Err(self.error_here("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> ParseResult<JsoncValue> {
        self.advance(); // '{'
        let mut members: Vec<(Spanned<String>, Spanned<JsoncValue>)> = Vec::new();
        self.skip_ws_and_comments()?;
        if self.peek() == Some('}') {
            self.advance();
            return Ok(JsoncValue::Object(members));
        }
        loop {
            self.skip_ws_and_comments()?;
            let key_start = self.here();
            if self.peek() != Some('"') {
                return Err(self.error_here("expected a string object key"));
            }
            let key_text = self.parse_string()?;
            let key_span = self.span_since(key_start);
            if let Some((_, first)) = members.iter().find(|(k, _)| k.value == key_text) {
                return Err(JsoncError::new(
                    format!(
                        "duplicate key \"{key_text}\" (first defined at line {} column {})",
                        first.span.start_line, first.span.start_col
                    ),
                    key_span,
                ));
            }
            let key = Spanned::new(key_text, key_span);
            self.skip_ws_and_comments()?;
            if self.peek() != Some(':') {
                return Err(self.error_here("expected ':' after object key"));
            }
            self.advance();
            self.skip_ws_and_comments()?;
            let value = self.parse_value(depth + 1)?;
            members.push((key, value));
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(',') => {
                    self.advance();
                    self.skip_ws_and_comments()?;
                    if self.peek() == Some('}') {
                        // Trailing comma.
                        self.advance();
                        return Ok(JsoncValue::Object(members));
                    }
                }
                Some('}') => {
                    self.advance();
                    return Ok(JsoncValue::Object(members));
                }
                _ => return Err(self.error_here("expected ',' or '}' in object")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(input: &str, span: Span) -> &str {
        &input[span.start_offset..span.end_offset]
    }

    #[test]
    fn comments_and_trailing_commas() {
        let src = "{\n  // user prefs\n  \"tab_width\": 2, /* inline */\n  \"theme\": \"Kestrel Night\",\n}\n// trailing";
        let parsed = parse(src).unwrap();
        assert_eq!(
            parsed
                .value
                .get("tab_width")
                .unwrap()
                .value
                .as_number()
                .unwrap()
                .as_u32(),
            Some(2)
        );
        assert_eq!(
            parsed.value.get("theme").unwrap().value.as_str(),
            Some("Kestrel Night")
        );
        let span = parsed.value.get("theme").unwrap().span;
        assert_eq!(span.start_line, 4);
        assert_eq!(text_of(src, span), "\"Kestrel Night\"");
    }

    #[test]
    fn block_comments_do_not_nest() {
        // The first `*/` closes the comment, leaving `2` as the value.
        let parsed = parse("/* outer /* inner */ 2").unwrap();
        assert_eq!(parsed.value.as_number().unwrap().as_u32(), Some(2));
    }

    #[test]
    fn arrays_trailing_comma_and_spans_slice_source() {
        let src = "[1, 2, /*x*/ 3,]";
        let parsed = parse(src).unwrap();
        let items = parsed.value.as_array().unwrap();
        assert_eq!(items.len(), 3);
        for item in items {
            assert_eq!(
                text_of(src, item.span),
                item.value.as_number().unwrap().raw()
            );
        }
        assert_eq!(text_of(src, parsed.span), src);
    }

    #[test]
    fn string_escapes_and_surrogate_pairs() {
        let parsed = parse(r#""a\nbé\ud83d\ude00""#).unwrap();
        assert_eq!(parsed.value.as_str(), Some("a\nbé😀"));
        let parsed = parse(r#""\"\\\/\b\f\r\t""#).unwrap();
        assert_eq!(parsed.value.as_str(), Some("\"\\/\u{8}\u{c}\r\t"));
    }

    #[test]
    fn numbers() {
        for (src, expected) in [("0", 0i64), ("-17", -17), ("123456789", 123_456_789)] {
            let parsed = parse(src).unwrap();
            assert_eq!(parsed.value.as_number().unwrap().as_i64(), Some(expected));
        }
        assert_eq!(
            parse("3.5").unwrap().value.as_number().unwrap().as_f64(),
            3.5
        );
        assert_eq!(
            parse("1e3").unwrap().value.as_number().unwrap().as_i64(),
            Some(1000)
        );
        assert_eq!(
            parse("-2.5e-2")
                .unwrap()
                .value
                .as_number()
                .unwrap()
                .as_f64(),
            -0.025
        );
    }

    #[test]
    fn invalid_numbers_are_rejected() {
        for src in ["01", "1.", ".5", "+1", "-", "1e", "1e+", "--1"] {
            assert!(parse(src).is_err(), "expected error for {src:?}");
        }
    }

    #[test]
    fn error_locations_are_precise() {
        // Missing comma: error points at the second key on line 3.
        let err = parse("{\n  \"a\": 1\n  \"b\": 2\n}").unwrap_err();
        assert_eq!(err.line(), 3);
        assert_eq!(err.column(), 3);
        assert!(
            err.message().contains("expected ',' or '}'"),
            "{}",
            err.message()
        );

        // Unterminated string points at its opening quote.
        let err = parse("{\n  \"a\": \"oops\n}").unwrap_err();
        assert_eq!(err.line(), 2);
        assert!(
            err.message().contains("control") || err.message().contains("unterminated"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn unterminated_constructs() {
        let err = parse("/* never closed").unwrap_err();
        assert_eq!((err.line(), err.column()), (1, 1));
        assert!(err.message().contains("unterminated block comment"));

        let err = parse("\"abc").unwrap_err();
        assert!(err.message().contains("unterminated string"));

        assert!(parse("{").is_err());
        assert!(parse("").is_err());
        assert!(parse("   // only a comment").is_err());
        let err = parse("").unwrap_err();
        assert_eq!((err.line(), err.column()), (1, 1));
    }

    #[test]
    fn duplicate_key_points_at_second_occurrence() {
        let src = "{\n  \"tab_width\": 2,\n  \"tab_width\": 4\n}";
        let err = parse(src).unwrap_err();
        assert_eq!(err.line(), 3);
        assert_eq!(text_of(src, err.span()), "\"tab_width\"");
        assert!(err.message().contains("duplicate key"), "{}", err.message());
        assert!(err.message().contains("line 2"), "{}", err.message());
    }

    #[test]
    fn rejects_trailing_content_double_commas_and_bad_literals() {
        assert!(parse("1 2").is_err());
        assert!(parse("[1,,2]").is_err());
        assert!(parse("[,1]").is_err());
        assert!(parse("{,}").is_err());
        assert!(parse("tru").is_err());
        assert!(parse("nulL").is_err());
        assert!(parse("/").is_err());
        assert!(parse(r#""\x""#).is_err());
        assert!(parse(r#""\ud800""#).is_err());
        assert!(parse(r#""\udc00""#).is_err());
        assert!(parse(r#""\ud800x""#).is_err());
        assert!(parse("\"\u{1}\"").is_err());
    }

    #[test]
    fn depth_limit_prevents_stack_overflow() {
        let src = "[".repeat(MAX_DEPTH + 10);
        let err = parse(&src).unwrap_err();
        assert!(err.message().contains("too deep"), "{}", err.message());
        // A merely deep-but-legal document still parses.
        let ok = format!("{}1{}", "[".repeat(50), "]".repeat(50));
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn bom_is_skipped_but_offsets_stay_truthful() {
        let src = "\u{FEFF}{\"a\": 1}";
        let parsed = parse(src).unwrap();
        assert!(parsed.value.get("a").is_some());
        assert_eq!(&src[parsed.span.start_offset..], "{\"a\": 1}");
    }

    #[test]
    fn crlf_counts_as_one_newline() {
        let src = "{\r\n  \"a\": 1,\r\n  \"b\": 2\r\n}";
        let parsed = parse(src).unwrap();
        assert_eq!(parsed.value.get("b").unwrap().span.start_line, 3);
    }

    #[test]
    fn unicode_columns_count_chars_not_bytes() {
        // "é" is 2 bytes but 1 char; the error column must count chars.
        let err = parse("{\"éé\" 1}").unwrap_err();
        assert_eq!(err.line(), 1);
        assert_eq!(err.column(), 7); // { " é é " space -> char 7
    }

    #[test]
    fn converts_to_serde_value() {
        let parsed = parse("{ // c\n\"a\": [1, 2.5, true, null,], }").unwrap();
        assert_eq!(
            parsed.value.to_serde_value(),
            serde_json::json!({"a": [1, 2.5, true, null]})
        );
    }

    #[test]
    fn span_known_unknown_and_error_accessors() {
        assert!(!Span::UNKNOWN.is_known());
        assert_eq!(Span::UNKNOWN.location(), "?");
        let span = Span {
            start_offset: 0,
            end_offset: 3,
            start_line: 2,
            start_col: 3,
            end_line: 2,
            end_col: 6,
        };
        assert!(span.is_known());
        assert_eq!(span.location(), "2:3");

        let spanned = Spanned::new(42, span);
        assert_eq!(spanned.value, 42);
        assert_eq!(spanned.span, span);

        let err = JsoncError::new("boom", span);
        assert_eq!(err.message(), "boom");
        assert_eq!(err.span(), span);
        assert_eq!(err.line(), 2);
        assert_eq!(err.column(), 3);
        assert_eq!(err.to_string(), "boom at line 2 column 3");
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn number_accessors_cover_integer_and_overflow_edges() {
        let num = |src: &str| parse(src).unwrap().value.as_number().unwrap().clone();

        let two = num("2.0");
        assert_eq!(two.raw(), "2.0");
        assert_eq!(two.to_string(), "2.0");
        assert_eq!(two.as_i64(), Some(2), "2.0 counts as an integer");
        assert_eq!(two.as_u32(), Some(2));
        assert!(two.is_integer());

        let exp = num("1E2");
        assert_eq!(exp.as_i64(), Some(100));
        assert_eq!(exp.as_f64(), 100.0);

        assert_eq!(num("-0").as_i64(), Some(0));

        let frac = num("2.5");
        assert_eq!(frac.as_i64(), None);
        assert_eq!(frac.as_u32(), None);
        assert!(!frac.is_integer());
        assert_eq!(frac.as_f64(), 2.5);

        assert_eq!(num("-1").as_u32(), None, "negative does not fit u32");
        let big = num("4294967296"); // 2^32
        assert_eq!(big.as_i64(), Some(4_294_967_296));
        assert_eq!(big.as_u32(), None, "2^32 does not fit u32");
        assert_eq!(num("9223372036854775807").as_i64(), Some(i64::MAX));
        assert_eq!(num("1e30").as_i64(), None, "integral but beyond i64");
        assert_eq!(num("18446744073709551615").as_i64(), None);

        let huge = num("1e400");
        assert!(huge.as_f64().is_infinite(), "huge exponents saturate");
        assert_eq!(huge.raw(), "1e400");
    }

    #[test]
    fn value_accessors_match_and_mismatch_by_kind() {
        let cases: [(&str, &str); 6] = [
            ("null", "null"),
            ("true", "boolean"),
            ("1.5", "number"),
            ("\"s\"", "string"),
            ("[1]", "array"),
            ("{}", "object"),
        ];
        for (src, kind) in cases {
            assert_eq!(parse(src).unwrap().value.kind_name(), kind, "{src}");
        }

        let null = parse("null").unwrap().value;
        assert_eq!(null.as_str(), None);
        assert_eq!(null.as_bool(), None);
        assert_eq!(null.as_number(), None);
        assert_eq!(null.as_array(), None);
        assert_eq!(null.as_object(), None);
        assert_eq!(null.get("a"), None, "get on a non-object is None");

        let boolean = parse("false").unwrap().value;
        assert_eq!(boolean.as_bool(), Some(false));
        assert_eq!(boolean.as_str(), None);

        let array = parse("[1, 2]").unwrap().value;
        assert_eq!(array.as_array().unwrap().len(), 2);
        assert_eq!(array.as_object(), None);
        assert_eq!(array.get("0"), None);

        let object = parse("{\"a\": 1}").unwrap().value;
        assert_eq!(object.as_object().unwrap().len(), 1);
        assert_eq!(object.as_array(), None);
        assert!(object.get("a").is_some());
        assert_eq!(object.get("missing"), None);
    }

    #[test]
    fn converts_big_numbers_without_losing_u64_or_panicking_on_overflow() {
        let u64_max = parse("18446744073709551615").unwrap().value;
        assert_eq!(
            u64_max.to_serde_value().as_u64(),
            Some(u64::MAX),
            "u64-range integers stay exact"
        );

        let over_u64 = parse("123456789012345678901234567890").unwrap().value;
        let raw = over_u64.as_number().unwrap().clone();
        let converted = over_u64.to_serde_value();
        assert!(converted.is_number());
        assert_eq!(converted.as_f64(), Some(raw.as_f64()));

        let overflow = parse("1e400").unwrap().value;
        assert_eq!(
            overflow.to_serde_value(),
            serde_json::Value::Null,
            "a number with no finite f64 form degrades to null"
        );
    }

    #[test]
    fn remaining_parse_error_branches_are_reported() {
        let err = parse("{\"a\" 1}").unwrap_err();
        assert!(err.message().contains("expected ':'"), "{}", err.message());

        let err = parse("{a: 1}").unwrap_err();
        assert!(err.message().contains("expected a string object key"), "{}", err.message());

        let err = parse("[1 2]").unwrap_err();
        assert!(err.message().contains("expected ',' or ']'"), "{}", err.message());

        // High surrogate followed by a \u escape that is not a low surrogate.
        let err = parse(r#""\ud800\u0041""#).unwrap_err();
        assert!(
            err.message().contains("not followed by a low surrogate"),
            "{}",
            err.message()
        );
        // High surrogate followed by a different escape entirely.
        let err = parse(r#""\ud800\n""#).unwrap_err();
        assert!(err.message().contains("lone high surrogate"), "{}", err.message());

        let err = parse(r#""\u00zz""#).unwrap_err();
        assert!(err.message().contains("invalid hex digit"), "{}", err.message());

        // Truncated \u escape and a trailing backslash at end of input.
        assert!(parse(r#""\u00"#).is_err());
        assert!(parse("\"abc\\").is_err());

        // Duplicate detection runs on the decoded key, so the escaped
        // spelling of an existing key is still a duplicate.
        let err = parse("{\"a\": 1, \"\\u0061\": 2}").unwrap_err();
        assert!(err.message().contains("duplicate key"), "{}", err.message());
    }

    #[test]
    fn depth_boundary_is_exactly_max_depth() {
        let at_max = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        let parsed = parse(&at_max).unwrap();
        assert_eq!(parsed.value.kind_name(), "array");
        let over_max = format!(
            "{}1{}",
            "[".repeat(MAX_DEPTH + 1),
            "]".repeat(MAX_DEPTH + 1)
        );
        let err = parse(&over_max).unwrap_err();
        assert!(err.message().contains("too deep"), "{}", err.message());
    }

    #[test]
    fn lone_carriage_return_counts_as_newline() {
        let src = "{\r\"a\": 1,\r\"b\": 2\r}";
        let parsed = parse(src).unwrap();
        assert_eq!(parsed.value.get("b").unwrap().span.start_line, 3);
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, Clone, PartialEq)]
    enum Simple {
        Null,
        Bool(bool),
        Int(i64),
        Frac(f64),
        Str(String),
        Array(Vec<Simple>),
        Object(Vec<(String, Simple)>),
    }

    fn text_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(any::<char>(), 0..12).prop_map(|chars| chars.into_iter().collect())
    }

    fn simple_strategy() -> impl Strategy<Value = Simple> {
        let leaf = prop_oneof![
            Just(Simple::Null),
            any::<bool>().prop_map(Simple::Bool),
            (-1_000_000_000_000i64..1_000_000_000_000).prop_map(Simple::Int),
            // Binary fractions render exactly and round-trip through ryu.
            (-100_000i32..100_000).prop_map(|i| Simple::Frac(f64::from(i) / 16.0)),
            text_strategy().prop_map(Simple::Str),
        ];
        leaf.prop_recursive(3, 32, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Simple::Array),
                prop::collection::vec((text_strategy(), inner), 0..4).prop_map(|pairs| {
                    // The parser rejects duplicate keys, so keep first wins.
                    let mut seen = std::collections::BTreeSet::new();
                    Simple::Object(
                        pairs
                            .into_iter()
                            .filter(|(k, _)| seen.insert(k.clone()))
                            .collect(),
                    )
                }),
            ]
        })
        .boxed()
    }

    fn to_serde(value: &Simple) -> serde_json::Value {
        match value {
            Simple::Null => serde_json::Value::Null,
            Simple::Bool(b) => serde_json::Value::Bool(*b),
            Simple::Int(i) => serde_json::Value::Number((*i).into()),
            Simple::Frac(f) => serde_json::Number::from_f64(*f).unwrap().into(),
            Simple::Str(s) => serde_json::Value::String(s.clone()),
            Simple::Array(items) => serde_json::Value::Array(items.iter().map(to_serde).collect()),
            Simple::Object(members) => serde_json::Value::Object(
                members
                    .iter()
                    .map(|(k, v)| (k.clone(), to_serde(v)))
                    .collect(),
            ),
        }
    }

    fn normalize(value: &JsoncValue) -> Simple {
        match value {
            JsoncValue::Null => Simple::Null,
            JsoncValue::Bool(b) => Simple::Bool(*b),
            JsoncValue::Number(n) => {
                if n.raw().contains(['.', 'e', 'E']) {
                    Simple::Frac(n.as_f64())
                } else {
                    Simple::Int(n.as_i64().expect("integer number"))
                }
            }
            JsoncValue::String(s) => Simple::Str(s.clone()),
            JsoncValue::Array(items) => {
                Simple::Array(items.iter().map(|i| normalize(&i.value)).collect())
            }
            JsoncValue::Object(members) => Simple::Object(
                members
                    .iter()
                    .map(|(k, v)| (k.value.clone(), normalize(&v.value)))
                    .collect(),
            ),
        }
    }

    /// `serde_json` without `preserve_order` renders object keys sorted,
    /// so comparison canonicalises member order recursively. (The parser
    /// itself preserves source order; a dedicated test covers that.)
    fn canonical(value: Simple) -> Simple {
        match value {
            Simple::Array(items) => Simple::Array(items.into_iter().map(canonical).collect()),
            Simple::Object(mut members) => {
                members.sort_by(|a, b| a.0.cmp(&b.0));
                Simple::Object(
                    members
                        .into_iter()
                        .map(|(k, v)| (k, canonical(v)))
                        .collect(),
                )
            }
            other => other,
        }
    }

    proptest! {
        /// Every generated value survives render → parse, with or without
        /// surrounding comments.
        #[test]
        fn generated_values_roundtrip(value in simple_strategy()) {
            let text = serde_json::to_string(&to_serde(&value)).unwrap();
            let expected = canonical(value);
            let parsed = parse(&text).unwrap();
            prop_assert_eq!(canonical(normalize(&parsed.value)), expected.clone());

            let commented = format!("// heading\n/* block */ {text} // tail\n");
            let parsed = parse(&commented).unwrap();
            prop_assert_eq!(canonical(normalize(&parsed.value)), expected);
        }

        /// Arbitrary text must yield Ok or Err, never a panic.
        #[test]
        fn parsing_arbitrary_text_never_panics(
            text in prop::collection::vec(any::<char>(), 0..200)
                .prop_map(|chars| chars.into_iter().collect::<String>())
        ) {
            let _ = parse(&text);
        }

        /// Arbitrary JSON-ish token soup must also never panic.
        #[test]
        fn parsing_token_soup_never_panics(
            tokens in prop::collection::vec(
                prop::sample::select(vec![
                    "{", "}", "[", "]", ",", ":", "\"key\"", "\"str\"", "01", "-",
                    "1.5e", "\\u00zz", "\\ud800", "true", "nul", "// c\n", "/*", "*/",
                ]),
                0..40,
            )
        ) {
            let _ = parse(&tokens.concat());
        }
    }
}
