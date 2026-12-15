//! vim-surround gestures (`ys{motion}{char}`, `ds{char}`,
//! `cs{old}{new}`, visual `S{char}`, and the `gsa`/`gsd`/`gsr`
//! aliases from Will's config, #98) as pure text edits over char
//! offsets. The key-sequence state machine that drives them lives
//! in [`crate::state::VimState`]; this module owns pairing,
//! delimiter padding, and cursor mapping.
//!
//! Behaviour (vim-surround's documented semantics, re-derived —
//! no plugin source used):
//!
//! * Targets that are *opening* brackets (`(`, `[`, `{`, `<`) pad
//!   the inside with one space on each side (`( hello )`); closing
//!   bracket targets and quotes do not pad. Padding is inserted
//!   unconditionally; the plugin's multiline reindent special
//!   cases are not reproduced. The documented aliases `b`, `B`,
//!   `r`, `a` name the closing forms `)`, `}`, `]`, `>` (#458).
//! * `ds`/`cs` find the surrounding pair for the old target: for
//!   brackets (and angle brackets) the innermost enclosing pair of
//!   that type (nesting- and line-aware), for quotes the pair on
//!   the cursor's line. When the cursor is not inside such a pair,
//!   the next pair starting at or after the cursor is used.
//!   Arbitrary target characters pair with themselves.
//! * Cursor mapping tracks the character under the cursor through
//!   the edit (shifted by insertions/removals before it); `ys` and
//!   visual `S` park the cursor on the first surrounded character.
//! * Removing a pair does not strip padding spaces that a previous
//!   surround may have added (deliberate simplification; the
//!   corpus pins only unpadded removals).
//!
//! # Example
//!
//! ```
//! use kestrel_vim::surround::add_surround;
//!
//! let (text, cursor) = add_surround("say hello there", 4, 9, '(');
//! assert_eq!(text, "say ( hello ) there");
//! assert_eq!(cursor, 6);
//! ```

use crate::operator::bracket_pairs_for;
use crate::text::*;

/// A located delimiter pair: char offsets of the opening and
/// closing delimiter characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurroundPair {
    /// Offset of the opening delimiter.
    pub open: usize,
    /// Offset of the closing delimiter.
    pub close: usize,
}

/// The bracket characters for a surround target, when it names a
/// bracket pair (either side).
fn bracket_type(target: char) -> Option<(char, char)> {
    match target {
        '(' | ')' | 'b' => Some(('(', ')')),
        '[' | ']' | 'r' => Some(('[', ']')),
        '{' | '}' | 'B' => Some(('{', '}')),
        '<' | '>' | 'a' => Some(('<', '>')),
        _ => None,
    }
}

/// Whether `target` is an opening bracket (pads with spaces).
pub fn pads(target: char) -> bool {
    matches!(target, '(' | '[' | '{' | '<')
}

/// The opener/closer text inserted for `target`, including the
/// padding spaces for opening-bracket targets.
pub fn delimiters(target: char) -> (String, String) {
    if let Some((open, close)) = bracket_type(target) {
        if pads(target) {
            (format!("{open} "), format!(" {close}"))
        } else {
            (open.to_string(), close.to_string())
        }
    } else {
        // Quotes and arbitrary characters pair with themselves.
        (target.to_string(), target.to_string())
    }
}

/// Finds the pair `ds{target}`/`cs{target}…` acts on at `cursor`.
/// Brackets: smallest enclosing pair of the target's type
/// (cursor on a delimiter counts as inside it), else the next pair
/// starting at or after the cursor. Quotes and other characters:
/// same-type pairs on the cursor's line (left-to-right pairing),
/// containing the cursor if any, else the next pair to the right.
pub fn surround_pair(chars: &[char], cursor: usize, target: char) -> Option<SurroundPair> {
    let cursor = clamp_normal_cursor(chars, cursor);
    if let Some((open, close)) = bracket_type(target) {
        let pairs = bracket_pairs_for(chars, open, close);
        let containing = pairs
            .iter()
            .copied()
            .filter(|&(o, c)| o <= cursor && cursor <= c)
            .min_by_key(|&(o, c)| (c - o, o));
        if let Some((o, c)) = containing {
            return Some(SurroundPair { open: o, close: c });
        }
        return pairs
            .iter()
            .copied()
            .filter(|&(o, _)| o >= cursor)
            .min_by_key(|&(o, c)| (o, c))
            .map(|(o, c)| SurroundPair { open: o, close: c });
    }
    let ls = line_start(chars, cursor);
    let le = line_end(chars, cursor);
    let positions: Vec<usize> = (ls..le).filter(|&i| chars[i] == target).collect();
    let pairs: Vec<(usize, usize)> = positions
        .chunks(2)
        .filter(|p| p.len() == 2)
        .map(|p| (p[0], p[1]))
        .collect();
    let containing = pairs
        .iter()
        .copied()
        .filter(|&(o, c)| o <= cursor && cursor <= c)
        .min_by_key(|&(o, c)| (c - o, o));
    let chosen = containing.or_else(|| {
        pairs
            .iter()
            .copied()
            .filter(|&(o, _)| o >= cursor)
            .min_by_key(|&(o, c)| (o, c))
    })?;
    Some(SurroundPair {
        open: chosen.0,
        close: chosen.1,
    })
}

