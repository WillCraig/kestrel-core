//! Built-in plugin behaviours (issue #96): commentary and surround
//! as pure text transforms the replay engine drives.
//!
//! * **commentary** — [`toggle_comment_lines`] over a line range using
//!   the filetype's comment syntax ([`comment_syntax_for_path`]):
//!   `gcc`, `gc{motion}`, Visual `gc`, with counts.
//! * **surround** — [`wrap_range`], [`delete_surrounding`] and
//!   [`change_surrounding`] for quotes, brackets (opening forms pad
//!   with a space inside, closing forms do not — the vim-surround
//!   rule the issue calls out) and HTML-ish tags.
//!
//! These are first-principles reimplementations of the documented
//! behaviours; no vim-surround/commentary/mini.nvim source was used.

use crate::operator::unescaped_quote_positions;
use crate::text::*;

/// Comment syntax for a language: line prefix plus optional suffix
/// (only HTML-style `<!-- … -->` needs one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommentSyntax {
    /// Line-comment prefix (inserted after the indent, before a space).
    pub prefix: &'static str,
    /// Block-comment suffix, empty for line comments.
    pub suffix: &'static str,
}

/// Comment syntax by file name/extension for Kestrel's languages
/// (Swift, Blood, Rust, C++, C, Python, TypeScript) plus common
/// neighbours. Unknown names default to `//`.
pub fn comment_syntax_for_path(path: &str) -> CommentSyntax {
    let ext = path
        .rsplit('.')
        .next()
        .filter(|e| !e.is_empty() && e.len() <= 8 && !e.contains('/'))
        .unwrap_or("");
    comment_syntax_for_extension(ext)
}

/// Comment syntax by extension (see [`comment_syntax_for_path`]).
pub fn comment_syntax_for_extension(ext: &str) -> CommentSyntax {
    match ext.to_ascii_lowercase().as_str() {
        "py" | "pyw" | "rb" | "pl" | "pm" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml"
        | "ini" | "conf" => CommentSyntax {
            prefix: "#",
            suffix: "",
        },
        "html" | "htm" | "xml" | "vue" | "svelte" => CommentSyntax {
            prefix: "<!--",
            suffix: "-->",
        },
        "css" => CommentSyntax {
            prefix: "/*",
            suffix: "*/",
        },
        // JSON has no comments (strict JSON, and IDEA's JSON):
        // an empty prefix derives an inactive commentstring so
        // `gcc` is a no-op instead of inserting `//` (#533).
        "json" | "jsonl" | "ndjson" => CommentSyntax {
            prefix: "",
            suffix: "",
        },
        // Swift, Blood, Rust, C, C++, TypeScript/JavaScript and the
        // rest of the `//` family (also the default).
        _ => CommentSyntax {
            prefix: "//",
            suffix: "",
        },
    }
}

/// Default indent width (columns) for the file at `path`, mirroring
/// `kestrel-syntax`'s per-language indent units
/// (`indent::default_indent_unit`: TypeScript/TSX 2 spaces, every
/// other launch language — Swift, Blood, Rust, C, C++, Python,
/// Java — 4 spaces) plus the Gradle DSL scripts, which share
/// Java's 4. Returns `None` for files with no known width, meaning
/// "keep whatever shiftwidth is already in force".
pub fn indent_width_for_path(path: &str) -> Option<usize> {
    let ext = path
        .rsplit('.')
        .next()
        .filter(|e| !e.is_empty() && e.len() <= 8 && !e.contains('/'))
        .unwrap_or("");
    match ext.to_ascii_lowercase().as_str() {
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(2),
        "swift" | "blood" | "rs" | "c" | "h" | "cpp" | "cxx" | "cc" | "c++" | "hpp" | "hh"
        | "hxx" | "py" | "pyi" | "java" | "gradle" | "kts" | "kt" | "scala" => Some(4),
        _ => None,
    }
}

/// Comment syntax by language *name* (`"python"`, `"rust"`, …).
pub fn comment_syntax_for_language(language: &str) -> CommentSyntax {
    match language.to_ascii_lowercase().as_str() {
        "python" | "ruby" | "perl" | "shell" | "bash" | "zsh" | "yaml" | "toml" => CommentSyntax {
            prefix: "#",
            suffix: "",
        },
        "html" | "xml" | "vue" | "svelte" => CommentSyntax {
            prefix: "<!--",
            suffix: "-->",
        },
        _ => CommentSyntax {
            prefix: "//",
            suffix: "",
        },
    }
}

