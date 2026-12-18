//! Auto-indent suggestions for newline handling (issue #36).
//!
//! The editor's newline operation asks for the indentation string to
//! insert after the line break ([`suggest_indent`]), and — when the
//! user types a closing bracket or a dedent keyword — for the correct
//! indentation of the finished line ([`line_indent`]). Both are pure
//! functions of the source text before the cursor, so they work while
//! the code is still being typed and the parse tree has errors:
//!
//! * C-family languages (Rust, Swift, C, C++, TypeScript, TSX, Blood)
//!   keep the previous line's indentation, add one unit after an
//!   opener-ended line (`{`, `[`, `(`) and remove one unit before a
//!   closer (`}`, `]`, `)`). Java additionally continues one unit
//!   after a brace-less arrow line (`case 1 ->`, `() ->`, #396).
//! * Inside a Java text block the cursor sits in literal content:
//!   suggestions copy the previous line's indent untouched and
//!   `line_indent` returns a content line's existing indent, so
//!   bracket-shaped string content never opens or closes a level
//!   and rewriting never changes the literal (#396).
//! * Python additionally indents after a block-opening `:` (and after
//!   a `\` continuation at bracket depth 0) and dedents `else` /
//!   `elif` / `except` / `finally` lines by one unit.
//! * When the file's own indent style disagrees with the configured
//!   unit, the file wins (#344): an all-tabs base adds/removes tabs, an
//!   all-spaces base never gains a tab — suggestions stay homogeneous
//!   instead of mixing tabs and spaces on one line.
//!
//! [`suggest_indent_with_tree`] is the tree-sitter-driven variant: it
//! finds the innermost fold enclosing the cursor and indents one unit
//! past that block's opening line. It falls back to
//! [`suggest_indent`] when no fold encloses the cursor (top level) or
//! the fold starts on the cursor's own line.
//!
//! All offsets are byte offsets into `source`; out-of-range offsets
//! are clamped and mid-char offsets snap down to the owning char, so
//! untrusted input never panics. Indentation is returned as the exact
//! string to insert (spaces and/or tabs per [`IndentOptions`]).

use crate::brackets::{BracketIndex, BracketKind};
use crate::fold::Folder;
use crate::parser::SyntaxTree;
use crate::Language;

/// How much one indent level is, as a literal string.
///
/// Defaults follow each launch language's fixture style: two spaces
/// for TypeScript/TSX, four elsewhere. Callers with a settings layer
/// should build options from the user's tab settings instead
/// ([`IndentOptions::spaces`] / [`IndentOptions::tabs`]).
///
/// ```
/// use kestrel_syntax::indent::IndentOptions;
/// use kestrel_syntax::Language;
///
/// assert_eq!(IndentOptions::for_language(Language::TypeScript).unit(), "  ");
/// assert_eq!(IndentOptions::for_language(Language::Python).unit(), "    ");
/// assert_eq!(IndentOptions::spaces(3).unit(), "   ");
/// assert_eq!(IndentOptions::tabs().unit(), "\t");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndentOptions {
    indent_unit: String,
}

impl Default for IndentOptions {
    fn default() -> Self {
        Self::spaces(4)
    }
}

impl IndentOptions {
    /// Options for a four-space indent.
    pub fn spaces(count: usize) -> Self {
        let count = count.clamp(1, 16);
        Self {
            indent_unit: " ".repeat(count),
        }
    }

    /// Options for one tab per level.
    pub fn tabs() -> Self {
        Self {
            indent_unit: "\t".to_owned(),
        }
    }

    /// Per-language defaults (see the module docs).
    pub fn for_language(language: Language) -> Self {
        match language {
            Language::TypeScript | Language::Tsx => Self::spaces(2),
            Language::Swift
            | Language::Blood
            | Language::Rust
            | Language::Cpp
            | Language::C
            | Language::Python
            | Language::Java => Self::spaces(4),
        }
    }

    /// The literal one-level indentation string.
    pub fn unit(&self) -> &str {
        &self.indent_unit
    }

    /// Whether one level is tab-based.
    pub fn is_tabs(&self) -> bool {
        self.indent_unit == "\t"
    }
}

/// The default one-level indent string for `language`.
pub const fn default_indent_unit(language: Language) -> &'static str {
    match language {
        Language::TypeScript | Language::Tsx => "  ",
        Language::Swift
        | Language::Blood
        | Language::Rust
        | Language::Cpp
        | Language::C
        | Language::Python
        | Language::Java => "    ",
    }
}

