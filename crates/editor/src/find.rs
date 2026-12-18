//! In-buffer find and replace: incremental search over the rope, regex and
//! case options, select-all-occurrences into multi-cursor, and
//! replace-one/replace-all as a single undo transaction.
//!
//! # How searching works
//!
//! The buffer is scanned in bounded windows of [`DEFAULT_WINDOW_CHARS`]
//! chars pulled from the rope with [`Buffer::slice`]. No code path here
//! copies the whole buffer ([`Buffer::text`] is never called), so peak
//! extra memory is one window plus the matches themselves, however large
//! the file is. [`find_all`] collects every match; [`find_iter`] yields
//! them lazily window by window, which is what an incremental
//! search-as-you-type UI drives; [`find_next`] stops at the first match
//! at or after the cursor instead of scanning the whole file.
//!
//! Windows overlap so matches that straddle a window boundary are still
//! found. For literal search the overlap is exactly the needle length
//! minus one char, which makes the scan provably equivalent to searching
//! the whole buffer at once (matches are reported in leftmost,
//! non-overlapping order, like `str::find` iteration). Regex matches can
//! be arbitrarily long, so the regex overlap is a fixed bound
//! ([`REGEX_OVERLAP_CHARS`]): a match that touches the end of a window is
//! rescanned with a doubled window, but a match that starts more than
//! the overlap before a window boundary *and* extends past it without
//! any match touching the boundary may be missed. Patterns in practice
//! are far shorter than the overlap.
//!
//! All offsets are char offsets, matching [`Selection`] and
//! [`Buffer::len_chars`]. Stale offsets (e.g. a cursor position captured
//! before an edit) are clamped rather than panicking, matching the
//! rest of the editor core.
//!
//! # Options and semantics
//!
//! - **Case-insensitive literal** search folds with Unicode lowercase
//!   (`char::to_lowercase`), mapping folded offsets back to original
//!   char offsets, so expansions such as `İ` (U+0130) still report exact
//!   ranges.
//! - **Whole word** requires the chars neighbouring a match to be
//!   non-word chars or buffer edges, where a word char is alphanumeric
//!   (Unicode) or `_`.
//! - **Regex** uses the `regex` crate (linear-time, no backreferences or
//!   lookaround, so user patterns cannot catastrophically backtrack).
//!   `^` and `$` are line anchors by default ([`RegexBuilder::multi_line`]
//!   is enabled; an inline `(?-m)` in the pattern can turn it off).
//!   Zero-length matches are reported, advancing one char at a time,
//!   including `Regex::find_iter`'s suppression of a zero-length match
//!   that starts exactly where the previous non-empty match ended.
//! - **Replacement** text is literal for literal search. For regex
//!   search it supports `$1`, `${name}`, `$0`/`$whole` and `$$` as an
//!   escaped `$`, following `regex` expansion rules. Expansion
//!   re-matches the pattern against the matched text with one char of
//!   context on each side, so boundary-sensitive patterns (`\b`, `^`,
//!   `$`) expand correctly in the common cases; if a pattern still
//!   cannot be re-matched in context, the replacement is used literally.
//!
//! # Replace as one transaction
//!
//! [`replace_all`] and [`replace_next`] build one multi-cursor
//! [`Transaction`](crate::Transaction) covering every replacement, so
//! the whole operation undoes and redoes as a single undo step (the
//! select-all-occurrences-then-type workflow gets the same property
//! through the [`SelectionSet`] returned by [`select_all_occurrences`]).
//!
//! # Example
//!
//! ```
//! use kestrel_editor::{
//!     find_all, replace_all, select_all_occurrences, Buffer, FindOptions,
//! };
//!
//! let buffer = Buffer::from_text("let value = compute(value);");
//! let matches = find_all(&buffer, "value", &FindOptions::default()).unwrap();
//! assert_eq!(matches.len(), 2);
//! assert_eq!(matches[1].range, 20..25);
//!
//! let mut buffer = Buffer::from_text("k1 = v22; k3 = v4;");
//! let options = FindOptions::default().with_regex(true);
//! let outcome = replace_all(&mut buffer, r"([a-z])([0-9]+)", &options, "$2$1").unwrap();
//! assert_eq!(outcome.replacements, 4);
//! assert_eq!(buffer.text(), "1k = 22v; 3k = 4v;");
//! ```

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;

use regex::RegexBuilder;

use crate::edit::replace_ranges;
use crate::{Buffer, EditError, EditOutcome, Selection, SelectionSet};

/// Default number of chars scanned per window by the find iterator.
///
/// Windows are pulled from the rope one at a time, so this bounds the
/// temporary allocation of a search independently of file size.
pub const DEFAULT_WINDOW_CHARS: usize = 32 * 1024;

/// Chars rescanned between windows for regex searches.
///
/// A regex match that crosses a window boundary is found when it starts
/// within this overlap of the boundary (or when a match touches the
/// window end, which triggers a rescan with a doubled window).
pub const REGEX_OVERLAP_CHARS: usize = 4 * 1024;

/// Options controlling a search: case sensitivity, whole-word matching,
/// and whether the pattern is a regex or a literal string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindOptions {
    /// Match letter case exactly when `true`; fold case (Unicode
    /// lowercase) when `false`.
    pub case_sensitive: bool,
    /// Only accept matches whose neighbouring chars are not word chars
    /// (word char = alphanumeric or `_`), or that touch a buffer edge.
    pub whole_word: bool,
    /// Treat the pattern as a regular expression when `true`, as a
    /// literal string when `false`.
    pub regex: bool,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            case_sensitive: true,
            whole_word: false,
            regex: false,
        }
    }
}

impl FindOptions {
    /// The default options: case-sensitive literal search.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`FindOptions::case_sensitive`].
    pub fn with_case_sensitive(mut self, case_sensitive: bool) -> Self {
        self.case_sensitive = case_sensitive;
        self
    }

    /// Sets [`FindOptions::whole_word`].
    pub fn with_whole_word(mut self, whole_word: bool) -> Self {
        self.whole_word = whole_word;
        self
    }

    /// Sets [`FindOptions::regex`].
    pub fn with_regex(mut self, regex: bool) -> Self {
        self.regex = regex;
        self
    }
}

/// One match in a buffer, as a range of char offsets.
///
/// Matches produced by this module are ascending and non-overlapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindMatch {
    /// Char range of the match, `[start, end)`.
    pub range: Range<usize>,
}

impl FindMatch {
    /// Creates a match for `range` (char offsets).
    pub fn new(range: Range<usize>) -> Self {
        Self { range }
    }

    /// Char offset of the first matched char.
    pub fn start(&self) -> usize {
        self.range.start
    }

    /// Char offset just past the last matched char.
    pub fn end(&self) -> usize {
        self.range.end
    }

    /// Number of chars in the match (zero for a zero-length regex match).
    pub fn len_chars(&self) -> usize {
        self.range.end.saturating_sub(self.range.start)
    }

    /// Whether the match is zero-length (possible for regex patterns
    /// such as `a*` or `^`).
    pub fn is_empty(&self) -> bool {
        self.range.start == self.range.end
    }

    /// The matched text, copied out of `buffer`. Panics if the range is
    /// out of bounds for `buffer`, mirroring [`Buffer::slice`].
    pub fn text(&self, buffer: &Buffer) -> String {
        buffer.slice(self.range.clone())
    }
}

/// Why a find/replace operation was rejected. On error the buffer and
/// its version are guaranteed untouched: patterns are compiled and
/// matches are validated before anything is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindError {
    /// The pattern is empty. (An empty *regex* would match at every
    /// offset; find treats empty input as "no search" instead.)
    EmptyQuery,
    /// The regex pattern failed to compile. Carries the regex crate's
    /// error message.
    InvalidRegex(String),
    /// Applying the resulting edits failed (see [`EditError`]).
    Edit(EditError),
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FindError::EmptyQuery => write!(f, "find pattern is empty"),
            FindError::InvalidRegex(message) => write!(f, "invalid regex: {message}"),
            FindError::Edit(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for FindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FindError::EmptyQuery | FindError::InvalidRegex(_) => None,
            FindError::Edit(error) => Some(error),
        }
    }
}

impl From<EditError> for FindError {
    fn from(error: EditError) -> Self {
        FindError::Edit(error)
    }
}