/// Toggles comments on lines `first..=last` (0-based) of `text`:
/// if every non-blank line is already commented they are uncommented,
/// otherwise every non-blank line gains the prefix (after its
/// indent, followed by one space). Blank lines are untouched.
/// Returns the new text (unchanged when the range has no code).
pub fn toggle_comment_lines(
    text: &str,
    first: usize,
    last: usize,
    syntax: CommentSyntax,
) -> String {
    let chars = to_chars(text);
    let ranges = line_ranges(&chars);
    if ranges.is_empty() {
        return text.to_string();
    }
    let first = first.min(ranges.len() - 1);
    let last = last.min(ranges.len() - 1).max(first);
    let is_blank_line = |li: usize| {
        let (s, e) = ranges[li];
        chars[s..e].iter().all(|&c| is_blank(c))
    };
    let is_commented = |li: usize| {
        let (s, e) = ranges[li];
        let mut i = s;
        while i < e && is_blank(chars[i]) {
            i += 1;
        }
        if i >= e {
            return false;
        }
        let line: String = chars[i..e].iter().collect();
        line.starts_with(syntax.prefix)
            && (syntax.suffix.is_empty() || line.trim_end().ends_with(syntax.suffix))
    };
    let mut any_code = false;
    let mut all_commented = true;
    for li in first..=last {
        if is_blank_line(li) {
            continue;
        }
        any_code = true;
        if !is_commented(li) {
            all_commented = false;
        }
    }
    if !any_code {
        return text.to_string();
    }
    let mut out: Vec<char> = chars.clone();
    for li in (first..=last).rev() {
        let ranges_now = line_ranges(&out);
        let (s, e) = ranges_now[li];
        if out[s..e].iter().all(|&c| is_blank(c)) {
            continue;
        }
        let mut indent_end = s;
        while indent_end < e && is_blank(out[indent_end]) {
            indent_end += 1;
        }
        if all_commented {
            // Remove prefix, one following space, and the suffix.
            let suffix_len = if syntax.suffix.is_empty() {
                0
            } else {
                // Trailing blanks before the suffix are kept simple:
                // strip the suffix at the trimmed end.
                let mut te = e;
                while te > indent_end && is_blank(out[te - 1]) {
                    te -= 1;
                }
                if te >= indent_end + syntax.prefix.chars().count()
                    && out[te - syntax.suffix.chars().count()..te]
                        == syntax.suffix.chars().collect::<Vec<_>>()[..]
                {
                    syntax.suffix.chars().count()
                } else {
                    0
                }
            };
            let mut end = e - suffix_len;
            if end > indent_end && is_blank(out[end - 1]) && suffix_len > 0 {
                // One separating space before `-->` goes with the suffix.
                end -= 1;
            }
            let prefix_len = syntax.prefix.chars().count();
            let mut remove_end = indent_end + prefix_len;
            let removed_prefix: Vec<char> = out[indent_end..remove_end].to_vec();
            if removed_prefix != syntax.prefix.chars().collect::<Vec<_>>() {
                continue;
            }
            if remove_end < end && out[remove_end] == ' ' {
                remove_end += 1;
            }
            let kept: Vec<char> = out[s..indent_end].to_vec();
            let rest: Vec<char> = out[remove_end..end].to_vec();
            let tail: Vec<char> = out[e..].to_vec();
            out.truncate(s);
            out.extend(kept);
            out.extend(rest);
            out.extend(tail);
        } else {
            let mut insertion: Vec<char> = syntax.prefix.chars().collect();
            insertion.push(' ');
            for (i, ch) in insertion.iter().enumerate() {
                out.insert(indent_end + i, *ch);
            }
            if !syntax.suffix.is_empty() {
                let at = e + insertion.len();
                let suffix: Vec<char> = syntax.suffix.chars().collect();
                let mut full: Vec<char> = vec![' '];
                full.extend(suffix);
                for (i, ch) in full.iter().enumerate() {
                    out.insert(at + i, *ch);
                }
            }
        }
    }
    out.iter().collect()
}

/// What surround wraps with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurroundTarget {
    /// A single delimiter char (`"`, `(`, `)`, `'`, …).
    Single(char),
    /// A tag pair (`<div>…</div>`), holding the typed tag input:
    /// the tag name plus optional attributes (`span`, `span
    /// class="x"`). The closing delimiter uses the name only.
    Tag(String),
}