/// Suggests the indentation to insert after a newline at `offset`
/// (the cursor position in the pre-edit `source`).
///
/// This is the function the editor newline hook calls: the hook
/// receives the buffer text and cursor offset and returns exactly
/// this string.
///
/// # Example
///
/// ```
/// use kestrel_syntax::indent::{suggest_indent, IndentOptions};
/// use kestrel_syntax::Language;
///
/// let source = "fn main() {";
/// // Cursor right after the `{`: the new line indents one level.
/// assert_eq!(
///     suggest_indent(source, source.len(), Language::Rust, &IndentOptions::for_language(Language::Rust)),
///     "    "
/// );
/// let python = "def f():\n    return 1\n";
/// assert_eq!(
///     suggest_indent(python, python.len(), Language::Python, &IndentOptions::for_language(Language::Python)),
///     "    "
/// );
/// ```
pub fn suggest_indent(
    source: &str,
    offset: usize,
    language: Language,
    options: &IndentOptions,
) -> String {
    let offset = snap(source, offset.min(source.len()));
    let line_start = line_start_of(source, offset);
    let fragment = &source[line_start..offset];
    let remainder = &source[offset..line_end_of(source, offset)];

    // The line we base indentation on: the fragment itself when the
    // cursor follows code on its line (mid-line split), otherwise
    // the previous non-blank line above.
    let (prev_text, prev_line_start) = if fragment.trim().is_empty() {
        match previous_nonblank_line(source, line_start) {
            Some((text, start)) => (text, start),
            None => return String::new(),
        }
    } else {
        (fragment, line_start)
    };

    let base = leading_whitespace(prev_text);

    // Inside a Java text block the cursor is in literal content:
    // copying the previous line's indent is the only safe answer —
    // bracket-shaped content must not open or dedent levels (#396).
    if language == Language::Java && inside_java_text_block(source, offset) {
        return base.to_owned();
    }

    let mut delta: i32 = 0;

    let last = last_significant_char(prev_text, language);
    if matches!(last, Some(c) if BracketKind::from_open(c as u8).is_some()) {
        delta += 1;
    }

    // A Java arrow with no brace (`case 1 ->`, `() ->`) continues
    // its body one level in on the next line (#396). Braced forms
    // already got the level from the opener above — their last
    // significant char is `{`, not `>` — so this cannot
    // double-indent them.
    if language == Language::Java && ends_with_arrow(prev_text, language) {
        delta += 1;
    }

    if language == Language::Python {
        // Net bracket depth must not have changed across the
        // previous line for a trailing `:`/`\` to open/continue a
        // block (a `:` inside `(...)` is a slice/dict, not a suite).
        let index = BracketIndex::build_prefix(source.as_bytes(), language, offset);
        let depth_before_prev = index.depth_before(prev_line_start);
        let depth_now = index.depth_before(offset);
        let balanced = depth_before_prev == depth_now;
        if balanced && last == Some(':') {
            delta += 1;
        }
        if balanced && last == Some('\\') {
            delta += 1;
        }
        if is_python_dedent_word(first_word(remainder.trim_start())) {
            delta -= 1;
        }
    }

    let remainder_trimmed = remainder.trim_start_matches([' ', '\t', '\r']);
    if remainder_trimmed
        .chars()
        .next()
        .is_some_and(|c| BracketKind::from_close(c as u8).is_some())
    {
        delta -= 1;
    }

    let level = level_for_base(
        base,
        options.unit(),
        &space_level_fallback(source, prev_text, prev_line_start, language),
    );
    adjust_indent(base, &level, delta)
}

/// Tree-sitter-driven newline indent: one unit past the opening line
/// of the innermost fold enclosing `offset`, falling back to
/// [`suggest_indent`] at the top level or when the enclosing fold
/// starts on the cursor's line.
///
/// `source` must be valid UTF-8 for the lexical fallback (invalid
/// input yields the empty suggestion rather than lossy drift).
pub fn suggest_indent_with_tree(
    folder: &Folder,
    tree: &SyntaxTree,
    source: &[u8],
    offset: usize,
    language: Language,
    options: &IndentOptions,
) -> String {
    let Ok(text) = std::str::from_utf8(source) else {
        return String::new();
    };
    let offset = snap(text, offset.min(text.len()));
    // Text-block content and brace-less arrow continuations are
    // lexical concerns the fold span cannot see; let the lexical
    // suggestion answer those (#396).
    if language == Language::Java {
        let line_start = line_start_of(text, offset);
        let prev_ends_arrow = previous_nonblank_line(text, line_start)
            .is_some_and(|(prev, _)| ends_with_arrow(prev, language));
        if inside_java_text_block(text, offset) || prev_ends_arrow {
            return suggest_indent(text, offset, language, options);
        }
    }
    let cursor_row = text[..offset].matches('\n').count();
    let folds = folder.fold_ranges(tree, source);
    let enclosing = folds
        .iter()
        .filter(|f| f.start_byte < offset && offset <= f.end_byte && f.start_row < cursor_row)
        .max_by_key(|f| f.start_byte);
    let Some(fold) = enclosing else {
        return suggest_indent(text, offset, language, options);
    };
    let fold_line_start = line_start_of(text, fold.start_byte.min(text.len()));
    let fold_line_end = line_end_of(text, fold.start_byte.min(text.len()));
    let fold_line = &text[fold_line_start..fold_line_end];
    let base = leading_whitespace(fold_line);
    let remainder = &text[offset..line_end_of(text, offset)];
    let closer_first = remainder
        .trim_start_matches([' ', '\t', '\r'])
        .chars()
        .next()
        .is_some_and(|c| BracketKind::from_close(c as u8).is_some());
    let level = level_for_base(base, options.unit(), default_indent_unit(language));
    if closer_first {
        adjust_indent(base, &level, 0)
    } else {
        adjust_indent(base, &level, 1)
    }
}