/// The result of a replace-one/replace-all operation: one transaction
/// covering every replacement, plus how many matches were replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceOutcome {
    /// The single transaction for the whole operation (for undo), and
    /// the selections to display afterwards (a collapsed cursor just
    /// after each replacement, matching `insert_text`).
    pub outcome: EditOutcome,
    /// Number of matches replaced. This counts matches, not raw edits:
    /// a zero-length match replaced with empty text still counts, even
    /// though it produces no primitive edit.
    pub replacements: usize,
}

impl ReplaceOutcome {
    /// Selections to display after the replace.
    pub fn selections(&self) -> &SelectionSet {
        &self.outcome.selections
    }

    /// The transaction that undoes (and redoes) the whole replace.
    pub fn transaction(&self) -> &crate::Transaction {
        &self.outcome.transaction
    }
}

/// Builds the regex for a search/replace: case handling from the
/// options, `^`/`$` as line anchors unless the pattern overrides them
/// inline. Linear-time matching only (the `regex` crate has no
/// backreferences or lookaround), so untrusted patterns cannot cause
/// catastrophic backtracking; oversized compiled programs are rejected
/// by the crate's default size limits.
fn build_regex(pattern: &str, case_sensitive: bool) -> Result<regex::Regex, FindError> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .multi_line(true)
        .build()
        .map_err(|error| FindError::InvalidRegex(error.to_string()))
}

/// Knuth–Morris–Pratt prefix function for `pattern`.
fn kmp_prefix(pattern: &[char]) -> Vec<usize> {
    let mut prefix = vec![0; pattern.len()];
    let mut len = 0usize;
    for i in 1..pattern.len() {
        while len > 0 && pattern[i] != pattern[len] {
            len = prefix[len - 1];
        }
        if pattern[i] == pattern[len] {
            len += 1;
        }
        prefix[i] = len;
    }
    prefix
}

/// First KMP match `(start, end)` in `text` scanning from index `from`
/// with a fresh automaton state. Matches therefore start at or after
/// `from`; searching again from a previous match's end yields the next
/// leftmost non-overlapping match.
fn kmp_find_from(
    text: &[char],
    pattern: &[char],
    prefix: &[usize],
    from: usize,
) -> Option<(usize, usize)> {
    if pattern.is_empty() {
        return None;
    }
    let mut state = 0usize;
    let mut i = from;
    while i < text.len() {
        if text[i] == pattern[state] {
            state += 1;
            i += 1;
            if state == pattern.len() {
                return Some((i - state, i));
            }
        } else if state > 0 {
            state = prefix[state - 1];
        } else {
            i += 1;
        }
    }
    None
}

/// Byte offset of char `char_pos` in `text` (`text.len()` past the end).
fn byte_of_char(text: &str, char_pos: usize) -> usize {
    text.char_indices()
        .nth(char_pos)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Whether `c` counts as a word char for whole-word matching.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[derive(Debug, Clone)]
enum QueryKind {
    Literal {
        needle: String,
        case_sensitive: bool,
        /// Lowercased needle chars (empty when case-sensitive).
        needle_norm: Vec<char>,
        /// KMP prefix function for `needle_norm` (empty when sensitive).
        prefix: Vec<usize>,
        /// Needle length in chars (original, unfolded).
        needle_chars: usize,
        /// Chars rescanned between windows: the longest possible match
        /// in original chars, minus one. For case-insensitive search a
        /// match can span more original chars than the needle has when
        /// lowercasing expands a needle char (e.g. `İ`), so the bound
        /// is the folded length.
        overlap: usize,
    },
    Regex {
        regex: regex::Regex,
    },
}

#[derive(Debug, Clone)]
struct CompiledQuery {
    kind: QueryKind,
    whole_word: bool,
}

impl CompiledQuery {
    fn compile(pattern: &str, options: &FindOptions) -> Result<Self, FindError> {
        if pattern.is_empty() {
            return Err(FindError::EmptyQuery);
        }
        if options.regex {
            Ok(Self {
                kind: QueryKind::Regex {
                    regex: build_regex(pattern, options.case_sensitive)?,
                },
                whole_word: options.whole_word,
            })
        } else {
            let needle_chars = pattern.chars().count();
            let (needle_norm, prefix, overlap) = if options.case_sensitive {
                (Vec::new(), Vec::new(), needle_chars.saturating_sub(1))
            } else {
                let needle_norm: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
                let folded_len = needle_norm.len();
                let prefix = kmp_prefix(&needle_norm);
                let overlap = folded_len.max(needle_chars).saturating_sub(1);
                (needle_norm, prefix, overlap)
            };
            Ok(Self {
                kind: QueryKind::Literal {
                    needle: pattern.to_owned(),
                    case_sensitive: options.case_sensitive,
                    needle_norm,
                    prefix,
                    needle_chars,
                    overlap,
                },
                whole_word: options.whole_word,
            })
        }
    }
}

/// A lazy, window-by-window scan over a buffer.
///
/// Created by [`find_iter`]. Matches are produced in ascending,
/// non-overlapping order; the scan touches only one window of the rope
/// at a time, so taking the first few matches of a huge file does not
/// scan the rest of it (for literal search and for [`find_next`]-style
/// forward scans).
pub struct FindIterator<'a> {
    buffer: &'a Buffer,
    query: CompiledQuery,
    window_chars: usize,
    regex_overlap: usize,
    /// Start of the current unique region: matches are accepted when
    /// they start in `[unique_start, unique_end)` for the window being
    /// filled. Windows partition the buffer, so no match is reported
    /// twice and a match starting in an overlap tail is picked up by
    /// the next window.
    unique_start: usize,
    /// Global char offset scanning resumes from: just past the last
    /// accepted match (one char past a zero-length match). Never moves
    /// backwards, which keeps rescans of overlap tails aligned with the
    /// global leftmost scan.
    scan_floor: usize,
    /// End offset of the last accepted non-empty match (regex scans
    /// only), for suppressing a zero-length match that starts exactly
    /// where that match ended — the `Regex::find_iter` rule.
    prev_nonempty_end: Option<usize>,
    pending: VecDeque<FindMatch>,
    done: bool,
}

impl<'a> FindIterator<'a> {
    fn new_at(
        buffer: &'a Buffer,
        query: CompiledQuery,
        start_char: usize,
        window_chars: usize,
        regex_overlap: usize,
    ) -> Self {
        let start_char = start_char.min(buffer.len_chars());
        Self {
            buffer,
            query,
            window_chars: window_chars.max(1),
            regex_overlap,
            unique_start: start_char,
            scan_floor: start_char,
            prev_nonempty_end: None,
            pending: VecDeque::new(),
            done: false,
        }
    }

    /// The next match, scanning further windows only as needed.
    pub fn next_match(&mut self) -> Option<FindMatch> {
        loop {
            if let Some(found) = self.pending.pop_front() {
                return Some(found);
            }
            if self.done {
                return None;
            }
            self.fill_window();
        }
    }

    fn fill_window(&mut self) {
        let len_chars = self.buffer.len_chars();
        if self.unique_start > len_chars {
            self.done = true;
            return;
        }
        // `unique_start == len_chars` only reaches here for an empty
        // buffer, where one pass over the empty haystack lets a regex
        // report its zero-length match at offset 0 (as `find_iter`
        // does). For a non-empty buffer the last window sets `done`.
        let unique_end = self
            .unique_start
            .saturating_add(self.window_chars)
            .min(len_chars);
        match &self.query.kind {
            QueryKind::Literal { .. } => self.fill_literal_window(unique_end),
            QueryKind::Regex { .. } => self.fill_regex_window(unique_end),
        }
        self.unique_start = unique_end;
        if unique_end >= len_chars {
            self.done = true;
        }
    }