/// The `(open, close, pad)` triple for a bracket/quote char.
/// Opening bracket forms pad one space inside; closing forms and
/// quotes do not (vim-surround's rule). The documented aliases
/// `b`/`B`/`r`/`a` name the closing forms `)`/`}`/`]`/`>` (issue
/// #458), so they never pad.
fn pair_for_char(c: char) -> Option<(String, String, bool)> {
    Some(match c {
        '"' => ("\"".into(), "\"".into(), false),
        '\'' => ("'".into(), "'".into(), false),
        '`' => ("`".into(), "`".into(), false),
        '(' => ("(".into(), ")".into(), true),
        ')' => ("(".into(), ")".into(), false),
        '[' => ("[".into(), "]".into(), true),
        ']' => ("[".into(), "]".into(), false),
        '{' => ("{".into(), "}".into(), true),
        '}' => ("{".into(), "}".into(), false),
        '<' => ("<".into(), ">".into(), true),
        '>' => ("<".into(), ">".into(), false),
        'b' => ("(".into(), ")".into(), false),
        'B' => ("{".into(), "}".into(), false),
        'r' => ("[".into(), "]".into(), false),
        'a' => ("<".into(), ">".into(), false),
        _ => return None,
    })
}

pub(crate) fn target_delimiters(target: &SurroundTarget) -> Option<(String, String, bool)> {
    match target {
        SurroundTarget::Single(c) => pair_for_char(*c),
        SurroundTarget::Tag(input) => {
            let (name, full) = tag_input_parts(input)?;
            Some((format!("<{full}>"), format!("</{name}>"), false))
        }
    }
}

/// Splits a typed tag input (`span`, `span class="x"`) into its tag
/// name and its full trimmed text. `None` when the name is not a
/// plausible tag name ([`valid_tag_name`]) or the input contains a
/// delimiter/newline a typed tag can never legitimately carry.
pub fn tag_input_parts(input: &str) -> Option<(&str, &str)> {
    let full = input.trim();
    if full.is_empty() || full.contains(['<', '>', '\n', '\r']) {
        return None;
    }
    let name = full.split_whitespace().next()?;
    if !valid_tag_name(name) {
        return None;
    }
    Some((name, full))
}

/// Whether `input` is a plausible typed tag (`span`,
/// `span class="x"`).
pub fn valid_tag_input(input: &str) -> bool {
    tag_input_parts(input).is_some()
}

/// Whether `name` is a plausible tag name (`div`, `my-element`, …).
pub fn valid_tag_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
}

/// Wraps `text[start..end]` (char offsets) with `target` delimiters.
/// Returns `None` for an unknown target char or invalid tag.
pub fn wrap_range(text: &str, start: usize, end: usize, target: &SurroundTarget) -> Option<String> {
    let (open, close, pad) = target_delimiters(target)?;
    let chars = to_chars(text);
    let start = start.min(chars.len());
    let end = end.min(chars.len()).max(start);
    let inner: Vec<char> = chars[start..end].to_vec();
    let mut out: Vec<char> = chars[..start].to_vec();
    out.extend(open.chars());
    if pad && !inner.is_empty() {
        out.push(' ');
    }
    out.extend(inner);
    if pad && end > start {
        out.push(' ');
    }
    out.extend(close.chars());
    out.extend(chars[end..].iter());
    Some(out.iter().collect())
}

/// A located surrounding pair (char offsets, `close_end` exclusive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surrounding {
    /// Start of the opening delimiter.
    pub open_start: usize,
    /// Start of the inner text.
    pub inner_start: usize,
    /// End of the inner text.
    pub inner_end: usize,
    /// End of the closing delimiter.
    pub close_end: usize,
    /// Whether the opening form pads with spaces.
    pub pad: bool,
}

fn canonical_bracket(open: char) -> (char, char) {
    match open {
        '(' | ')' | 'b' => ('(', ')'),
        '[' | ']' | 'r' => ('[', ']'),
        '{' | '}' | 'B' => ('{', '}'),
        '<' | '>' | 'a' => ('<', '>'),
        _ => ('(', ')'),
    }
}