/// Applies `(start, removed_len, inserted_text)` splices (original
/// coordinates, any order) from the end of the buffer backwards.
fn apply_edits(chars: &[char], edits: &[(usize, usize, String)]) -> String {
    let mut sorted: Vec<&(usize, usize, String)> = edits.iter().collect();
    sorted.sort_by_key(|e| e.0);
    let mut out: Vec<char> = chars.to_vec();
    for edit in sorted.iter().rev() {
        let (start, removed) = (edit.0, edit.1);
        let tail: Vec<char> = out.drain(start + removed..).collect();
        out.truncate(start);
        out.extend(edit.2.chars());
        out.extend(tail);
    }
    out.iter().collect()
}

/// `ys`/`S`: wraps `range` with `target`'s delimiters. Returns the
/// new text and the cursor parked on the first surrounded
/// character (`range` start + opener length), clamped.
pub fn add_surround(
    text: &str,
    range_start: usize,
    range_end: usize,
    target: char,
) -> (String, usize) {
    let chars = to_chars(text);
    let start = range_start.min(chars.len());
    let end = range_end.min(chars.len()).max(start);
    let (open_text, close_text) = delimiters(target);
    let open_len = open_text.chars().count();
    let new_text = apply_edits(&chars, &[(end, 0, close_text), (start, 0, open_text)]);
    let new_chars = to_chars(&new_text);
    let cursor = clamp_normal_cursor(&new_chars, start + open_len);
    (new_text, cursor)
}

/// Wraps each non-empty line in `[first_line, last_line]` (0-based)
/// with `target`'s delimiters (visual-line `S`). Returns the new
/// text and the cursor at the first line's start (on its opener).
pub fn surround_lines(
    text: &str,
    first_line: usize,
    last_line: usize,
    target: char,
) -> (String, usize) {
    let chars = to_chars(text);
    let ranges = line_ranges(&chars);
    if ranges.is_empty() {
        return (text.to_string(), 0);
    }
    let first = first_line.min(ranges.len() - 1);
    let last = last_line.min(ranges.len() - 1).max(first);
    let (open_text, close_text) = delimiters(target);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for &(ls, le) in &ranges[first..=last] {
        if ls == le {
            continue;
        }
        edits.push((le, 0, close_text.clone()));
        edits.push((ls, 0, open_text.clone()));
    }
    let new_text = apply_edits(&chars, &edits);
    // Nothing before the first affected line moves, so its start is
    // the same offset in the new text (on its opener when edited).
    let cursor = ranges[first].0;
    let new_chars = to_chars(&new_text);
    (new_text, clamp_normal_cursor(&new_chars, cursor))
}

/// Clamps a caller-supplied pair to `len` chars, or `None` when it
/// cannot name two distinct delimiter positions (reversed, empty
/// span, past the end, or fewer than two chars). Pairs from
/// [`surround_pair`] always survive unchanged; the clamp only
/// guards direct callers with stale offsets (#269).
fn sanitize_pair(len: usize, pair: SurroundPair) -> Option<SurroundPair> {
    if len < 2 || pair.open >= pair.close {
        return None;
    }
    let close = pair.close.min(len - 1);
    if pair.open >= close {
        return None;
    }
    Some(SurroundPair {
        open: pair.open,
        close,
    })
}