    fn fill_literal_window(&mut self, unique_end: usize) {
        let len_chars = self.buffer.len_chars();
        let (needle, case_sensitive, needle_norm, prefix, needle_chars, overlap) =
            match &self.query.kind {
                QueryKind::Literal {
                    needle,
                    case_sensitive,
                    needle_norm,
                    prefix,
                    needle_chars,
                    overlap,
                } => (
                    needle.clone(),
                    *case_sensitive,
                    needle_norm.clone(),
                    prefix.clone(),
                    *needle_chars,
                    *overlap,
                ),
                QueryKind::Regex { .. } => unreachable!("literal fill for a regex query"),
            };
        let scan_start = self.unique_start.saturating_sub(overlap);
        let haystack_end = unique_end.saturating_add(overlap).min(len_chars);
        let scan_from = self.scan_floor.max(scan_start);
        if scan_from >= unique_end {
            return; // last match overruns this unique region; a later window resumes from it.
        }
        let haystack = self.buffer.slice(scan_start..haystack_end);
        let from_rel = scan_from - scan_start;
        let mut accepted: Vec<FindMatch> = Vec::new();
        let mut floor = self.scan_floor;

        if case_sensitive {
            let mut at_byte = byte_of_char(&haystack, from_rel);
            let mut conv_byte = at_byte;
            let mut conv_char = from_rel;
            while let Some(rel) = haystack[at_byte..].find(needle.as_str()) {
                let match_byte = at_byte + rel;
                let start_rel = conv_char + haystack[conv_byte..match_byte].chars().count();
                let start = scan_start + start_rel;
                if start >= unique_end {
                    break;
                }
                let end = start + needle_chars;
                conv_byte = match_byte;
                conv_char = start_rel;
                at_byte = match_byte + needle.len();
                if self.query.whole_word && !self.word_boundaries(start, end) {
                    continue;
                }
                accepted.push(FindMatch::new(start..end));
                floor = end;
            }
        } else {
            // Folded haystack + per-folded-char map back to original
            // char offsets in the window.
            let mut norm: Vec<char> = Vec::with_capacity(haystack.len());
            let mut map: Vec<usize> = Vec::with_capacity(haystack.len());
            for (orig_idx, c) in haystack.chars().enumerate() {
                for folded in c.to_lowercase() {
                    norm.push(folded);
                    map.push(orig_idx);
                }
            }
            let mut norm_from = map.partition_point(|&orig| orig < from_rel);
            while let Some((norm_start, norm_end)) =
                kmp_find_from(&norm, &needle_norm, &prefix, norm_from)
            {
                let start = scan_start + map[norm_start];
                if start >= unique_end {
                    break;
                }
                let end = scan_start + map[norm_end - 1] + 1;
                norm_from = norm_end;
                if self.query.whole_word && !self.word_boundaries(start, end) {
                    continue;
                }
                accepted.push(FindMatch::new(start..end));
                floor = end;
            }
        }

        self.scan_floor = floor;
        self.pending.extend(accepted);
    }

    fn fill_regex_window(&mut self, unique_end: usize) {
        let len_chars = self.buffer.len_chars();
        let regex = match &self.query.kind {
            QueryKind::Regex { regex } => regex.clone(),
            QueryKind::Literal { .. } => unreachable!("regex fill for a literal query"),
        };
        let overlap = self.regex_overlap;
        let scan_start = self.unique_start.saturating_sub(overlap);
        // One context char on each side of the haystack keeps `^`/`$`
        // (line anchors) honest at haystack edges.
        let haystack_start = scan_start.saturating_sub(1);
        let mut haystack_end = unique_end
            .saturating_add(overlap)
            .saturating_add(1)
            .min(len_chars);

        loop {
            let haystack = self.buffer.slice(haystack_start..haystack_end);
            let scan_from = self.scan_floor.max(scan_start);
            // Nothing to find in this unique region when the scan floor
            // is past it. The exception is the end of the buffer, where
            // a zero-length match at `len_chars` may still be waiting
            // (suppression of an empty match after a non-empty match
            // ending there is handled in the loop below).
            if scan_from > unique_end || (scan_from == unique_end && unique_end < len_chars) {
                return;
            }
            let from_rel = scan_from - haystack_start;
            let mut at_byte = byte_of_char(&haystack, from_rel);
            let mut conv_byte = at_byte;
            let mut conv_char = from_rel;
            let mut accepted: Vec<FindMatch> = Vec::new();
            let mut floor = self.scan_floor;
            let mut prev_nonempty_end = self.prev_nonempty_end;
            let mut touched_end = false;

            while at_byte <= haystack.len() {
                let Some(found) = regex.find_at(&haystack, at_byte) else {
                    break;
                };
                let start_rel = conv_char + haystack[conv_byte..found.start()].chars().count();
                let start = haystack_start + start_rel;
                // Matches starting in this window's unique region belong
                // to this window. The one exception is a zero-length
                // match exactly at the end of the buffer, which belongs
                // to the last window even though its start equals
                // `unique_end`.
                let at_buffer_end_empty =
                    start == unique_end && unique_end == len_chars && found.is_empty();
                if start >= unique_end && !at_buffer_end_empty {
                    break;
                }
                if found.end() == haystack.len() && haystack_end < len_chars {
                    // The real match may continue past the window;
                    // rescan it with a doubled haystack.
                    touched_end = true;
                    break;
                }
                conv_byte = found.start();
                conv_char = start_rel;
                let end_rel = start_rel + haystack[found.start()..found.end()].chars().count();
                let end = haystack_start + end_rel;
                let empty = found.is_empty();
                let at_end = found.end() >= haystack.len();
                let next_at = if empty && !at_end {
                    found.end()
                        + haystack[found.end()..]
                            .chars()
                            .next()
                            .map_or(0, char::len_utf8)
                } else {
                    found.end()
                };

                // `Regex::find_iter` suppresses a zero-length match
                // starting exactly where the previous non-empty match
                // ended; mirror that so single-window scans equal the
                // crate oracle.
                if empty && prev_nonempty_end == Some(start) {
                    if at_end {
                        break;
                    }
                    at_byte = next_at;
                    continue;
                }

                if !(self.query.whole_word && !self.word_boundaries(start, end)) {
                    accepted.push(FindMatch::new(start..end));
                    floor = end + usize::from(empty);
                    prev_nonempty_end = if empty { None } else { Some(end) };
                }
                if at_end {
                    break;
                }
                at_byte = next_at;
            }

            if touched_end {
                let grown =
                    haystack_start + (haystack_end - haystack_start).saturating_mul(2).max(1);
                let new_end = grown.min(len_chars);
                if new_end <= haystack_end {
                    // Cannot grow further (already at EOF); accept the
                    // truncated scan rather than looping.
                    self.scan_floor = floor;
                    self.prev_nonempty_end = prev_nonempty_end;
                    self.pending.extend(accepted);
                    return;
                }
                haystack_end = new_end;
                continue;
            }

            self.scan_floor = floor;
            self.prev_nonempty_end = prev_nonempty_end;
            self.pending.extend(accepted);
            return;
        }
    }

    fn word_boundaries(&self, start: usize, end: usize) -> bool {
        let before_ok = start == 0 || !is_word_char(self.buffer_char_before(start));
        let after_ok = end >= self.buffer.len_chars() || !is_word_char(self.buffer_char_at(end));
        before_ok && after_ok
    }

    fn buffer_char_before(&self, pos: usize) -> char {
        // `pos > 0` at every call site; the fallback keeps this total.
        self.buffer
            .slice(pos.saturating_sub(1)..pos)
            .chars()
            .next()
            .unwrap_or('\0')
    }

    fn buffer_char_at(&self, pos: usize) -> char {
        self.buffer
            .slice(pos..pos + 1)
            .chars()
            .next()
            .unwrap_or('\0')
    }
}

impl Iterator for FindIterator<'_> {
    type Item = FindMatch;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_match()
    }
}

/// Creates a lazy forward scan over `buffer` for `pattern`.
///
/// ```
/// use kestrel_editor::{find_iter, Buffer, FindOptions};
///
/// let buffer = Buffer::from_text("a a a");
/// let mut iter = find_iter(&buffer, "a", &FindOptions::default()).unwrap();
/// assert_eq!(iter.next().unwrap().range, 0..1);
/// assert_eq!(iter.next().unwrap().range, 2..3);
/// ```
pub fn find_iter<'a>(
    buffer: &'a Buffer,
    pattern: &str,
    options: &FindOptions,
) -> Result<FindIterator<'a>, FindError> {
    let query = CompiledQuery::compile(pattern, options)?;
    Ok(FindIterator::new_at(
        buffer,
        query,
        0,
        DEFAULT_WINDOW_CHARS,
        REGEX_OVERLAP_CHARS,
    ))
}

/// All non-overlapping matches of `pattern` in `buffer`, in ascending
/// order. Scans the buffer window by window without copying it whole.
///
/// ```
/// use kestrel_editor::{find_all, Buffer, FindOptions};
///
/// let buffer = Buffer::from_text("one two one");
/// let matches = find_all(&buffer, "one", &FindOptions::default()).unwrap();
/// assert_eq!(matches.len(), 2);
/// assert_eq!(matches[0].text(&buffer), "one");
/// ```
pub fn find_all(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
) -> Result<Vec<FindMatch>, FindError> {
    Ok(find_iter(buffer, pattern, options)?.collect())
}