fn find_bracket_pair(chars: &[char], cursor: usize, open: char) -> Option<(usize, usize)> {
    let (open, close) = canonical_bracket(open);
    // Innermost pair containing the cursor (cursor on a delimiter
    // counts as inside that pair).
    let mut depth = 0i64;
    let mut close_pos = None;
    let mut i = cursor.min(chars.len().saturating_sub(1));
    loop {
        let c = chars[i];
        if c == close {
            depth += 1;
        } else if c == open {
            if depth == 0 {
                // Cursor at/after this open with no unmatched close
                // between: find its match forward.
                let mut d = 0i64;
                for (off, &ch) in chars[i..].iter().enumerate() {
                    if ch == open {
                        d += 1;
                    } else if ch == close {
                        d -= 1;
                        if d == 0 {
                            return Some((i, i + off));
                        }
                    }
                }
                return None;
            }
            depth -= 1;
            close_pos = Some(i);
        }
        let _ = close_pos;
        if i == 0 {
            break;
        }
        i -= 1;
    }
    None
}

fn find_quote_pair(chars: &[char], cursor: usize, quote: char) -> Option<(usize, usize)> {
    let ls = line_start(chars, cursor.min(chars.len().saturating_sub(1)));
    let le = line_end(chars, ls);
    let positions = unescaped_quote_positions(chars, ls, le, quote);
    let pairs: Vec<(usize, usize)> = positions
        .chunks(2)
        .filter(|p| p.len() == 2)
        .map(|p| (p[0], p[1]))
        .collect();
    pairs
        .iter()
        .find(|&&(a, b)| cursor >= a && cursor <= b)
        .copied()
        .or_else(|| pairs.iter().find(|&&(a, _)| a > cursor).copied())
}

#[derive(Debug, Clone)]
struct TagPair {
    name: String,
    open_start: usize,
    inner_start: usize,
    inner_end: usize,
    close_end: usize,
}

fn find_tag_pairs(chars: &[char]) -> Vec<TagPair> {
    // Tokenise <name …> and </name>; stack-match them.
    let mut stack: Vec<TagPair> = Vec::new();
    let mut done = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let closing = j < chars.len() && chars[j] == '/';
        if closing {
            j += 1;
        }
        let name_start = j;
        while j < chars.len()
            && (chars[j].is_ascii_alphanumeric() || matches!(chars[j], '-' | '_' | ':' | '.'))
        {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        let name: String = chars[name_start..j].iter().collect();
        // Skip to '>' (attributes may contain quotes with > inside —
        // tag names in tests are simple; stop at first >).
        let mut k = j;
        while k < chars.len() && chars[k] != '>' {
            k += 1;
        }
        if k >= chars.len() {
            break;
        }
        let self_closing = k > j && chars[k - 1] == '/';
        if closing {
            if let Some(pos) = stack
                .iter()
                .rposition(|p| p.name == name && p.inner_end == usize::MAX)
            {
                let mut pair = stack.remove(pos);
                pair.inner_end = i;
                pair.close_end = k + 1;
                done.push(pair);
            }
        } else if !self_closing {
            stack.push(TagPair {
                name,
                open_start: i,
                inner_start: k + 1,
                inner_end: usize::MAX,
                close_end: usize::MAX,
            });
        }
        i = k + 1;
    }
    done
}

fn find_tag_surrounding(chars: &[char], cursor: usize) -> Option<TagPair> {
    let pairs = find_tag_pairs(chars);
    pairs
        .into_iter()
        .filter(|p| cursor >= p.open_start && cursor < p.close_end)
        .min_by_key(|p| p.close_end - p.open_start)
}

/// Locates the pair `target` around `cursor`, if any.
pub fn find_surrounding(text: &str, cursor: usize, target: &SurroundTarget) -> Option<Surrounding> {
    let chars = to_chars(text);
    if chars.is_empty() {
        return None;
    }
    let cursor = cursor.min(chars.len() - 1);
    match target {
        SurroundTarget::Tag(_) => {
            let pair = find_tag_surrounding(&chars, cursor)?;
            Some(Surrounding {
                open_start: pair.open_start,
                inner_start: pair.inner_start,
                inner_end: pair.inner_end,
                close_end: pair.close_end,
                pad: false,
            })
        }
        SurroundTarget::Single(c) => {
            let (_, _, pad) = pair_for_char(*c)?;
            let (open_pos, close_pos) = match c {
                '"' | '\'' | '`' => find_quote_pair(&chars, cursor, *c)?,
                _ => find_bracket_pair(&chars, cursor, *c)?,
            };
            let open_len = 1;
            Some(Surrounding {
                open_start: open_pos,
                inner_start: open_pos + open_len,
                inner_end: close_pos,
                close_end: close_pos + 1,
                pad,
            })
        }
    }
}