/// The correct indentation for the line containing `line_offset`
/// (any offset within the line; it is normalised to the line start).
///
/// Intended for reindent-on-type: after the user types a closing
/// bracket (C-family) or a dedent keyword (Python), the editor
/// replaces the line's leading whitespace with this string.
///
/// * C-family: bracket depth at the first non-whitespace byte of the
///   line, minus one when that byte is a closer, times the unit.
/// * Python: previous non-blank line's indentation, +1 when it ended
///   a block-opening `:` at balanced bracket depth, −1 for
///   `else`/`elif`/`except`/`finally` lines.
///
/// # Example
///
/// ```
/// use kestrel_syntax::indent::{line_indent, IndentOptions};
/// use kestrel_syntax::Language;
///
/// let source = "fn main() {\n    if x {\n        y();\n    }\n}";
/// let brace_line = source.rfind('\n').unwrap() + 1;
/// assert_eq!(
///     line_indent(source, brace_line, Language::Rust, &IndentOptions::for_language(Language::Rust)),
///     ""
/// );
/// ```
pub fn line_indent(
    source: &str,
    line_offset: usize,
    language: Language,
    options: &IndentOptions,
) -> String {
    let offset = snap(source, line_offset.min(source.len()));
    let start = line_start_of(source, offset);
    let end = line_end_of(source, offset);
    let line = &source[start..end];
    let trimmed_start = line.trim_start_matches([' ', '\t', '\r']);
    if trimmed_start.is_empty() {
        return leading_whitespace(line).to_owned();
    }
    let first_byte = start + (line.len() - trimmed_start.len());
    let first_char = trimmed_start.chars().next().unwrap_or('\0');

    // A Java text-block content or closing-delimiter line: its
    // leading whitespace is literal content (incidental indent is
    // stripped from the string's value), so rewriting it from
    // bracket depth would change the string. Keep it as-is (#396).
    if language == Language::Java && inside_java_text_block(source, first_byte) {
        return leading_whitespace(line).to_owned();
    }

    if language == Language::Python {
        let Some((prev_text, prev_start)) = previous_nonblank_line(source, start) else {
            return String::new();
        };
        let mut delta: i32 = 0;
        let index = BracketIndex::build_prefix(source.as_bytes(), language, end);
        let balanced = index.depth_before(prev_start) == index.depth_before(start);
        let last = last_significant_char(prev_text, language);
        if balanced && (last == Some(':') || last == Some('\\')) {
            delta += 1;
        }
        if is_python_dedent_word(first_word(trimmed_start)) {
            delta -= 1;
        }
        let base = leading_whitespace(prev_text);
        let level = level_for_base(
            base,
            options.unit(),
            &space_level_fallback(source, prev_text, prev_start, language),
        );
        return adjust_indent(base, &level, delta);
    }

    let index = BracketIndex::build_prefix(source.as_bytes(), language, first_byte + 1);
    let mut depth = index.depth_before(first_byte) as i32;
    if BracketKind::from_close(first_char as u8).is_some() {
        depth -= 1;
    }
    // The first body line after a brace-less Java arrow (`case 1 ->`
    // / `() ->`) sits one level past the arrow line's own depth
    // (#396), matching what `suggest_indent` offers after the arrow.
    if language == Language::Java
        && previous_nonblank_line(source, start)
            .is_some_and(|(prev, _)| ends_with_arrow(prev, language))
    {
        depth += 1;
    }
    let unit = infer_source_level(source, options.unit());
    let mut out = String::new();
    for _ in 0..depth.max(0) {
        out.push_str(&unit);
    }
    out
}