/// The first match at or after char offset `from_char` (clamped to the
/// buffer length), wrapping to the first match in the buffer when
/// `wrap` is set and there is none at or after `from_char`.
///
/// Forward scans stop at the first match; they do not scan the rest of
/// the buffer.
pub fn find_next(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    from_char: usize,
    wrap: bool,
) -> Result<Option<FindMatch>, FindError> {
    let query = CompiledQuery::compile(pattern, options)?;
    let from = from_char.min(buffer.len_chars());
    let mut forward = FindIterator::new_at(
        buffer,
        query.clone(),
        from,
        DEFAULT_WINDOW_CHARS,
        REGEX_OVERLAP_CHARS,
    );
    if let Some(found) = forward.next_match() {
        return Ok(Some(found));
    }
    if wrap && from > 0 {
        let mut wrapped =
            FindIterator::new_at(buffer, query, 0, DEFAULT_WINDOW_CHARS, REGEX_OVERLAP_CHARS);
        return Ok(wrapped.next_match());
    }
    Ok(None)
}

/// The last match starting before char offset `from_char` (clamped),
/// wrapping to the last match in the buffer when `wrap` is set and
/// there is none before `from_char`. A match containing `from_char`
/// counts (its start is before `from_char` unless the cursor is
/// exactly at its start).
///
/// This scans forward collecting the best candidate, so it is linear
/// in the buffer size even when the previous match is near the cursor.
pub fn find_prev(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    from_char: usize,
    wrap: bool,
) -> Result<Option<FindMatch>, FindError> {
    let from = from_char.min(buffer.len_chars());
    let mut best: Option<FindMatch> = None;
    let mut last: Option<FindMatch> = None;
    for found in find_iter(buffer, pattern, options)? {
        if found.start() < from {
            best = Some(found.clone());
        }
        last = Some(found);
    }
    Ok(best.or(if wrap { last } else { None }))
}

/// Every occurrence of `pattern` as a multi-cursor selection set
/// (Cmd/Ctrl+Shift+G "select all occurrences"). Each occurrence becomes
/// a forward selection (`anchor` at its start, `head` at its end), so
/// typing replaces all of them at once through the usual multi-cursor
/// edit path. Adjacent occurrences merge into one selection, matching
/// [`SelectionSet`] semantics (a selection is a maximal run).
///
/// ```
/// use kestrel_editor::{select_all_occurrences, Buffer, FindOptions};
///
/// let buffer = Buffer::from_text("cat scatter cat");
/// let options = FindOptions::default().with_whole_word(true);
/// let selections = select_all_occurrences(&buffer, "cat", &options).unwrap();
/// assert_eq!(selections.len(), 2);
/// ```
pub fn select_all_occurrences(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
) -> Result<SelectionSet, FindError> {
    let mut selections: Vec<Selection> = Vec::new();
    for found in find_iter(buffer, pattern, options)? {
        match selections.last_mut() {
            Some(last) if found.start() <= last.end() => {
                last.head = last.head.max(found.end());
            }
            _ => selections.push(Selection {
                anchor: found.start(),
                head: found.end(),
            }),
        }
    }
    Ok(SelectionSet { selections })
}

/// Streaming "is this match already covered by a selection?" check.
///
/// Both matches (ascending) and selections (sorted) arrive in order, so
/// a single advancing index suffices — O(1) amortised per match. A match
/// counts as covered when a selection spans it entirely; this includes
/// the merged-selection case where adjacent occurrences were merged by
/// [`SelectionSet::add`] into one run covering several matches.
struct Coverage<'a> {
    selections: &'a [Selection],
    index: usize,
}

impl<'a> Coverage<'a> {
    fn new(selections: &'a [Selection]) -> Self {
        Self {
            selections,
            index: 0,
        }
    }

    fn covers(&mut self, start: usize, end: usize) -> bool {
        while self.index < self.selections.len() && self.selections[self.index].end() < start {
            self.index += 1;
        }
        match self.selections.get(self.index) {
            Some(sel) => sel.start() <= start && end <= sel.end(),
            None => false,
        }
    }
}

/// Adds the next occurrence of `pattern` to `current` (Cmd+D "add next
/// occurrence") and returns the enlarged set, or `None` when there is
/// nothing new to add (no matches, or every match is already selected).
///
/// Semantics (an occurrence counts as selected when a current selection
/// covers it entirely, so merged adjacent occurrences count too):
/// - If some occurrences are already selected, the next unselected
///   occurrence after the furthest selected one is added, wrapping to
///   the first unselected occurrence at the top of the buffer.
/// - If no occurrence is covered yet (e.g. the caller derived the
///   pattern from the word under a cursor), the occurrence containing
///   the last selection's head — or the first occurrence at/after it —
///   is added, wrapping to the first occurrence. Adding it merges with
///   the existing cursor/selection via [`SelectionSet::add`].
pub fn add_next_occurrence(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    current: &SelectionSet,
) -> Result<Option<SelectionSet>, FindError> {
    let chosen = choose_next_occurrence(buffer, pattern, options, current)?;
    Ok(chosen.map(|found| {
        let mut set = current.clone();
        set.add(Selection {
            anchor: found.start(),
            head: found.end(),
        });
        set
    }))
}

/// Adds the previous occurrence of `pattern` to `current` and returns
/// the enlarged set, or `None` when there is nothing new to add. The
/// mirror image of [`add_next_occurrence`]: the closest unselected
/// occurrence before the earliest selected one, wrapping to the last
/// unselected occurrence at the end of the buffer.
pub fn add_previous_occurrence(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    current: &SelectionSet,
) -> Result<Option<SelectionSet>, FindError> {
    let chosen = choose_previous_occurrence(buffer, pattern, options, current)?;
    Ok(chosen.map(|found| {
        let mut set = current.clone();
        set.add(Selection {
            anchor: found.start(),
            head: found.end(),
        });
        set
    }))
}

fn choose_next_occurrence(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    current: &SelectionSet,
) -> Result<Option<FindMatch>, FindError> {
    let mut coverage = Coverage::new(current.as_slice());
    let anchor = current.as_slice().last().map_or(0, |sel| sel.head);
    let mut selected_any = false;
    let mut candidate: Option<FindMatch> = None;
    let mut first_unselected: Option<FindMatch> = None;
    let mut seed: Option<FindMatch> = None;
    for found in find_iter(buffer, pattern, options)? {
        if coverage.covers(found.start(), found.end()) {
            selected_any = true;
            candidate = None;
        } else {
            if first_unselected.is_none() {
                first_unselected = Some(found.clone());
            }
            if selected_any && candidate.is_none() {
                candidate = Some(found.clone());
            }
            if seed.is_none() && found.end() > anchor {
                seed = Some(found.clone());
            }
        }
    }
    if let Some(found) = candidate {
        return Ok(Some(found));
    }
    if !selected_any {
        return Ok(seed.or(first_unselected));
    }
    Ok(first_unselected)
}

fn choose_previous_occurrence(
    buffer: &Buffer,
    pattern: &str,
    options: &FindOptions,
    current: &SelectionSet,
) -> Result<Option<FindMatch>, FindError> {
    let mut coverage = Coverage::new(current.as_slice());
    let anchor = current.as_slice().last().map_or(0, |sel| sel.head);
    let mut seen_selected = false;
    let mut prev_candidate: Option<FindMatch> = None;
    let mut last_unselected: Option<FindMatch> = None;
    let mut seed: Option<FindMatch> = None;
    for found in find_iter(buffer, pattern, options)? {
        if coverage.covers(found.start(), found.end()) {
            if !seen_selected {
                prev_candidate = last_unselected.clone();
                seen_selected = true;
            }
        } else {
            if found.start() < anchor {
                seed = Some(found.clone());
            }
            last_unselected = Some(found);
        }
    }
    if seen_selected {
        return Ok(prev_candidate.or(last_unselected));
    }
    Ok(seed.or(last_unselected))
}