fn stripped_inner(chars: &[char], pair: &Surrounding) -> Vec<char> {
    let mut inner: Vec<char> = chars[pair.inner_start..pair.inner_end].to_vec();
    if pair.pad {
        if inner.first() == Some(&' ') {
            inner.remove(0);
        }
        if inner.last() == Some(&' ') {
            inner.pop();
        }
    }
    inner
}

/// Deletes the surrounding `target` pair at `cursor` (including the
/// padding spaces an opening bracket added). `None` if not found.
pub fn delete_surrounding(text: &str, cursor: usize, target: &SurroundTarget) -> Option<String> {
    let pair = find_surrounding(text, cursor, target)?;
    let chars = to_chars(text);
    let inner = stripped_inner(&chars, &pair);
    let mut out: Vec<char> = chars[..pair.open_start].to_vec();
    out.extend(inner);
    out.extend(chars[pair.close_end..].iter());
    Some(out.iter().collect())
}

/// Replaces the surrounding pair at `cursor` with `new_target`
/// delimiters (spacing follows the new target; padding the old
/// opening bracket added is removed first).
pub fn change_surrounding(
    text: &str,
    cursor: usize,
    old_target: &SurroundTarget,
    new_target: &SurroundTarget,
) -> Option<String> {
    let pair = find_surrounding(text, cursor, old_target)?;
    let (new_open, new_close, new_pad) = target_delimiters(new_target)?;
    let chars = to_chars(text);
    let inner = stripped_inner(&chars, &pair);
    let mut out: Vec<char> = chars[..pair.open_start].to_vec();
    out.extend(new_open.chars());
    if new_pad && !inner.is_empty() {
        out.push(' ');
    }
    out.extend(inner.iter());
    if new_pad && !inner.is_empty() {
        out.push(' ');
    }
    out.extend(new_close.chars());
    out.extend(chars[pair.close_end..].iter());
    Some(out.iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_prefixes_by_language() {
        assert_eq!(comment_syntax_for_path("main.rs").prefix, "//");
        assert_eq!(comment_syntax_for_path("main.swift").prefix, "//");
        assert_eq!(comment_syntax_for_path("main.blood").prefix, "//");
        assert_eq!(comment_syntax_for_path("a.cpp").prefix, "//");
        assert_eq!(comment_syntax_for_path("a.c").prefix, "//");
        assert_eq!(comment_syntax_for_path("a.ts").prefix, "//");
        assert_eq!(comment_syntax_for_path("a.py").prefix, "#");
        assert_eq!(comment_syntax_for_language("python").prefix, "#");
        assert_eq!(comment_syntax_for_language("rust").prefix, "//");
        // JSON has no comment syntax (#533): empty prefix/suffix.
        for path in ["data.json", "data.JSON", "events.jsonl", "events.ndjson"] {
            let syn = comment_syntax_for_path(path);
            assert_eq!(syn.prefix, "", "{path}");
            assert_eq!(syn.suffix, "", "{path}");
        }
    }

    #[test]
    fn toggle_comment_roundtrip() {
        let text = "let x = 1;\n    let y = 2;\n\nlet z = 3;";
        let commented = toggle_comment_lines(text, 0, 3, comment_syntax_for_extension("rs"));
        assert_eq!(
            commented,
            "// let x = 1;\n    // let y = 2;\n\n// let z = 3;"
        );
        let restored = toggle_comment_lines(&commented, 0, 3, comment_syntax_for_extension("rs"));
        assert_eq!(restored, text);
        // Mixed ranges comment everything (uncomment only when all).
        let mixed = toggle_comment_lines("// a\nb", 0, 1, comment_syntax_for_extension("rs"));
        assert_eq!(mixed, "// // a\n// b");
    }

    #[test]
    fn python_comments() {
        let syntax = comment_syntax_for_extension("py");
        let out = toggle_comment_lines("x = 1\n# y = 2", 0, 1, syntax);
        assert_eq!(out, "# x = 1\n# # y = 2");
    }

    #[test]
    fn surround_wrap_spacing() {
        let text = "hello world";
        assert_eq!(
            wrap_range(text, 0, 5, &SurroundTarget::Single('"')).unwrap(),
            "\"hello\" world"
        );
        // Opening bracket pads, closing bracket does not.
        assert_eq!(
            wrap_range(text, 0, 5, &SurroundTarget::Single('(')).unwrap(),
            "( hello ) world"
        );
        assert_eq!(
            wrap_range(text, 0, 5, &SurroundTarget::Single(')')).unwrap(),
            "(hello) world"
        );
        assert_eq!(
            wrap_range(text, 0, 5, &SurroundTarget::Tag("b".into())).unwrap(),
            "<b>hello</b> world"
        );
    }

    #[test]
    fn surround_delete_and_change() {
        assert_eq!(
            delete_surrounding("say \"hi\" ok", 5, &SurroundTarget::Single('"')).unwrap(),
            "say hi ok"
        );
        assert_eq!(
            delete_surrounding("( hi )", 2, &SurroundTarget::Single('(')).unwrap(),
            "hi"
        );
        assert_eq!(
            change_surrounding(
                "say \"hi\" ok",
                5,
                &SurroundTarget::Single('"'),
                &SurroundTarget::Single('\'')
            )
            .unwrap(),
            "say 'hi' ok"
        );
        assert_eq!(
            change_surrounding(
                "(hi) there",
                1,
                &SurroundTarget::Single('('),
                &SurroundTarget::Single('[')
            )
            .unwrap(),
            "[ hi ] there"
        );
        assert_eq!(
            change_surrounding(
                "<div>hi</div>",
                6,
                &SurroundTarget::Tag("div".into()),
                &SurroundTarget::Tag("span".into())
            )
            .unwrap(),
            "<span>hi</span>"
        );
        assert!(delete_surrounding("no quotes", 1, &SurroundTarget::Single('"')).is_none());
    }

    #[test]
    fn surround_tag_input_with_attributes() {
        // Issue #630: the typed tag input may carry attributes; the
        // closing delimiter still uses the bare tag name.
        assert_eq!(
            target_delimiters(&SurroundTarget::Tag("span".into())),
            Some(("<span>".into(), "</span>".into(), false))
        );
        assert_eq!(
            target_delimiters(&SurroundTarget::Tag("span class=\"x\"".into())),
            Some(("<span class=\"x\">".into(), "</span>".into(), false))
        );
        assert_eq!(
            tag_input_parts("  span class=\"x\"  "),
            Some(("span", "span class=\"x\""))
        );
        assert!(valid_tag_input("span class=\"x\""));
        assert!(!valid_tag_input(""));
        assert!(!valid_tag_input("1span"));
        assert!(!valid_tag_input("span <b>"));
        assert_eq!(
            wrap_range(
                "hello world",
                0,
                5,
                &SurroundTarget::Tag("span class=\"x\"".into())
            )
            .unwrap(),
            "<span class=\"x\">hello</span> world"
        );
        assert_eq!(
            change_surrounding(
                "<div>hi</div>",
                6,
                &SurroundTarget::Tag("div".into()),
                &SurroundTarget::Tag("span class=\"x\"".into())
            )
            .unwrap(),
            "<span class=\"x\">hi</span>"
        );
        // Deleting a tag pair whose opener carries attributes.
        assert_eq!(
            delete_surrounding(
                "<span class=\"x\">hi</span> ok",
                16,
                &SurroundTarget::Tag("span".into())
            )
            .unwrap(),
            "hi ok"
        );
    }

    #[test]
    fn surround_bbra_aliases() {
        // Issue #458: b/B/r/a alias ), }, ], > (no padding) as
        // replacements and as ds/cs targets.
        let text = "hello world";
        for (alias, expected) in [
            ('b', "(hello) world"),
            ('B', "{hello} world"),
            ('r', "[hello] world"),
            ('a', "<hello> world"),
        ] {
            assert_eq!(
                wrap_range(text, 0, 5, &SurroundTarget::Single(alias)).unwrap(),
                expected,
                "wrap alias {alias}"
            );
        }
        assert_eq!(
            delete_surrounding("(hi) ok", 1, &SurroundTarget::Single('b')).unwrap(),
            "hi ok"
        );
        assert_eq!(
            delete_surrounding("{hi} ok", 1, &SurroundTarget::Single('B')).unwrap(),
            "hi ok"
        );
        assert_eq!(
            delete_surrounding("[hi] ok", 1, &SurroundTarget::Single('r')).unwrap(),
            "hi ok"
        );
        assert_eq!(
            delete_surrounding("<hi> ok", 1, &SurroundTarget::Single('a')).unwrap(),
            "hi ok"
        );
        assert_eq!(
            change_surrounding(
                "\"hi\" ok",
                1,
                &SurroundTarget::Single('"'),
                &SurroundTarget::Single('b')
            )
            .unwrap(),
            "(hi) ok"
        );
    }
}