/// Snaps `offset` down to a char boundary (no-op when already one).
fn snap(source: &str, offset: usize) -> usize {
    let mut offset = offset.min(source.len());
    while offset > 0 && !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn line_start_of(source: &str, offset: usize) -> usize {
    source[..offset].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end_of(source: &str, offset: usize) -> usize {
    source[offset..]
        .find('\n')
        .map_or(source.len(), |i| offset + i)
}

/// Leading spaces/tabs of `line` (a `\r` from CRLF is not indent).
fn leading_whitespace(line: &str) -> &str {
    let mut end = 0;
    for (i, c) in line.char_indices() {
        if c == ' ' || c == '\t' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    &line[..end]
}

/// The previous line above `line_start` that contains non-whitespace,
/// returned as `(line_text_without_break, line_start_byte)`.
fn previous_nonblank_line(source: &str, line_start: usize) -> Option<(&str, usize)> {
    if line_start == 0 {
        return None;
    }
    // `source[..line_start]` ends with the '\n' ending the prev line.
    let mut end = line_start - 1; // index of that '\n'
    loop {
        let start = line_start_of(source, end);
        let text = &source[start..end];
        if !text.trim().is_empty() {
            return Some((text, start));
        }
        if start == 0 {
            return None;
        }
        end = start - 1;
    }
}

/// First identifier-ish word of `text` (`else`, `elif`, …).
fn first_word(text: &str) -> &str {
    let mut end = 0;
    for (i, c) in text.char_indices() {
        if c.is_ascii_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    &text[..end]
}

fn is_python_dedent_word(word: &str) -> bool {
    matches!(word, "else" | "elif" | "except" | "finally")
}

/// The one-level string to add to / remove from `base`, keeping the
/// result homogeneous when the file's own style and the configured
/// unit disagree (issue #344):
///
/// * an all-tabs `base` always adds/removes one tab, whatever the
///   configured unit — a tab-indented file stays tab-indented instead
///   of gaining a trailing run of spaces;
/// * an all-spaces `base` with a tab configured unit adds/removes
///   `space_fallback` (the file's own space level, inferred by the
///   caller) instead of appending a tab after spaces;
/// * anything else (empty base, mixed base, agreeing styles) uses the
///   configured unit unchanged.
fn level_for_base(base: &str, unit: &str, space_fallback: &str) -> String {
    if !base.is_empty() && base.bytes().all(|b| b == b'\t') {
        return "\t".to_owned();
    }
    if unit == "\t" && !base.is_empty() && base.bytes().all(|b| b == b' ') {
        return space_fallback.to_owned();
    }
    unit.to_owned()
}

/// Space level to use for a spaces-indented `prev` line when the
/// configured unit is tabs: the indent difference between `prev` and
/// the non-blank line above it when both are space-indented and the
/// deeper indent extends the shallower one, else the language's
/// default space unit. Purely local — no whole-source scan.
fn space_level_fallback(
    source: &str,
    prev_text: &str,
    prev_line_start: usize,
    language: Language,
) -> String {
    let base = leading_whitespace(prev_text);
    if let Some((above_text, _)) = previous_nonblank_line(source, prev_line_start) {
        let above = leading_whitespace(above_text);
        if !base.is_empty()
            && base.bytes().all(|b| b == b' ')
            && above.bytes().all(|b| b == b' ')
            && base.len() > above.len()
            && base.starts_with(above)
        {
            return base[above.len()..].to_owned();
        }
    }
    default_indent_unit(language).to_owned()
}

/// Level string for `line_indent`'s depth rebuild: the source's own
/// style wins over a disagreeing configured unit. The first indented
/// non-blank line picks the style — all-tabs means one tab per level;
/// all-spaces with a tab unit means the smallest positive space
/// indent in the source (the shallowest level can't be narrower than
/// one level, and depth-1 lines exhibit exactly one level). Space
/// files with a spaces unit keep the configured width untouched.
fn infer_source_level(source: &str, unit: &str) -> String {
    let mut min_space: Option<usize> = None;
    for line in source.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = leading_whitespace(line);
        if indent.is_empty() {
            continue;
        }
        if indent.bytes().all(|b| b == b'\t') {
            if min_space.is_none() {
                return "\t".to_owned();
            }
            continue;
        }
        if indent.bytes().all(|b| b == b' ') {
            min_space = Some(min_space.map_or(indent.len(), |m| m.min(indent.len())));
        }
    }
    if unit == "\t" {
        if let Some(width) = min_space {
            return " ".repeat(width);
        }
    }
    unit.to_owned()
}

/// Applies `delta` levels to `base` indentation.
fn adjust_indent(base: &str, unit: &str, delta: i32) -> String {
    let mut out = base.to_owned();
    if delta > 0 {
        for _ in 0..delta {
            out.push_str(unit);
        }
    } else if delta < 0 {
        for _ in 0..(-delta) {
            out = remove_one_level(&out, unit);
        }
    }
    out
}

fn remove_one_level(indent: &str, unit: &str) -> String {
    if !unit.is_empty() && indent.ends_with(unit) {
        return indent[..indent.len() - unit.len()].to_owned();
    }
    let mut chars: Vec<char> = indent.chars().collect();
    // Strip up to one unit's worth of trailing spaces, else one tab,
    // else one whitespace char — never non-whitespace.
    let spaces_to_strip = if unit.bytes().all(|b| b == b' ') && !unit.is_empty() {
        unit.len()
    } else {
        1
    };
    let mut stripped = 0;
    while stripped < spaces_to_strip {
        match chars.last() {
            Some(' ') => {
                chars.pop();
                stripped += 1;
            }
            Some('\t') => {
                chars.pop();
                break;
            }
            _ => break,
        }
    }
    chars.into_iter().collect()
}

/// The last significant (non-whitespace, outside strings/comments)
/// character of one line fragment, for opener/colon detection.
fn last_significant_char(fragment: &str, language: Language) -> Option<char> {
    last_two_significant_chars(fragment, language).1
}

/// Whether the fragment's last two significant characters are the
/// Java arrow `->` (switch-rule and lambda continuations, #396).
fn ends_with_arrow(fragment: &str, language: Language) -> bool {
    last_two_significant_chars(fragment, language) == (Some('-'), Some('>'))
}

/// The last two significant (non-whitespace, outside
/// strings/comments) characters of one line fragment, oldest first.
///
/// Strings are skipped with the same single-line rules the bracket
/// scanner uses; an unterminated string swallows the rest of the
/// fragment (its closing quote is then the last significant char is
/// impossible — the quote kind is reported instead via the opening
/// quote byte, which is never an opener/colon, so callers stay
/// conservative). A `//`/`#` comment start ends the scan.
fn last_two_significant_chars(fragment: &str, language: Language) -> (Option<char>, Option<char>) {
    let bytes = fragment.as_bytes();
    let python = language == Language::Python;
    let mut last: Option<char> = None;
    let mut second_last: Option<char> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Comments.
        if python && b == b'#' {
            break;
        }
        if !python && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if !python && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            // Block comment within the fragment: skip to `*/`.
            let mut j = i + 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            i = (j + 2).min(bytes.len());
            continue;
        }
        // Strings (single-line forms; triple forms span the whole
        // fragment worst-case, which stays conservative).
        let quote = if b == b'"' || b == b'\'' || (!python && b == b'`') {
            Some(b)
        } else {
            None
        };
        if let Some(quote) = quote {
            // Python prefixes (r"…", f'…') scan into the quote
            // naturally; the prefix letters set `last` to a letter,
            // then the string skip replaces it with the quote byte.
            let mut j = i + 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' => j += 2,
                    c if c == quote => {
                        j += 1;
                        break;
                    }
                    b'\n' => break,
                    _ => j += 1,
                }
            }
            second_last = last.take();
            last = Some(quote as char);
            i = j.min(bytes.len());
            continue;
        }
        if !b.is_ascii_whitespace() && b != b'\r' {
            // Multi-byte chars: record the char for accuracy.
            if b >= 0x80 {
                match fragment[i..].chars().next() {
                    Some(c) => {
                        second_last = last.take();
                        last = Some(c);
                        i += c.len_utf8();
                    }
                    None => i += 1,
                }
            } else {
                second_last = last.take();
                last = Some(b as char);
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    (second_last, last)
}

/// Whether `offset` in `source` lies inside a Java text block
/// (`""" ... """`), scanning the prefix with Java's lexical states
/// (comments, strings and char literals skipped; backslash escapes
/// honoured inside the block). Mid-typing input is fine: an
/// unterminated block simply reports `true` up to the offset, which
/// is exactly the conservative answer the indent rules want. The
/// scan is O(offset); callers pass editor-windowed text.
fn inside_java_text_block(source: &str, offset: usize) -> bool {
    #[derive(PartialEq, Eq)]
    enum State {
        Code,
        LineComment,
        BlockComment,
        Str,
        Chr,
        TextBlock,
    }

    let bytes = source.as_bytes();
    let end = offset.min(bytes.len());
    let at = |i: usize, j: usize| bytes.get(i + j).copied();
    let triple_at = |i: usize| at(i, 1) == Some(b'"') && at(i, 2) == Some(b'"');
    let mut state = State::Code;
    let mut i = 0usize;
    while i < end {
        match state {
            State::Code => match bytes[i] {
                b'/' if at(i, 1) == Some(b'/') => {
                    state = State::LineComment;
                    i += 2;
                }
                b'/' if at(i, 1) == Some(b'*') => {
                    state = State::BlockComment;
                    i += 2;
                }
                b'"' if triple_at(i) => {
                    state = State::TextBlock;
                    i += 3;
                }
                b'"' => {
                    state = State::Str;
                    i += 1;
                }
                b'\'' => {
                    state = State::Chr;
                    i += 1;
                }
                _ => i += 1,
            },
            State::LineComment => {
                if bytes[i] == b'\n' {
                    state = State::Code;
                }
                i += 1;
            }
            State::BlockComment => {
                if bytes[i] == b'*' && at(i, 1) == Some(b'/') {
                    state = State::Code;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::Str | State::Chr => {
                let quote = if state == State::Str { b'"' } else { b'\'' };
                match bytes[i] {
                    b'\\' => i += 2,
                    b'\n' => {
                        state = State::Code;
                        i += 1;
                    }
                    c if c == quote => {
                        state = State::Code;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            State::TextBlock => match bytes[i] {
                b'\\' => i += 2,
                b'"' if triple_at(i) => {
                    state = State::Code;
                    i += 3;
                }
                _ => i += 1,
            },
        }
    }
    state == State::TextBlock
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suggest(source: &str, offset: usize, language: Language) -> String {
        suggest_indent(
            source,
            offset,
            language,
            &IndentOptions::for_language(language),
        )
    }

    fn at_end(source: &str, language: Language) -> String {
        suggest(source, source.len(), language)
    }

    #[test]
    fn rust_after_opener_indents_and_after_statement_keeps() {
        assert_eq!(at_end("fn main() {", Language::Rust), "    ");
        assert_eq!(
            at_end("fn main() {\n    let x = 1;", Language::Rust),
            "    "
        );
        assert_eq!(
            at_end("fn main() {\n    if x {\n        y();", Language::Rust),
            "        "
        );
        assert_eq!(
            at_end("fn main() {\n    if x {", Language::Rust),
            "        "
        );
        assert_eq!(at_end("", Language::Rust), "");
        assert_eq!(at_end("let x = 1;", Language::Rust), "");
    }

    #[test]
    fn rust_before_closer_dedents() {
        // Cursor between { and } on the same line.
        let source = "fn main() {}";
        let at = source.find('{').unwrap() + 1;
        assert_eq!(suggest(source, at, Language::Rust), "");
        // Cursor at start of the } line (fresh line over a closer).
        let source = "fn main() {\n}";
        let at = source.find('}').unwrap();
        assert_eq!(suggest(source, at, Language::Rust), "");
        // Nested: opener line at depth 1, closer dedents to depth 1.
        let source = "fn main() {\n    if x {\n    }";
        // Cursor right after the if's `{`: remainder is "    }"?? No —
        // cursor is at end of line 2, remainder empty => +1 level.
        let at = source.find("if x {").unwrap() + 6;
        assert_eq!(suggest(source, at, Language::Rust), "        ");
        let _ = at_end(source, Language::Rust);
    }

    #[test]
    fn brackets_of_all_kinds_open_a_level() {
        assert_eq!(at_end("let xs = vec![", Language::Rust), "    ");
        assert_eq!(at_end("foo(", Language::Rust), "    ");
        assert_eq!(
            at_end("fn f() {\n    let xs = vec![\n        1,\n", Language::Rust),
            "        "
        );
    }

    #[test]
    fn trailing_comments_do_not_hide_openers() {
        assert_eq!(at_end("fn main() { // start", Language::Rust), "    ");
        assert_eq!(at_end("def f(): # go", Language::Python), "    ");
    }

    #[test]
    fn braces_inside_strings_do_not_open() {
        assert_eq!(at_end("let s = \"{\";", Language::Rust), "");
        assert_eq!(at_end("let s = \"(\";\nlet y = 1;", Language::Rust), "");
    }

    #[test]
    fn python_colon_opens_and_dedent_words_dedent() {
        assert_eq!(at_end("def f():", Language::Python), "    ");
        assert_eq!(at_end("def f():\n    if x:", Language::Python), "        ");
        assert_eq!(at_end("def f():\n    pass", Language::Python), "    ");
        assert_eq!(at_end("if x:\n    y()\nelif z:", Language::Python), "    ");
    }

    #[test]
    fn python_slice_colon_is_not_a_block_opener() {
        // `xs[1:` — the colon is inside brackets (depth 1), so no
        // extra level beyond the (empty) base indent.
        assert_eq!(at_end("x = xs[1:", Language::Python), "");
        assert_eq!(at_end("def f():\n    x = xs[1:", Language::Python), "    ");
    }

    #[test]
    fn python_backslash_continuation_indents() {
        assert_eq!(at_end("x = 1 + \\\n", Language::Python), "    ");
        assert_eq!(
            at_end("def f():\n    x = 1 + \\", Language::Python),
            "        "
        );
    }

    #[test]
    fn typescript_two_space_default_and_braces() {
        let opts = IndentOptions::for_language(Language::TypeScript);
        assert_eq!(
            suggest_indent("function f() {", 14, Language::TypeScript, &opts),
            "  "
        );
        assert_eq!(
            suggest_indent(
                "function f() {\n  if (x) {",
                26,
                Language::TypeScript,
                &opts
            ),
            "    "
        );
    }

    #[test]
    fn java_aoc_snippet_indents_and_outdents() {
        let source = "class Day01 {\n    int solve(String input) {\n        var total = 0;\n        switch (total) {\n            case 1 -> total = 2;\n            default -> {\n            }\n        }\n        return total;\n    }\n}";
        // After the method opener: one level past the class body.
        let at = source.find("int solve(String input) {").unwrap() + 25;
        assert_eq!(suggest(source, at, Language::Java), "        ");
        // `case` lines sit at switch depth (method + switch).
        let case_at = source.find("case 1").unwrap();
        assert_eq!(
            line_indent(
                source,
                case_at,
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "            "
        );
        // The `}` closing the default block outdents to switch depth.
        let close_at = source.find("            }\n        }").unwrap();
        assert_eq!(
            line_indent(
                source,
                close_at,
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "            "
        );
        // Final class closer at column 0.
        assert_eq!(
            line_indent(
                source,
                source.len() - 1,
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            ""
        );
        // Text-block braces do not skew the depth, and the closing
        // delimiter line keeps its existing indent: that indent is
        // the block's incidental whitespace, so "normalising" it
        // from bracket depth would change the string's value (#396).
        let text_block =
            "class Day01 {\n    String s = \"\"\"\n        {not code}\n        \"\"\";\n}";
        let after = text_block.find("\"\"\";").unwrap();
        assert_eq!(
            line_indent(
                text_block,
                after,
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "        "
        );
    }

    #[test]
    fn java_text_block_content_never_opens_or_dedents_levels() {
        // Regression (#396): a content line ending in `{` used to
        // suggest one level deeper; bracket-shaped content is
        // literal text, not structure.
        let src = "class A {\n    String s = \"\"\"\n        abc{\n";
        assert_eq!(at_end(src, Language::Java), "        ");
        // Same on a fresh blank line inside the block (the previous
        // non-blank line is the content line).
        let src = "class A {\n    String s = \"\"\"\n        abc{\n        ";
        assert_eq!(at_end(src, Language::Java), "        ");
        // A `}` at the start of the remainder (mid-line split inside
        // the block) must not dedent either.
        let src = "class A {\n    String s = \"\"\"\n        abc }def\n";
        let at = src.find('}').unwrap();
        assert_eq!(suggest(src, at, Language::Java), "        ");
        // line_indent leaves content and closing lines untouched:
        // their leading whitespace is the block's incidental indent.
        let src = "class A {\n    String s = \"\"\"\n        {content}\n            \"\"\";\n}";
        assert_eq!(
            line_indent(
                src,
                src.find("{content}").unwrap(),
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "        "
        );
        let close = src.find("\"\"\";").unwrap();
        assert_eq!(
            line_indent(
                src,
                close,
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "            "
        );
        // Code after the closing delimiter indents normally again.
        let src = "class A {\n    String s = \"\"\"\n        x\n        \"\"\";\n    int y;\n}";
        assert_eq!(
            line_indent(
                src,
                src.find("int y").unwrap(),
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "    "
        );
        // Escaped quotes and braces in a normal string do not fool
        // the text-block scan into thinking a block is open.
        let src = "class A {\n    String s = \"\\\"\\\"\\\"{\";\n    int y;\n}";
        assert_eq!(
            line_indent(
                src,
                src.find("int y").unwrap(),
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "    "
        );
    }

    #[test]
    fn java_arrow_continuation_indents_one_level() {
        // Brace-less switch arrow: Enter after `case 1 ->` offers
        // the body level, and line_indent agrees (#396).
        let src = "class A {\n    int f(int x) {\n        switch (x) {\n            case 1 ->\n";
        assert_eq!(at_end(src, Language::Java), "                ");
        let body = "class A {\n    int f(int x) {\n        switch (x) {\n            case 1 ->\n                return 1;\n            default -> 0;\n        }\n    }\n}";
        assert_eq!(
            line_indent(
                body,
                body.find("return").unwrap(),
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "                "
        );
        // Lambda arrow without a brace behaves the same.
        let lambda = "class A {\n    void f() {\n        Runnable r = () ->\n";
        assert_eq!(at_end(lambda, Language::Java), "            ");
        // Braced arrows keep the single opener level (no double).
        let braced =
            "class A {\n    int f(int x) {\n        switch (x) {\n            case 1 -> {\n";
        assert_eq!(at_end(braced, Language::Java), "                ");
        // The arrow rule is Java-only: a Rust trailing-return arrow
        // keeps the copied indent.
        assert_eq!(at_end("fn f() ->", Language::Rust), "");
        // A trailing comment does not hide the arrow.
        let commented =
            "class A {\n    int f(int x) {\n        switch (x) {\n            case 1 -> // one\n";
        assert_eq!(at_end(commented, Language::Java), "                ");
    }

    #[test]
    fn custom_units_are_honoured() {
        let tabs = IndentOptions::tabs();
        assert_eq!(
            suggest_indent("fn main() {", 11, Language::Rust, &tabs),
            "\t"
        );
        assert_eq!(
            suggest_indent(
                "fn main() {\n\tlet x = 1;",
                "fn main() {\n\tlet x = 1;".len(),
                Language::Rust,
                &tabs
            ),
            "\t"
        );
        let two = IndentOptions::spaces(2);
        assert_eq!(
            suggest_indent("fn main() {", 11, Language::Rust, &two),
            "  "
        );
    }

    #[test]
    fn tab_indented_files_stay_tabs_with_space_options() {
        // Regression (#344): a tab file with the default (spaces)
        // Java unit used to produce "\t\t    " — mixed on one line.
        let src = "\tclass Day01 {\n\t\tint solve() {";
        assert_eq!(at_end(src, Language::Java), "\t\t\t");
        // Statement lines keep the tab base (delta 0) either way.
        let src = "\tclass Day01 {\n\t\tint x = 1;";
        assert_eq!(at_end(src, Language::Java), "\t\t");
        // Dedent (closer-first remainder) removes one tab, not spaces.
        let src = "\tclass Day01 {\n\t\tint solve() {\n\t\t}\n\t}";
        let at = src.rfind('}').unwrap();
        assert_eq!(suggest(src, at, Language::Java), "\t");
        // line_indent rebuilds with tabs for a tab file (the method
        // line sits at class depth 1).
        assert_eq!(
            line_indent(
                src,
                src.find("int solve").unwrap(),
                Language::Java,
                &IndentOptions::for_language(Language::Java)
            ),
            "\t"
        );
        // Python tab file: the colon level is a tab too.
        assert_eq!(at_end("def f():\n\tif x:", Language::Python), "\t\t");
    }

    #[test]
    fn space_indented_files_stay_spaces_with_tab_options() {
        // Regression (#344): tabs options on a spaces file used to
        // append "\t" after the spaces ("        \t").
        let tabs = IndentOptions::tabs();
        let src = "    class Day01 {\n        int solve() {";
        assert_eq!(
            suggest_indent(src, src.len(), Language::Java, &tabs),
            "            "
        );
        // Width inferred from the line pair (4 -> 8 is one level);
        // with no line above to diff against, the language default
        // (TypeScript: 2 spaces) is the fallback level.
        assert_eq!(
            suggest_indent(
                "    if (x) {",
                "    if (x) {".len(),
                Language::TypeScript,
                &tabs
            ),
            "      "
        );
        // Dedent removes the file's level of spaces, not one space.
        let src = "class Day01 {\n    int solve() {\n    }\n}";
        let at = src.rfind('}').unwrap();
        assert_eq!(suggest_indent(src, at, Language::Java, &tabs), "");
        // line_indent: space file + tabs options reindents in spaces
        // at the file's own width (smallest positive indent): the
        // statement sits at method depth 2, so two 4-space levels.
        let src = "class Day01 {\n    int solve() {\n    int x;\n    }\n}";
        assert_eq!(
            line_indent(src, src.find("int x").unwrap(), Language::Java, &tabs),
            "        "
        );
    }

    #[test]
    fn line_indent_dedents_closers_and_python_keywords() {
        let rust = "fn main() {\n    if x {\n        y();\n    }\n}";
        let opts = IndentOptions::for_language(Language::Rust);
        let inner_close = rust.rfind("    }").unwrap();
        assert_eq!(
            line_indent(rust, inner_close, Language::Rust, &opts),
            "    "
        );
        let outer_close = rust.rfind('}').unwrap();
        assert_eq!(line_indent(rust, outer_close, Language::Rust, &opts), "");
        let stmt = rust.find("y();").unwrap();
        assert_eq!(line_indent(rust, stmt, Language::Rust, &opts), "        ");

        let python = "if x:\n    y()\nelse:\n    z()\n";
        let popts = IndentOptions::for_language(Language::Python);
        assert_eq!(
            line_indent(
                python,
                python.find("else").unwrap(),
                Language::Python,
                &popts
            ),
            ""
        );
        assert_eq!(
            line_indent(
                python,
                python.find("z()").unwrap(),
                Language::Python,
                &popts
            ),
            "    "
        );
    }

    #[test]
    fn fixtures_suggest_sane_indents() {
        // Every fixture line that already sits at a block start:
        // suggesting at end-of-line after an opener must add a level
        // beyond that line's indent (checked structurally, not by
        // exact fixture whitespace).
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
            (Language::Blood, include_str!("../tests/fixtures/blood.txt")),
            (Language::Java, include_str!("../tests/fixtures/java.txt")),
        ] {
            let opts = IndentOptions::for_language(language);
            for (line_no, line) in fixture.lines().enumerate() {
                let trimmed = line.trim_end();
                let last = trimmed.chars().last();
                let opens = matches!(last, Some('{') | Some('(') | Some('['))
                    || (language == Language::Python && last == Some(':'));
                if opens {
                    let offset: usize = fixture
                        .lines()
                        .take(line_no)
                        .map(|l| l.len() + 1)
                        .sum::<usize>()
                        + trimmed.len();
                    let got = suggest_indent(fixture, offset, language, &opts);
                    let base_len = line.len() - line.trim_start().len();
                    assert_eq!(
                        got.len(),
                        base_len + opts.unit().len(),
                        "{language:?} line {}: {line:?} -> {got:?}",
                        line_no + 1
                    );
                }
            }
        }
    }

    #[test]
    fn tree_suggest_indents_inside_folds() {
        use crate::LanguageRegistry;
        let registry = LanguageRegistry::builtin();
        let folder = registry.folder(Language::Rust).unwrap();
        let opts = IndentOptions::for_language(Language::Rust);
        let source = "fn main() {\n    let x = 1;\n}\n";
        let mut parser = registry.parser(Language::Rust).unwrap();
        let tree = parser.parse_str(source, None).unwrap();
        // Cursor at start of line 2 (after the statement): one unit
        // past the function body's opening line.
        let at = source.find("let x").unwrap();
        assert_eq!(
            suggest_indent_with_tree(&folder, &tree, source.as_bytes(), at, Language::Rust, &opts),
            "    "
        );
        // Top level: falls back to the lexical suggestion.
        assert_eq!(
            suggest_indent_with_tree(&folder, &tree, source.as_bytes(), 0, Language::Rust, &opts),
            ""
        );
        // Invalid UTF-8 never panics and yields no suggestion.
        assert_eq!(
            suggest_indent_with_tree(&folder, &tree, b"\xff\xfe", 99, Language::Rust, &opts),
            ""
        );
    }

    #[test]
    fn never_panics_on_bad_offsets() {
        assert_eq!(
            suggest_indent(
                "héllo {",
                usize::MAX,
                Language::Rust,
                &IndentOptions::default()
            ),
            "    "
        );
        assert_eq!(
            suggest_indent("héllo {", 3, Language::Rust, &IndentOptions::default()),
            ""
        );
        assert_eq!(
            line_indent(
                "héllo {",
                usize::MAX,
                Language::Rust,
                &IndentOptions::default()
            ),
            ""
        );
        assert_eq!(
            suggest_indent("", 10, Language::Python, &IndentOptions::default()),
            ""
        );
    }

    mod proptest_cases {
        use super::*;
        use tear_pbt::prelude::*;

        #[test]
        fn arbitrary_text_never_panics() {
            property(
                gens::tuple((
                    gens::string().max_len(200).filter(|s| !s.contains('\n')),
                    gens::usize_range(0..=399),
                    gens::usize_range(0..=7),
                )),
                |_cx, (text, offset, lang_idx): (String, usize, usize)| {
                    let language = Language::ALL[lang_idx];
                    let unit = IndentOptions::for_language(language).unit().to_owned();
                    let opts = IndentOptions::for_language(language);
                    let got = suggest_indent(&text, offset, language, &opts);
                    // Suggestion is always pure indentation.
                    prop_assert!(got.chars().all(|c| c == ' ' || c == '\t'));
                    prop_assert!(got.len() <= text.len() + unit.len() * 4 + 16);
                    let li = line_indent(&text, offset, language, &opts);
                    prop_assert!(li.chars().all(|c| c == ' ' || c == '\t'));
                },
            )
            .runs(96)
            .failure_dir("none")
            .check();
        }
    }
}