/// Computes the replacement text for one match. For regex searches the
/// replacement is expanded against the match's capture groups (with one
/// char of context on each side so boundary-sensitive patterns still
/// re-match); otherwise it is used literally.
fn expansion_for(
    buffer: &Buffer,
    regex: Option<&regex::Regex>,
    found: &FindMatch,
    replacement: &str,
) -> String {
    let Some(regex) = regex else {
        return replacement.to_owned();
    };
    let len_chars = buffer.len_chars();
    let ctx_start = found.start().saturating_sub(1);
    let ctx_end = (found.end() + 1).min(len_chars);
    let haystack = buffer.slice(ctx_start..ctx_end);
    let want_start = found.start() - ctx_start;
    let want_end = found.end() - ctx_start;
    for captures in regex.captures_iter(&haystack) {
        let whole = captures.get(0).expect("group 0 always exists");
        let start = haystack[..whole.start()].chars().count();
        let end = start + haystack[whole.start()..whole.end()].chars().count();
        if start == want_start && end == want_end {
            let mut expanded = String::new();
            captures.expand(replacement, &mut expanded);
            return expanded;
        }
    }
    replacement.to_owned()
}

/// Replaces every occurrence of `pattern` in `buffer` with
/// `replacement`, as one multi-cursor transaction (one undo step).
///
/// For regex patterns, `replacement` supports capture expansion
/// (`$1`, `${name}`, `$$`); for literal patterns it is inserted
/// verbatim. With no matches the buffer is untouched and the returned
/// transaction is empty.
///
/// ```
/// use kestrel_editor::{replace_all, Buffer, FindOptions};
///
/// let mut buffer = Buffer::from_text("hello world hello");
/// let outcome = replace_all(&mut buffer, "hello", &FindOptions::default(), "hi").unwrap();
/// assert_eq!(outcome.replacements, 2);
/// assert_eq!(buffer.text(), "hi world hi");
/// ```
pub fn replace_all(
    buffer: &mut Buffer,
    pattern: &str,
    options: &FindOptions,
    replacement: &str,
) -> Result<ReplaceOutcome, FindError> {
    let matches: Vec<FindMatch> = find_all(buffer, pattern, options)?;
    replace_matches(buffer, &matches, pattern, options, replacement)
}

/// Replaces the given precomputed `matches` (as produced by
/// [`find_all`] / [`find_next`] against this buffer) with
/// `replacement`, as one transaction. [`replace_all`] and
/// [`replace_next`] are this over a fresh scan; crate-internal
/// callers that already hold the matches (the editor view, which
/// needs the match span before it can record the transaction)
/// reuse them instead of scanning twice. The transaction's
/// before-selections are the match ranges, as in [`replace_all`].
pub(crate) fn replace_matches(
    buffer: &mut Buffer,
    matches: &[FindMatch],
    pattern: &str,
    options: &FindOptions,
    replacement: &str,
) -> Result<ReplaceOutcome, FindError> {
    let regex = if options.regex {
        Some(build_regex(pattern, options.case_sensitive)?)
    } else {
        None
    };
    let ranges: Vec<Range<usize>> = matches.iter().map(|found| found.range.clone()).collect();
    let texts: Vec<String> = matches
        .iter()
        .map(|found| expansion_for(buffer, regex.as_ref(), found, replacement))
        .collect();
    // One before-selection per match (adjacent matches abut rather than
    // merge here: the transaction builder pairs each edit with its
    // before-selection, and undo restores the exact match ranges).
    let before: Vec<Selection> = ranges
        .iter()
        .map(|range| Selection {
            anchor: range.start,
            head: range.end,
        })
        .collect();
    let replacements = matches.len();
    let outcome = replace_ranges(buffer, &ranges, &texts, before)?;
    Ok(ReplaceOutcome {
        outcome,
        replacements,
    })
}