/// `ds`: removes the pair's delimiter characters. The cursor
/// tracks its character (shifted left by each removed delimiter
/// at or before it; a cursor on the opener lands on the first
/// content character). An invalid pair (see `sanitize_pair`)
/// leaves the text unchanged.
pub fn delete_surround(text: &str, cursor: usize, pair: SurroundPair) -> (String, usize) {
    let chars = to_chars(text);
    let cursor = clamp_normal_cursor(&chars, cursor);
    let Some(pair) = sanitize_pair(chars.len(), pair) else {
        return (text.to_string(), cursor);
    };
    let new_text = apply_edits(
        &chars,
        &[
            (pair.close, 1, String::new()),
            (pair.open, 1, String::new()),
        ],
    );
    let shift = usize::from(cursor > pair.open) + usize::from(cursor > pair.close);
    let new_chars = to_chars(&new_text);
    let new_cursor = clamp_normal_cursor(&new_chars, cursor - shift);
    (new_text, new_cursor)
}

/// `cs`: replaces the pair's delimiters with `new_target`'s
/// (padding per the new target). The cursor tracks its character
/// through the opener replacement, and additionally through the
/// closer replacement when it sat beyond the old closer. An
/// invalid pair (see `sanitize_pair`) leaves the text unchanged.
pub fn change_surround(
    text: &str,
    cursor: usize,
    pair: SurroundPair,
    new_target: char,
) -> (String, usize) {
    let chars = to_chars(text);
    let cursor = clamp_normal_cursor(&chars, cursor);
    let Some(pair) = sanitize_pair(chars.len(), pair) else {
        return (text.to_string(), cursor);
    };
    let (open_text, close_text) = delimiters(new_target);
    let open_delta = open_text.chars().count() as isize - 1;
    let close_delta = close_text.chars().count() as isize - 1;
    let new_text = apply_edits(
        &chars,
        &[(pair.close, 1, close_text), (pair.open, 1, open_text)],
    );
    let shifted = if cursor <= pair.open {
        cursor as isize
    } else if cursor <= pair.close {
        cursor as isize + open_delta
    } else {
        cursor as isize + open_delta + close_delta
    };
    let new_chars = to_chars(&new_text);
    let new_cursor = clamp_normal_cursor(&new_chars, shifted.max(0) as usize);
    (new_text, new_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(text: &str, cursor: usize, target: char) -> Option<(usize, usize)> {
        let chars = to_chars(text);
        surround_pair(&chars, cursor, target).map(|p| (p.open, p.close))
    }

    #[test]
    fn delimiters_pad_only_for_opening_brackets() {
        assert_eq!(delimiters('('), ("( ".into(), " )".into()));
        assert_eq!(delimiters(')'), ("(".into(), ")".into()));
        assert_eq!(delimiters('"'), ("\"".into(), "\"".into()));
        assert_eq!(delimiters('{'), ("{ ".into(), " }".into()));
        assert_eq!(delimiters(']'), ("[".into(), "]".into()));
    }

    #[test]
    fn finds_quote_and_bracket_pairs() {
        assert_eq!(pair("say \"hello\" there", 5, '"'), Some((4, 10)));
        // Innermost enclosing bracket pair, either side names it.
        let t = "f(a, (b, c), d)";
        assert_eq!(pair(t, 6, '('), Some((5, 10)));
        assert_eq!(pair(t, 6, ')'), Some((5, 10)));
        assert_eq!(pair(t, 2, ')'), Some((1, 14)));
        // Multiline pair.
        let m = "if (x) {\n  doThing();\n}";
        assert_eq!(pair(m, 13, '{'), Some((7, 22)));
        // Before the pair on the line: next pair wins.
        assert_eq!(pair("say \"hello\" there", 0, '"'), Some((4, 10)));
        assert_eq!(pair("f(a, b)", 0, '('), Some((1, 6)));
        // Mismatched/odd counts fail cleanly.
        assert_eq!(pair("say \"hello there", 5, '"'), None);
        assert_eq!(pair("no brackets", 3, '('), None);
    }

    #[test]
    fn target_aliases_resolve_to_closing_brackets() {
        // #458: `b`/`B`/`r`/`a` alias `)`/`}`/`]`/`>` with no
        // padding, as both wrap targets and find targets.
        for (alias, closing) in [('b', ')'), ('B', '}'), ('r', ']'), ('a', '>')] {
            assert_eq!(delimiters(alias), delimiters(closing), "delimiters {alias}");
            assert!(!pads(alias), "alias {alias} must not pad");
        }
        assert_eq!(
            add_surround("say hello there", 4, 9, 'b'),
            ("say (hello) there".into(), 5)
        );
        assert_eq!(pair("f(a, (b, c), d)", 6, 'b'), Some((5, 10)));
        assert_eq!(pair("say {hello} there", 5, 'B'), Some((4, 10)));
        assert_eq!(pair("say [hello] there", 5, 'r'), Some((4, 10)));
        assert_eq!(pair("say <hello> there", 5, 'a'), Some((4, 10)));
        let p = SurroundPair { open: 4, close: 10 };
        assert_eq!(
            delete_surround("say <hello> there", 5, p).0,
            "say hello there"
        );
        assert_eq!(
            change_surround("say \"hello\" there", 5, p, 'r').0,
            "say [hello] there"
        );
    }

    #[test]
    fn add_parks_cursor_on_first_content_char() {
        assert_eq!(
            add_surround("say hello there", 4, 9, '"'),
            ("say \"hello\" there".into(), 5)
        );
        assert_eq!(
            add_surround("say hello there", 4, 9, '('),
            ("say ( hello ) there".into(), 6)
        );
        assert_eq!(add_surround("hello", 0, 5, '"'), ("\"hello\"".into(), 1));
    }

    #[test]
    fn delete_tracks_cursor_character() {
        let p = SurroundPair { open: 4, close: 10 };
        assert_eq!(
            delete_surround("say \"hello\" there", 5, p),
            ("say hello there".into(), 4)
        );
        // Cursor on the opener lands on the first content char.
        assert_eq!(delete_surround("say \"hello\" there", 4, p).1, 4);
        // Cursor beyond the pair shifts by both removals.
        assert_eq!(delete_surround("say \"hello\" there", 12, p).1, 10);
        // Multiline brace pair.
        let m = "if (x) {\n  doThing();\n}";
        let (text, cursor) = delete_surround(m, 13, SurroundPair { open: 7, close: 22 });
        assert_eq!(text, "if (x) \n  doThing();\n");
        assert_eq!(cursor, 12);
    }

    #[test]
    fn change_tracks_cursor_through_padding() {
        let p = SurroundPair { open: 4, close: 10 };
        assert_eq!(
            change_surround("say \"hello\" there", 5, p, '('),
            ("say ( hello ) there".into(), 6)
        );
        assert_eq!(
            change_surround("say \"hello\" there", 5, p, '\''),
            ("say 'hello' there".into(), 5)
        );
        assert_eq!(
            change_surround("say \"hello\" there", 5, p, ')'),
            ("say (hello) there".into(), 5)
        );
    }

    #[test]
    fn surround_lines_wraps_each_line() {
        assert_eq!(
            surround_lines("one\ntwo", 0, 1, '"'),
            ("\"one\"\n\"two\"".into(), 0)
        );
        // Empty lines are skipped.
        assert_eq!(
            surround_lines("one\n\ntwo", 0, 2, '"'),
            ("\"one\"\n\n\"two\"".into(), 0)
        );
    }

    #[test]
    fn invalid_pairs_never_panic() {
        // Regression (#269): past-end pairs clamp the closer to the
        // last char instead of panicking in apply_edits' drain.
        assert_eq!(
            delete_surround(
                "say \"hello\" there",
                5,
                SurroundPair {
                    open: 4,
                    close: 999
                }
            ),
            ("say hello\" ther".into(), 4)
        );
        assert_eq!(
            change_surround("abc", 0, SurroundPair { open: 0, close: 99 }, '"'),
            ("\"b\"".into(), 0)
        );
        // Reversed, empty-span, and too-short texts are no-ops.
        for (text, pair) in [
            ("abc", SurroundPair { open: 2, close: 1 }),
            ("abc", SurroundPair { open: 1, close: 1 }),
            ("ab", SurroundPair { open: 1, close: 99 }),
            ("a", SurroundPair { open: 0, close: 0 }),
            ("", SurroundPair { open: 0, close: 1 }),
        ] {
            assert_eq!(
                delete_surround(text, 0, pair),
                (text.to_string(), 0),
                "delete {text:?} {pair:?}"
            );
            assert_eq!(
                change_surround(text, 0, pair, '('),
                (text.to_string(), 0),
                "change {text:?} {pair:?}"
            );
        }
    }
}