/// Replaces the first occurrence of `pattern` at or after `from_char`
/// (clamped), wrapping to the first occurrence when `wrap` is set.
/// Returns `None` (buffer untouched) when there is nothing to replace.
///
/// The replacement is applied as a single transaction whose
/// selections-after place a cursor just past the inserted text;
/// callers typically follow up with [`find_next`] on the updated
/// buffer to replace and advance.
pub fn replace_next(
    buffer: &mut Buffer,
    pattern: &str,
    options: &FindOptions,
    replacement: &str,
    from_char: usize,
    wrap: bool,
) -> Result<Option<ReplaceOutcome>, FindError> {
    let Some(found) = find_next(buffer, pattern, options, from_char, wrap)? else {
        return Ok(None);
    };
    Ok(Some(replace_matches(
        buffer,
        std::slice::from_ref(&found),
        pattern,
        options,
        replacement,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn ranges(matches: &[FindMatch]) -> Vec<(usize, usize)> {
        matches.iter().map(|m| (m.start(), m.end())).collect()
    }

    fn sel_ranges(set: &SelectionSet) -> Vec<(usize, usize)> {
        set.as_slice()
            .iter()
            .map(|s| (s.start(), s.end()))
            .collect()
    }

    fn cursors(set: &SelectionSet) -> Vec<usize> {
        set.as_slice()
            .iter()
            .map(|s| {
                assert_eq!(s.anchor, s.head, "expected collapsed cursors");
                s.head
            })
            .collect()
    }

    fn options() -> FindOptions {
        FindOptions::default()
    }

    fn insensitive() -> FindOptions {
        FindOptions::default().with_case_sensitive(false)
    }

    fn whole_word() -> FindOptions {
        FindOptions::default().with_whole_word(true)
    }

    /// Collects matches with a forced small window (and proportionally
    /// small regex overlap) to exercise multi-window scanning on tiny
    /// inputs.
    fn find_all_small_window(
        text: &str,
        pattern: &str,
        options: &FindOptions,
        window_chars: usize,
    ) -> Result<Vec<(usize, usize)>, FindError> {
        let buffer = Buffer::from_text(text);
        let query = CompiledQuery::compile(pattern, options)?;
        let mut iter =
            FindIterator::new_at(&buffer, query, 0, window_chars, (window_chars / 4).max(1));
        let mut found = Vec::new();
        while let Some(m) = iter.next_match() {
            found.push((m.start(), m.end()));
        }
        Ok(found)
    }

    fn find_all_ranges(text: &str, pattern: &str, options: &FindOptions) -> Vec<(usize, usize)> {
        let buffer = Buffer::from_text(text);
        ranges(&find_all(&buffer, pattern, options).unwrap())
    }

    #[test]
    fn literal_basic_unicode_offsets() {
        // chars: h0 é1 l2 l3 o4 ' '5 h6 e7 l8 l9 o10
        let buffer = Buffer::from_text("héllo hello");
        let found = find_all(&buffer, "hello", &options()).unwrap();
        assert_eq!(ranges(&found), vec![(6, 11)]);
        assert_eq!(found[0].text(&buffer), "hello");
        assert_eq!(
            find_all_ranges("héllo hello", "hé", &options()),
            vec![(0, 2)]
        );
    }

    #[test]
    fn literal_non_overlapping_leftmost() {
        assert_eq!(
            find_all_ranges("aaaa", "aa", &options()),
            vec![(0, 2), (2, 4)]
        );
        assert_eq!(find_all_ranges("aaa", "aa", &options()), vec![(0, 2)]);
        assert_eq!(find_all_ranges("ababab", "abab", &options()), vec![(0, 4)]);
    }

    #[test]
    fn literal_multiline_needle_and_edges() {
        assert_eq!(
            find_all_ranges("ab\ncd\nab", "b\nc", &options()),
            vec![(1, 4)]
        );
        assert_eq!(find_all_ranges("", "a", &options()), vec![]);
        assert_eq!(find_all_ranges("ab", "abc", &options()), vec![]);
        assert_eq!(find_all_ranges("ab", "ab", &options()), vec![(0, 2)]);
        assert_eq!(find_all_ranges("ab", "b", &options()), vec![(1, 2)]);
    }

    #[test]
    fn case_insensitive_literal() {
        assert_eq!(
            find_all_ranges("Hello HELLO hello", "hello", &options()),
            vec![(12, 17)]
        );
        assert_eq!(
            find_all_ranges("Hello HELLO hello", "hello", &insensitive()),
            vec![(0, 5), (6, 11), (12, 17)]
        );
        assert_eq!(
            find_all_ranges("ÉCOLE école", "école", &insensitive()),
            vec![(0, 5), (6, 11)]
        );
    }

    #[test]
    fn case_insensitive_unicode_expansion_keeps_char_offsets() {
        // U+0130 lowercases to two chars ("i" + combining dot above);
        // both directions must report exact original char ranges.
        assert_eq!(
            find_all_ranges("\u{130}", "i\u{307}", &insensitive()),
            vec![(0, 1)]
        );
        assert_eq!(
            find_all_ranges("i\u{307}x", "\u{130}", &insensitive()),
            vec![(0, 2)]
        );
    }

    #[test]
    fn whole_word_boundaries() {
        assert_eq!(
            find_all_ranges("cat scatter cat _cat cat_", "cat", &whole_word()),
            vec![(0, 3), (12, 15)]
        );
        // Non-whole-word finds every occurrence, for contrast.
        assert_eq!(
            find_all_ranges("cat scatter cat _cat cat_", "cat", &options()),
            vec![(0, 3), (5, 8), (12, 15), (17, 20), (21, 24)]
        );
        // Unicode letters are word chars; buffer edges are boundaries.
        assert_eq!(find_all_ranges("aé é", "é", &whole_word()), vec![(3, 4)]);
        // Punctuation neighbours are boundaries.
        assert_eq!(
            find_all_ranges("(cat),cat.", "cat", &whole_word()),
            vec![(1, 4), (6, 9)]
        );
    }

    #[test]
    fn regex_basic_and_line_anchors() {
        let text = "a1\n22 b333\n4";
        let regex_options = || FindOptions::default().with_regex(true);
        assert_eq!(
            find_all_ranges(text, "[0-9]+", &regex_options()),
            vec![(1, 2), (3, 5), (7, 10), (11, 12)]
        );
        assert_eq!(
            find_all_ranges(text, "^[0-9]+", &regex_options()),
            vec![(3, 5), (11, 12)]
        );
        assert_eq!(
            find_all_ranges(text, "[0-9]+$", &regex_options()),
            vec![(1, 2), (7, 10), (11, 12)]
        );
        // Cross-line pattern within a window.
        assert_eq!(
            find_all_ranges("foo\nbar", r"foo\nbar", &regex_options()),
            vec![(0, 7)]
        );
        // Whole-word filtering applies to regex matches too.
        let whole_regex = regex_options().with_whole_word(true);
        assert_eq!(
            find_all_ranges("cat scatter", "cat", &whole_regex),
            vec![(0, 3)]
        );
        // Case-insensitive regex.
        let insensitive_regex = regex_options().with_case_sensitive(false);
        assert_eq!(
            find_all_ranges("a1 A1", "a1", &insensitive_regex),
            vec![(0, 2), (3, 5)]
        );
    }

    #[test]
    fn regex_zero_length_matches_advance_by_one_char() {
        let regex_options = FindOptions::default().with_regex(true);
        // Mirrors `Regex::find_iter`: a zero-length match immediately
        // after a non-empty match ending at the same offset is
        // suppressed ((3,3) after "aa" is not reported).
        assert_eq!(
            find_all_ranges("baa", "a*", &regex_options),
            vec![(0, 0), (1, 3)]
        );
        assert_eq!(
            find_all_ranges("ab", "x*", &regex_options),
            vec![(0, 0), (1, 1), (2, 2)]
        );
    }

    #[test]
    fn errors_leave_buffer_untouched() {
        let buffer = Buffer::from_text("abc");
        assert_eq!(
            find_all(&buffer, "", &options()),
            Err(FindError::EmptyQuery)
        );
        assert_eq!(
            find_all(&buffer, "", &FindOptions::default().with_regex(true)),
            Err(FindError::EmptyQuery)
        );
        let regex_options = FindOptions::default().with_regex(true);
        assert!(matches!(
            find_all(&buffer, "(", &regex_options),
            Err(FindError::InvalidRegex(_))
        ));

        let mut buffer = Buffer::from_text("abc");
        let version = buffer.version();
        assert!(matches!(
            replace_all(&mut buffer, "(", &regex_options, "x"),
            Err(FindError::InvalidRegex(_))
        ));
        assert_eq!(buffer.text(), "abc");
        assert_eq!(buffer.version(), version);
        assert_eq!(
            replace_all(&mut buffer, "", &options(), "x"),
            Err(FindError::EmptyQuery)
        );
        assert_eq!(buffer.version(), version);
    }

    #[test]
    fn small_windows_match_whole_buffer_literal_scan() {
        // Misalignment-prone self-overlapping needle across many windows.
        let text = "a".repeat(100);
        let expected: Vec<(usize, usize)> = (0..33).map(|i| (3 * i, 3 * i + 3)).collect();
        assert_eq!(find_all_ranges(&text, "aaa", &options()), expected);
        assert_eq!(
            find_all_small_window(&text, "aaa", &options(), 7).unwrap(),
            expected
        );
        assert_eq!(
            find_all_small_window(&text, "aaa", &options(), 3).unwrap(),
            expected
        );

        // Needle longer than the window.
        assert_eq!(
            find_all_small_window("xxfindxxfindxx", "find", &options(), 2).unwrap(),
            vec![(2, 6), (8, 12)]
        );
        // Case-insensitive across windows (needle folded length bounds
        // the overlap; windows of 2 force the rescan path).
        assert_eq!(
            find_all_small_window("aAaaAA", "aa", &insensitive(), 2).unwrap(),
            find_all_ranges("aAaaAA", "aa", &insensitive())
        );
        // Whole-word across windows.
        assert_eq!(
            find_all_small_window("cat scatter cat", "cat", &whole_word(), 4).unwrap(),
            vec![(0, 3), (12, 15)]
        );
    }

    #[test]
    fn small_window_regex_match_touching_end_extends() {
        let regex_options = FindOptions::default().with_regex(true);
        // "a+" spans 10 chars; a 4-char window (overlap 1) can only
        // finish it by extending when the match touches the window end.
        assert_eq!(
            find_all_small_window("aaaaaaaaaa", "a+", &regex_options, 4).unwrap(),
            vec![(0, 10)]
        );
        assert_eq!(
            find_all_ranges("aaaaaaaaaa", "a+", &regex_options),
            vec![(0, 10)]
        );
    }

    #[test]
    fn find_next_and_prev_with_wrap_and_clamping() {
        let buffer = Buffer::from_text("a b a");
        let opts = options();
        let next = |from| find_next(&buffer, "a", &opts, from, false).unwrap();
        let next_wrapped = |from| find_next(&buffer, "a", &opts, from, true).unwrap();
        assert_eq!(next(0).map(|m| (m.start(), m.end())), Some((0, 1)));
        assert_eq!(next(1).map(|m| (m.start(), m.end())), Some((4, 5)));
        assert_eq!(next(4).map(|m| (m.start(), m.end())), Some((4, 5)));
        assert_eq!(next(5), None);
        assert_eq!(next_wrapped(5).map(|m| (m.start(), m.end())), Some((0, 1)));
        assert_eq!(next(99), None);
        assert_eq!(
            next_wrapped(usize::MAX).map(|m| (m.start(), m.end())),
            Some((0, 1))
        );

        let prev = |from| find_prev(&buffer, "a", &opts, from, false).unwrap();
        let prev_wrapped = |from| find_prev(&buffer, "a", &opts, from, true).unwrap();
        assert_eq!(prev(5).map(|m| (m.start(), m.end())), Some((4, 5)));
        assert_eq!(prev(4).map(|m| (m.start(), m.end())), Some((0, 1)));
        assert_eq!(prev(1).map(|m| (m.start(), m.end())), Some((0, 1)));
        assert_eq!(prev(0), None);
        assert_eq!(prev_wrapped(0).map(|m| (m.start(), m.end())), Some((4, 5)));
        assert_eq!(prev(99).map(|m| (m.start(), m.end())), Some((4, 5)));

        let none = Buffer::from_text("bbb");
        assert_eq!(find_next(&none, "a", &opts, 0, true).unwrap(), None);
        assert_eq!(find_prev(&none, "a", &opts, 3, true).unwrap(), None);
    }

    #[test]
    fn select_all_occurrences_into_multi_cursor_typing() {
        let mut buffer = Buffer::from_text("x x  x");
        let selections = select_all_occurrences(&buffer, "x", &options()).unwrap();
        assert_eq!(sel_ranges(&selections), vec![(0, 1), (2, 3), (5, 6)]);
        let outcome = crate::insert_text(&mut buffer, &selections, "yy").unwrap();
        assert_eq!(buffer.text(), "yy yy  yy");
        assert_eq!(cursors(&outcome.selections), vec![2, 5, 9]);

        // Adjacent occurrences merge, per SelectionSet semantics.
        let buffer = Buffer::from_text("aa");
        let selections = select_all_occurrences(&buffer, "a", &options()).unwrap();
        assert_eq!(sel_ranges(&selections), vec![(0, 2)]);
    }

    #[test]
    fn add_next_occurrence_walks_and_wraps() {
        let buffer = Buffer::from_text("cat cat cat");
        let opts = options();
        let one = |start: usize, end: usize| {
            let mut set = SelectionSet::default();
            set.add(Selection {
                anchor: start,
                head: end,
            });
            set
        };

        let set = add_next_occurrence(&buffer, "cat", &opts, &one(0, 3))
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3), (4, 7)]);
        let set = add_next_occurrence(&buffer, "cat", &opts, &set)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3), (4, 7), (8, 11)]);
        assert_eq!(
            add_next_occurrence(&buffer, "cat", &opts, &set).unwrap(),
            None
        );

        // Wrap: only the first occurrence is unselected.
        let mut two = one(4, 7);
        two.add(Selection {
            anchor: 8,
            head: 11,
        });
        let set = add_next_occurrence(&buffer, "cat", &opts, &two)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3), (4, 7), (8, 11)]);
        let _ = set;

        // Seed from a cursor inside the second occurrence: that
        // occurrence is added (merging with the cursor).
        let mut cursor = SelectionSet::default();
        cursor.add(Selection::cursor(5));
        let set = add_next_occurrence(&buffer, "cat", &opts, &cursor)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(4, 7)]);

        // Seed from an empty set and from a cursor before the first match.
        let set = add_next_occurrence(&buffer, "cat", &opts, &SelectionSet::default())
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3)]);

        // No matches.
        let dogs = Buffer::from_text("dog");
        let mut cursor = SelectionSet::default();
        cursor.add(Selection::cursor(0));
        assert_eq!(
            add_next_occurrence(&dogs, "cat", &opts, &cursor).unwrap(),
            None
        );
    }

    #[test]
    fn add_next_adjacent_occurrences_terminate() {
        // "aa" with needle "a": after adding the second occurrence the
        // selections merge into (0,2), which covers both matches, so
        // the next call must report None instead of re-adding forever.
        let buffer = Buffer::from_text("aa");
        let opts = options();
        let mut set = SelectionSet::default();
        set.add(Selection { anchor: 0, head: 1 });
        let set = add_next_occurrence(&buffer, "a", &opts, &set)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 2)]);
        assert_eq!(
            add_next_occurrence(&buffer, "a", &opts, &set).unwrap(),
            None
        );
    }

    #[test]
    fn add_previous_occurrence_walks_and_wraps() {
        let buffer = Buffer::from_text("cat cat cat");
        let opts = options();
        let one = |start: usize, end: usize| {
            let mut set = SelectionSet::default();
            set.add(Selection {
                anchor: start,
                head: end,
            });
            set
        };

        let set = add_previous_occurrence(&buffer, "cat", &opts, &one(8, 11))
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(4, 7), (8, 11)]);
        let set = add_previous_occurrence(&buffer, "cat", &opts, &set)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3), (4, 7), (8, 11)]);
        assert_eq!(
            add_previous_occurrence(&buffer, "cat", &opts, &set).unwrap(),
            None
        );

        // Wrap: only the last occurrence is unselected.
        let set = add_previous_occurrence(&buffer, "cat", &opts, &one(0, 3))
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(0, 3), (8, 11)]);

        // Seed from a cursor inside the second occurrence.
        let mut cursor = SelectionSet::default();
        cursor.add(Selection::cursor(5));
        let set = add_previous_occurrence(&buffer, "cat", &opts, &cursor)
            .unwrap()
            .unwrap();
        assert_eq!(sel_ranges(&set), vec![(4, 7)]);
    }

    #[test]
    fn replace_all_literal_is_one_transaction() {
        let mut buffer = Buffer::from_text("a b a b a");
        let outcome = replace_all(&mut buffer, "a", &options(), "xx").unwrap();
        assert_eq!(buffer.text(), "xx b xx b xx");
        assert_eq!(outcome.replacements, 3);
        assert_eq!(outcome.outcome.transaction.edits().len(), 3);
        assert_eq!(
            sel_ranges(outcome.outcome.transaction.selections_before()),
            vec![(0, 1), (4, 5), (8, 9)]
        );
        assert_eq!(cursors(outcome.selections()), vec![2, 7, 12]);

        let transaction = outcome.outcome.transaction.clone();
        let undo = transaction.clone().inverse();
        undo.apply(&mut buffer);
        assert_eq!(buffer.text(), "a b a b a");
        transaction.apply(&mut buffer);
        assert_eq!(buffer.text(), "xx b xx b xx");
        transaction.apply_inverse(&mut buffer);
        assert_eq!(buffer.text(), "a b a b a");
    }

    #[test]
    fn replace_all_regex_expands_captures() {
        let regex_options = FindOptions::default().with_regex(true);

        let mut buffer = Buffer::from_text("k1 = v22; k3 = v4;");
        let outcome = replace_all(&mut buffer, r"([a-z])([0-9]+)", &regex_options, "$2$1").unwrap();
        assert_eq!(buffer.text(), "1k = 22v; 3k = 4v;");
        assert_eq!(outcome.replacements, 4);

        let mut buffer = Buffer::from_text("abc123 def45");
        replace_all(
            &mut buffer,
            r"(?P<word>[a-z]+)(?P<num>[0-9]+)",
            &regex_options,
            "${num}-${word}",
        )
        .unwrap();
        assert_eq!(buffer.text(), "123-abc 45-def");

        // $$ is a literal dollar; $0 is the whole match.
        let mut buffer = Buffer::from_text("a a");
        replace_all(&mut buffer, "a", &regex_options, "$$1").unwrap();
        assert_eq!(buffer.text(), "$1 $1");
        let mut buffer = Buffer::from_text("a1 b2");
        replace_all(&mut buffer, "[0-9]", &regex_options, "[$0]").unwrap();
        assert_eq!(buffer.text(), "a[1] b[2]");
    }

    #[test]
    fn replace_all_case_and_literal_replacement_rules() {
        let mut buffer = Buffer::from_text("Hello hello HELLO");
        let outcome = replace_all(&mut buffer, "hello", &insensitive(), "hi").unwrap();
        assert_eq!(buffer.text(), "hi hi hi");
        assert_eq!(outcome.replacements, 3);

        // Literal mode never expands $ groups.
        let mut buffer = Buffer::from_text("a a");
        replace_all(&mut buffer, "a", &options(), "$1").unwrap();
        assert_eq!(buffer.text(), "$1 $1");
    }

    #[test]
    fn replace_all_no_match_and_identity_semantics() {
        let mut buffer = Buffer::from_text("abc");
        let version = buffer.version();
        let outcome = replace_all(&mut buffer, "z", &options(), "x").unwrap();
        assert_eq!(outcome.replacements, 0);
        assert!(outcome.outcome.transaction.is_empty());
        assert_eq!(buffer.version(), version);

        // Replacing with the matched text still counts (and records edits).
        let mut buffer = Buffer::from_text("a a");
        let outcome = replace_all(&mut buffer, "a", &options(), "a").unwrap();
        assert_eq!(outcome.replacements, 2);
        assert_eq!(outcome.outcome.transaction.edits().len(), 2);
        assert_eq!(buffer.text(), "a a");
    }

    #[test]
    fn replace_next_replaces_and_respects_wrap() {
        let mut buffer = Buffer::from_text("a a a");
        let outcome = replace_next(&mut buffer, "a", &options(), "X", 2, false)
            .unwrap()
            .unwrap();
        assert_eq!(buffer.text(), "a X a");
        assert_eq!(outcome.replacements, 1);
        assert_eq!(cursors(outcome.selections()), vec![3]);

        assert_eq!(
            replace_next(&mut buffer, "a", &options(), "X", 5, false).unwrap(),
            None
        );
        assert_eq!(buffer.text(), "a X a");

        let outcome = replace_next(&mut buffer, "a", &options(), "X", 5, true)
            .unwrap()
            .unwrap();
        assert_eq!(buffer.text(), "X X a");
        assert_eq!(cursors(outcome.selections()), vec![1]);

        assert_eq!(
            replace_next(&mut buffer, "a", &options(), "X", usize::MAX, false).unwrap(),
            None
        );

        // Regex expansion in replace-next.
        let regex_options = FindOptions::default().with_regex(true);
        let mut buffer = Buffer::from_text("k1 k2");
        replace_next(
            &mut buffer,
            r"([a-z])([0-9])",
            &regex_options,
            "$2$1",
            0,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(buffer.text(), "1k k2");
    }

    #[test]
    fn iterator_yields_same_matches_lazily() {
        let buffer = Buffer::from_text("a a a a");
        let mut iter = find_iter(&buffer, "a", &options()).unwrap();
        assert_eq!(iter.next().unwrap().range, 0..1);
        assert_eq!(iter.next_match().unwrap().range, 2..3);
        let rest: Vec<(usize, usize)> = iter.map(|m| (m.start(), m.end())).collect();
        assert_eq!(rest, vec![(4, 5), (6, 7)]);
        assert_eq!(
            ranges(&find_all(&buffer, "a", &options()).unwrap()),
            vec![(0, 1), (2, 3), (4, 5), (6, 7)]
        );
    }

    #[test]
    fn multi_window_public_scan_over_many_lines() {
        let text = "compute(input);\n".repeat(10_000);
        let buffer = Buffer::from_text(&text);
        let found = find_all(&buffer, "compute", &options()).unwrap();
        assert_eq!(found.len(), 10_000);
        assert_eq!((found[0].start(), found[0].end()), (0, 7));
        // 16 chars per line; last "compute" starts on the final line.
        assert_eq!(found[9_999].start(), 9_999 * 16);
    }

    // --- Property tests ------------------------------------------------

    /// Pieces whose lowercase folding is single-char, so the naive
    /// per-char oracle below coincides with the folded-string matcher.
    fn arb_pieces() -> Gen<&'static str> {
        gens::constant_from(vec![
            "a", "A", "b", "B", " ", "_", "é", "É", "ß", "\n", "1", ".",
        ])
    }

    fn arb_text() -> Gen<String> {
        gens::vec(arb_pieces(), 0..28).map(|pieces| pieces.concat())
    }

    fn arb_needle() -> Gen<String> {
        gens::vec(arb_pieces(), 1..4).map(|pieces| pieces.concat())
    }

    fn arb_replacement() -> Gen<String> {
        gens::vec(gens::constant_from(vec!['x', 'y', ' ', 'é']), 0..5)
            .map(|chars| chars.into_iter().collect())
    }

    /// Independent O(n·m) reference scan on `Vec<char>`: leftmost
    /// non-overlapping candidates, whole-word filtered (a rejected
    /// candidate is skipped past, matching the documented semantics).
    fn naive_literal(
        text: &str,
        needle: &str,
        case_sensitive: bool,
        whole_word: bool,
    ) -> Vec<(usize, usize)> {
        let text_chars: Vec<char> = text.chars().collect();
        let needle_chars: Vec<char> = needle.chars().collect();
        if needle_chars.is_empty() || needle_chars.len() > text_chars.len() {
            return Vec::new();
        }
        let fold_eq = |a: char, b: char| {
            if case_sensitive {
                a == b
            } else {
                a.to_lowercase().eq(b.to_lowercase())
            }
        };
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + needle_chars.len() <= text_chars.len() {
            let candidate =
                (0..needle_chars.len()).all(|k| fold_eq(text_chars[i + k], needle_chars[k]));
            let end = i + needle_chars.len();
            if candidate {
                let boundaries_ok = (i == 0 || !is_word_char(text_chars[i - 1]))
                    && (end == text_chars.len() || !is_word_char(text_chars[end]));
                if !whole_word || boundaries_ok {
                    out.push((i, end));
                }
                i = end;
            } else {
                i += 1;
            }
        }
        out
    }

    fn merge_touching(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        merged
    }

    #[test]
    fn literal_matches_naive_reference_across_windows() {
        property(
            gens::tuple((arb_text(), arb_needle(), gens::bool(), gens::bool())),
            |_cx, (text, needle, case_sensitive, whole_word): (String, String, bool, bool)| {
                let options = FindOptions::default()
                    .with_case_sensitive(case_sensitive)
                    .with_whole_word(whole_word);
                let expected = naive_literal(&text, &needle, case_sensitive, whole_word);
                let buffer = Buffer::from_text(&text);
                prop_assert_eq!(
                    ranges(&find_all(&buffer, &needle, &options).unwrap()),
                    expected.clone()
                );
                prop_assert_eq!(
                    find_all_small_window(&text, &needle, &options, 3).unwrap(),
                    expected.clone()
                );
                prop_assert_eq!(
                    find_all_small_window(&text, &needle, &options, 8).unwrap(),
                    expected
                );
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn replace_all_literal_matches_str_replace_and_undoes() {
        property(
            gens::tuple((arb_text(), arb_needle(), arb_replacement())),
            |_cx, (text, needle, replacement): (String, String, String)| {
                assume!(!needle.is_empty());
                let mut buffer = Buffer::from_text(&text);
                let outcome = replace_all(&mut buffer, &needle, &options(), &replacement).unwrap();
                prop_assert_eq!(buffer.text(), text.replace(&needle, &replacement));
                prop_assert_eq!(outcome.replacements, text.matches(&needle).count());
                prop_assert_eq!(
                    outcome.outcome.transaction.edits().len(),
                    text.matches(&needle).count()
                );

                let mut undone = Buffer::from_text(&buffer.text());
                outcome.outcome.transaction.apply_inverse(&mut undone);
                prop_assert_eq!(undone.text(), text.clone());

                let mut redone = Buffer::from_text(&text);
                outcome.outcome.transaction.apply(&mut redone);
                prop_assert_eq!(redone.text(), buffer.text());
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn regex_matches_crate_oracle_on_small_texts() {
        let text_gen = gens::vec(
            gens::constant_from(vec!["a", "b", "A", "1", " ", "\n", "é"]),
            0..24,
        )
        .map(|pieces| pieces.concat());
        property(
            gens::tuple((text_gen, gens::usize_range(0..=5), gens::bool())),
            |_cx, (text, pattern_index, case_sensitive): (String, usize, bool)| {
                let pattern = ["a+", "[ab]+", "^a", "b$", "a|b", "[0-9]*"][pattern_index];
                let options = FindOptions::default()
                    .with_regex(true)
                    .with_case_sensitive(case_sensitive);
                let oracle = build_regex(pattern, case_sensitive).unwrap();
                let expected: Vec<(usize, usize)> = oracle
                    .find_iter(&text)
                    .map(|m| {
                        let start = text[..m.start()].chars().count();
                        let end = start + text[m.start()..m.end()].chars().count();
                        (start, end)
                    })
                    .collect();
                let buffer = Buffer::from_text(&text);
                prop_assert_eq!(
                    ranges(&find_all(&buffer, pattern, &options).unwrap()),
                    expected
                );

                // Small windows: matches must stay ordered, non-overlapping
                // and in bounds (exact equivalence is bounded by the regex
                // overlap; see module docs).
                let small = find_all_small_window(&text, pattern, &options, 4).unwrap();
                let len_chars = text.chars().count();
                for (s, e) in &small {
                    prop_assert!(s <= e && *e <= len_chars);
                }
                for window in small.windows(2) {
                    prop_assert!(window[0].1 <= window[1].0);
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn add_next_cycles_through_all_occurrences() {
        property(arb_text(), |_cx, text: String| {
            let buffer = Buffer::from_text(&text);
            let all = find_all(&buffer, "a", &options()).unwrap();
            assume!(!all.is_empty());
            let mut current = SelectionSet::default();
            current.add(Selection {
                anchor: all[0].start(),
                head: all[0].end(),
            });
            let mut steps = 0usize;
            while let Some(set) = add_next_occurrence(&buffer, "a", &options(), &current).unwrap() {
                current = set;
                steps += 1;
                prop_assert!(
                    steps <= all.len(),
                    "add_next must terminate within match count"
                );
            }
            prop_assert_eq!(sel_ranges(&current), merge_touching(ranges(&all)));
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn find_results_are_valid_ranges() {
        property(
            gens::tuple((arb_text(), arb_needle())),
            |_cx, (text, needle): (String, String)| {
                for regex_mode in [false, true] {
                    let options = FindOptions::default().with_regex(regex_mode);
                    let buffer = Buffer::from_text(&text);
                    let Ok(found) = find_all(&buffer, &needle, &options) else {
                        continue; // needle-as-regex may not compile; error path is covered elsewhere
                    };
                    let len_chars = text.chars().count();
                    for found_match in &found {
                        prop_assert!(found_match.start() <= found_match.end());
                        prop_assert!(found_match.end() <= len_chars);
                    }
                    for window in found.windows(2) {
                        prop_assert!(window[0].end() <= window[1].start());
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
