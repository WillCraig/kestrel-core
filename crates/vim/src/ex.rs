//! `:` ex commands: parsing and execution for the common set
//! (`:w`, `:q`, `:wq`/`:x`, `:e`, `:bd[elete][!] [name]` (#532),
//! `:s///` with flags, `:<line>`, `:noh`,
//! `:d`, `:j`/`:join`, `:>`/`:<`, `:p`/`:print` (#629),
//! `:g`/`:v` with pure-ex inner commands, and `:normal` parsing —
//! `:normal` and `:g` with a `:normal` inner run in the VimState replay
//! layer, which feeds keys; [`execute_ex`] reports those as E492).
//!
//! Execution is split from I/O the way the rest of the engine is:
//! [`execute_ex`] transforms the buffer text/cursor and the
//! [`SearchState`], and returns [`ExEffect`]s for the shell to perform
//! (write the file, quit, open a file). Errors come back as messages
//! in Vim's `E###:` format instead of panicking, so the status bar can
//! show them verbatim.
//!
//! Addresses: `%`, `:n`, `:$`, `:.`, relative `:+n`/`:-n` and chained
//! offsets (`:2+3`), ranges `a,b`, offsets on either end
//! (`:.,$s`, `:1,2+1s`), mark addresses (`'a`, `` `a ``,
//! `'<,'>`, `''`) resolved against [`ExContext::marks`] (an unset
//! mark reports `E20: Mark not set`), and pattern addresses
//! (`:/pat/`, `:?pat?`, #421): the next line literally after (resp.
//! before) the cursor line matching the Vim regex — the cursor
//! line itself is only reached by wrapping (`wrapscan`), failing
//! which the search reports `E385`/`E384` (or `E486` after a full
//! wrap). Pattern addresses honour `ignorecase`/`smartcase` and
//! set the search pattern, like Vim.
//!
//! `:s` details ([`SubFlags`]): `g` all matches per line (default: first
//! per line), `i` ignore case / `I` case-sensitive (overriding
//! `ignorecase`), `e` silent when the pattern is not found, `n` report
//! the count without changing text, `p` print replaced lines into the
//! outcome message, `c` confirm each match through the caller's
//! confirmer (the replay engine supplies a scripted one; the shell
//! prompts), leading `&` (first flag character only) merges the
//! previous substitution's flags under any flags typed after it.
//! Replacement: `&`/`\0` whole match, `\1`–`\9` groups,
//! `\u`/`\l` next-char case, `\U`/`\L`…`\E` region case, `\r` newline,
//! `\n` NUL (as in Vim), `\&` literal `&`, `\\` literal backslash,
//! `~` the previous replacement (spliced in as template text; in
//! the pattern it matches that text literally, magic-dependent
//! and never inside `[...]`; `\~` is a literal tilde in magic
//! mode).
//! An empty pattern reuses the last search pattern; bare `:s` repeats
//! the last substitution (the caller keeps it in
//! [`ExContext::last_substitute`]). A side effect matches Vim: `:s`
//! sets the search pattern (and highlight) to its pattern.
//!
//! `:set` is intentionally *not* parsed here — options are issue
//! #96's config layer; it currently reports as an unknown command.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::ex::{execute_ex, parse_ex, ExContext};
//! use kestrel_vim::search::SearchState;
//!
//! let mut search = SearchState::default();
//! let cmd = parse_ex(":%s/foo/qux/g").unwrap();
//! let ctx = ExContext { filename: None, modified: false, last_substitute: None, marks: &[], shiftwidth: 8 };
//! let out = execute_ex("foo bar foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
//! assert_eq!(out.text, "qux bar qux");
//! assert_eq!(out.substituted, 2);
//! ```

use crate::register::{splice, RegisterName};
use crate::search::{
    case_sensitivity, compile_with_case, CaseSensitivity, SearchDirection, SearchState,
};
use crate::text::*;

/// A line address expression: a base plus a signed offset, e.g. `2+3`,
/// `$`, `.`, `+1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineExpr {
    /// The base line kind.
    pub base: LineBase,
    /// Signed offset added to the base (in lines).
    pub offset: i64,
}

/// The anchor of a [`LineExpr`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineBase {
    /// Absolute 1-based line number.
    Absolute(u32),
    /// `$` — the last line.
    Dollar,
    /// `.` — the cursor line.
    Dot,
    /// `'a` / `` `a `` — the line of mark `a` (the two spellings are
    /// equivalent as ex addresses; `'<`/`'>` are the visual marks
    /// and `''` the context mark).
    Mark(char),
    /// `/pat/` or `?pat?` (#421) — the next line matching `pat`
    /// strictly after (resp. before) the cursor line, wrapping
    /// back to the cursor line only when `wrapscan` allows it.
    /// An empty pattern reuses the last search pattern.
    Pattern {
        /// The Vim-regex pattern as typed, with the address
        /// delimiter already unescaped (`\/` → `/`).
        pattern: String,
        /// `?pat?` searches backward; `/pat/` forward.
        backward: bool,
    },
}

impl LineExpr {
    /// Resolves to a 0-based line index, clamped into the buffer.
    /// `mark_lines` maps mark names to 0-based line indices; a mark
    /// absent from it resolves to the cursor line here — callers
    /// that must report `E20: Mark not set` check
    /// [`LineExpr::missing_mark`] first.
    pub fn resolve(
        &self,
        cursor_line: usize,
        line_count: usize,
        mark_lines: &[(char, usize)],
    ) -> usize {
        let last = line_count.saturating_sub(1);
        let base: i64 = match self.base {
            LineBase::Absolute(n) => (n.saturating_sub(1)) as i64,
            LineBase::Dollar => last as i64,
            LineBase::Dot => cursor_line.min(last) as i64,
            LineBase::Mark(ch) => mark_lines
                .iter()
                .find(|(name, _)| *name == ch)
                .map_or(cursor_line.min(last) as i64, |(_, line)| *line as i64),
            // The legacy resolver has no buffer/search to search
            // with; pattern-aware callers use `resolve_range_lines`.
            LineBase::Pattern { .. } => cursor_line.min(last) as i64,
        };
        base.saturating_add(self.offset).clamp(0, last as i64) as usize
    }

    /// The mark name if this expression is based on a mark absent
    /// from `mark_lines`, else `None`.
    pub fn missing_mark(&self, mark_lines: &[(char, usize)]) -> Option<char> {
        match self.base {
            LineBase::Mark(ch) if !mark_lines.iter().any(|(name, _)| *name == ch) => Some(ch),
            _ => None,
        }
    }
}

/// An optional ex address range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressRange {
    /// First address.
    pub start: LineExpr,
    /// Second address (same as `start` for a single address).
    pub end: LineExpr,
}

impl AddressRange {
    /// Resolves to inclusive 0-based `(first, last)` line indices.
    /// Errs with Vim's `E20: Mark not set` when either end names a
    /// mark absent from `mark_lines`, and with
    /// `E493: Backwards range given` when the first address
    /// resolves below the second (Vim 9.1 probed, issue #727 —
    /// ranges are never swapped).
    pub fn resolve(
        &self,
        cursor_line: usize,
        line_count: usize,
        mark_lines: &[(char, usize)],
    ) -> Result<(usize, usize), String> {
        if self.start.missing_mark(mark_lines).is_some()
            || self.end.missing_mark(mark_lines).is_some()
        {
            return Err("E20: Mark not set".into());
        }
        // Backwards detection on signed values (line 0 is the
        // virtual line before the first): the clamped resolver
        // maps both `:1,0` ends onto line 0 and would hide it.
        let signed = |expr: &LineExpr| -> i64 {
            let last = line_count.saturating_sub(1) as i64;
            let base: i64 = match expr.base {
                LineBase::Absolute(n) => n as i64 - 1,
                LineBase::Dollar => last,
                LineBase::Dot => (cursor_line as i64).min(last),
                LineBase::Mark(ch) => mark_lines
                    .iter()
                    .find(|(name, _)| *name == ch)
                    .map_or((cursor_line as i64).min(last), |(_, line)| {
                        (*line as i64).clamp(0, last)
                    }),
                LineBase::Pattern { .. } => (cursor_line as i64).min(last),
            };
            base.saturating_add(expr.offset).clamp(-1, last.max(0))
        };
        if signed(&self.start) > signed(&self.end) {
            return Err("E493: Backwards range given".into());
        }
        let a = self.start.resolve(cursor_line, line_count, mark_lines);
        let b = self.end.resolve(cursor_line, line_count, mark_lines);
        Ok((a, b))
    }
}

/// The haystack pattern matching runs against (issue #644): the
/// buffer text with each CRLF collapsed to LF, so a trailing `\r`
/// reads as line ending (a dos file's `$` anchors right after the
/// last content char) while genuine `\n`s — which patterns may span
/// via `\n` — stay in place. Line numbering is unaffected (same
/// `\n` count), so a match's line in the haystack is its line in
/// the buffer.
fn pattern_haystack(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// 0-based line index of every match start of `re` in `haystack`,
/// in order (issue #644). `line_count` clamps a final empty match
/// at EOF onto the last line.
///
/// The scan is overlapping (issue #743): `find_iter` resumes at the
/// previous match's end, so a match starting *inside* a multi-line
/// match is never seen — Vim's `:g/a\na/` on `a\na\na` marks both
/// start lines. Instead, after a match the search resumes just
/// past the first `\n` inside it (or at its end when it contains
/// none, or one char past an empty match): starts before that
/// `\n` share the recorded match's line, and no later-line start
/// can hide before the resume point, so the recorded lines are
/// exactly the lines some match starts on, in order.
fn match_start_lines(re: &regex::Regex, haystack: &str, line_count: usize) -> Vec<usize> {
    let last = line_count.saturating_sub(1);
    let mut starts = Vec::new();
    let mut pos = 0usize;
    // Newline count up to `counted_to` bytes, kept incrementally so
    // the scan stays linear instead of recounting from byte 0 per
    // match. Match starts are non-decreasing, so this never rewinds.
    let mut counted_to = 0usize;
    let mut line = 0usize;
    while pos <= haystack.len() {
        let Some(m) = re.find_at(haystack, pos) else {
            break;
        };
        line += haystack[counted_to..m.start()]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        counted_to = m.start();
        starts.push(line.min(last));
        pos = if m.start() == m.end() {
            // Empty match: step one char past it (as `find_iter`
            // does) so the scan always makes progress.
            match haystack[m.end()..].chars().next() {
                Some(ch) => m.end() + ch.len_utf8(),
                None => break,
            }
        } else {
            match haystack[m.start()..m.end()].find('\n') {
                Some(nl) => m.start() + nl + 1,
                None => m.end(),
            }
        };
    }
    starts
}

/// The buffer's lines without terminators, for pattern addresses.
fn buffer_lines(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    line_ranges(&chars)
        .iter()
        .map(|&(ls, le)| chars[ls..le].iter().collect())
        .collect()
}

/// Resolves one pattern address (`/pat/` forward, `?pat?` backward)
/// to a 0-based line index (Vim 9.1 probed, #421): the first line
/// *strictly after* (resp. before) the cursor line matching the
/// pattern — a match on the cursor line itself is only found by
/// wrapping (`wrapscan`), which may land back on the cursor line.
/// Honours `ignorecase`/`smartcase` via the search options, and on
/// success sets the search pattern (and direction), as Vim does.
/// No match reports `E486` after a full wrap, or `E385`/`E384`
/// ("Search hit BOTTOM/TOP") when `wrapscan` is off.
///
/// Matching runs over the whole buffer (issue #644), so patterns
/// containing `\n` match across lines and resolve to the line the
/// match starts on; see [`pattern_haystack`].
fn pattern_address_line(
    pattern: &str,
    backward: bool,
    cursor_line: usize,
    text: &str,
    line_count: usize,
    search: &mut SearchState,
) -> Result<usize, String> {
    let effective = if pattern.is_empty() {
        search.pattern().to_string()
    } else {
        pattern.to_string()
    };
    if effective.is_empty() {
        return Err("E35: No previous regular expression".into());
    }
    let cursor_line = cursor_line.min(line_count.saturating_sub(1));
    let (found, wrapscan) = {
        let options = search.options();
        let case = case_sensitivity(&effective, &options);
        let re = compile_with_case(&effective, case)?;
        let wrapscan = options.wrapscan;
        // Match starts in document order (lines non-decreasing), so
        // the per-line strictly-after/before scan and its wrap are
        // `find`/`rfind` over the start lines (issue #644).
        let starts = match_start_lines(&re, &pattern_haystack(text), line_count);
        let found = if backward {
            starts
                .iter()
                .rev()
                .copied()
                .find(|&li| li < cursor_line)
                .or_else(|| {
                    wrapscan
                        .then(|| starts.iter().rev().copied().find(|&li| li >= cursor_line))
                        .flatten()
                })
        } else {
            starts
                .iter()
                .copied()
                .find(|&li| li > cursor_line)
                .or_else(|| {
                    wrapscan
                        .then(|| starts.iter().copied().find(|&li| li <= cursor_line))
                        .flatten()
                })
        };
        (found, wrapscan)
    };
    match found {
        Some(li) => {
            let _ = search.set_pattern(
                &effective,
                if backward {
                    SearchDirection::Backward
                } else {
                    SearchDirection::Forward
                },
            );
            Ok(li)
        }
        None => {
            // Vim stores the pattern in @/ even when it is not
            // found, so a following empty pattern reuses it
            // (issue #599).
            let _ = search.set_pattern(
                &effective,
                if backward {
                    SearchDirection::Backward
                } else {
                    SearchDirection::Forward
                },
            );
            Err(if wrapscan {
                format!("E486: Pattern not found: {effective}")
            } else if backward {
                format!("E384: Search hit TOP without match for: {effective}")
            } else {
                format!("E385: Search hit BOTTOM without match for: {effective}")
            })
        }
    }
}

/// Resolves one address expression against the buffer lines,
/// pattern-aware (see [`pattern_address_line`]). Pattern bases
/// clamp their offsets into the buffer (Vim-probed: even with a
/// command, `:/pat/+999d` deletes the last line). Non-pattern
/// bases are checked instead of clamped (issue #598): a result
/// below line 0 — 1-based line 0 itself is legal and means the
/// first line — is always `E16`, and overflow above the last
/// line is `E16` too unless `clamp_overflow` (no production
/// caller clamps any more: bare goto overflow is E16 in Vim,
/// issue #727).
fn resolve_expr_aware(
    expr: &LineExpr,
    cursor_line: usize,
    text: &str,
    lines: &[String],
    mark_lines: &[(char, usize)],
    search: &mut SearchState,
    clamp_overflow: bool,
) -> Result<usize, String> {
    Ok(resolve_expr_signed(
        expr,
        cursor_line,
        text,
        lines,
        mark_lines,
        search,
        clamp_overflow,
    )?
    .max(0) as usize)
}

/// Signed flavour of [`resolve_expr_aware`]: `-1` is Vim's
/// virtual line 0 (before the first line), preserved so range
/// resolution can tell `:1,0` (backwards, E493) from `:0,0`
/// (legal, the first line) instead of clamping both ends to 0
/// first (issue #727). Pattern bases clamp into the buffer as
/// before, so they never produce `-1`.
#[allow(clippy::too_many_arguments)]
fn resolve_expr_signed(
    expr: &LineExpr,
    cursor_line: usize,
    text: &str,
    lines: &[String],
    mark_lines: &[(char, usize)],
    search: &mut SearchState,
    clamp_overflow: bool,
) -> Result<i64, String> {
    match &expr.base {
        LineBase::Pattern { pattern, backward } => {
            let line =
                pattern_address_line(pattern, *backward, cursor_line, text, lines.len(), search)?;
            let last = lines.len().saturating_sub(1);
            Ok((line as i64)
                .saturating_add(expr.offset)
                .clamp(0, last as i64))
        }
        _ => {
            if expr.missing_mark(mark_lines).is_some() {
                return Err("E20: Mark not set".into());
            }
            resolve_nonpattern_checked(expr, cursor_line, lines.len(), mark_lines, clamp_overflow)
        }
    }
}

/// Checked resolution of a non-pattern address (issue #598).
/// The arithmetic is 1-based in spirit: base and offset combine
/// into a 0-based value where `-1` is Vim's legal line 0 (the
/// first line); anything below that, or above the last line
/// when `clamp_overflow` is false, is `E16: Invalid range`.
/// Mark bases are clamped into the buffer first (a stale mark
/// past EOF resolves to the last line until marks track edits,
/// issue #575), then the offset is checked like any other.
fn resolve_nonpattern_checked(
    expr: &LineExpr,
    cursor_line: usize,
    line_count: usize,
    mark_lines: &[(char, usize)],
    clamp_overflow: bool,
) -> Result<i64, String> {
    let last = line_count.saturating_sub(1) as i64;
    let base: i64 = match expr.base {
        LineBase::Absolute(n) => n as i64 - 1,
        LineBase::Dollar => last,
        LineBase::Dot => (cursor_line as i64).min(last),
        LineBase::Mark(ch) => mark_lines
            .iter()
            .find(|(name, _)| *name == ch)
            .map_or((cursor_line as i64).min(last), |(_, line)| {
                (*line as i64).clamp(0, last)
            }),
        // Pattern bases are handled by the caller.
        LineBase::Pattern { .. } => (cursor_line as i64).min(last),
    };
    let value = base.saturating_add(expr.offset);
    if value < -1 {
        return Err("E16: Invalid range".into());
    }
    if value > last {
        return if clamp_overflow {
            Ok(last.max(0))
        } else {
            Err("E16: Invalid range".into())
        };
    }
    Ok(value)
}

/// Resolves a range pattern-aware. Both ends search independently
/// from the cursor line (Vim-probed: in `:/aa/,/bb/` the second
/// address does not start from the first address's line). A
/// backwards pair (`first > last` after resolution, whatever the
/// address flavour) is `E493: Backwards range given` and the
/// command does not run — Vim 9.1 probed directly (issue #727;
/// the earlier auto-swap claim of #599 does not survive a real
/// Vim probe: `:6,2d` and `:/ff/,/bb/d` both E493 untouched).
/// Ranges always resolve in command context: out-of-buffer
/// non-pattern addresses are E16 (issue #598), never clamped.
fn resolve_range_aware(
    range: &AddressRange,
    cursor_line: usize,
    text: &str,
    lines: &[String],
    mark_lines: &[(char, usize)],
    search: &mut SearchState,
) -> Result<(usize, usize), String> {
    // Signed comparison: line 0 is the virtual line before the
    // first, so `:1,0` is backwards while `:0,0` / `:0,2` are
    // legal first-line ranges (Vim-probed, issue #727).
    let a = resolve_expr_signed(
        &range.start,
        cursor_line,
        text,
        lines,
        mark_lines,
        search,
        false,
    )?;
    let b = resolve_expr_signed(
        &range.end,
        cursor_line,
        text,
        lines,
        mark_lines,
        search,
        false,
    )?;
    if a > b {
        return Err("E493: Backwards range given".into());
    }
    Ok((a.max(0) as usize, b.max(0) as usize))
}

/// Resolves `range` against `text`/`cursor` (the marks- and
/// pattern-aware form of [`AddressRange::resolve`] used by
/// executors that hold the buffer and search state, including the
/// VimState `:g`/`:normal` layer).
pub(crate) fn resolve_range_lines(
    range: &AddressRange,
    text: &str,
    cursor: usize,
    mark_lines: &[(char, usize)],
    search: &mut SearchState,
) -> Result<(usize, usize), String> {
    let lines = buffer_lines(text);
    let cursor_line = line_of_char(text, cursor);
    resolve_range_aware(range, cursor_line, text, &lines, mark_lines, search)
}

/// Resolves a single address (standalone pattern goto `:/pat/`)
/// against `text`/`cursor`; see [`resolve_range_lines`].
/// `clamp_overflow` selects clamping over command semantics
/// (`E16`, issue #598) for non-pattern bases; pattern bases
/// always clamp their offsets (Vim-probed). Production callers
/// pass `false`: Vim 9.1 reports E16 for an overflowing bare
/// goto and does not move (issue #727); underflow is `E16`
/// either way.
pub(crate) fn resolve_line_lines(
    expr: &LineExpr,
    text: &str,
    cursor: usize,
    mark_lines: &[(char, usize)],
    search: &mut SearchState,
    clamp_overflow: bool,
) -> Result<usize, String> {
    let lines = buffer_lines(text);
    let cursor_line = line_of_char(text, cursor);
    resolve_expr_aware(
        expr,
        cursor_line,
        text,
        &lines,
        mark_lines,
        search,
        clamp_overflow,
    )
}

/// `:s` flag set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubFlags {
    /// `g` — replace every match on each line, not just the first.
    pub global: bool,
    /// `i` — ignore case for this substitution.
    pub ignore_case: bool,
    /// `I` — force case-sensitive (wins over `i` when both appear last;
    /// the parser keeps the *last* of `i`/`I` typed).
    pub case_sensitive: bool,
    /// `c` — confirm each replacement.
    pub confirm: bool,
    /// `e` — no error when the pattern is not found.
    pub suppress_error: bool,
    /// `n` — only print the match count; change nothing.
    pub count_only: bool,
    /// `p` — print the substituted lines.
    pub print_lines: bool,
    /// `&` — reuse the previous substitution's flags. Only valid as
    /// the first flag character; resolved (merged) at execution time
    /// against [`ExContext::last_substitute`], so an executed command
    /// never carries it.
    pub reuse_last: bool,
}

/// A parsed ex command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExCommand {
    /// `:w [file]`, `:write`. An explicit range (`:1,2w`) writes
    /// only those lines (issue #645); `None` is the whole buffer.
    Write {
        /// Optional path argument.
        path: Option<String>,
        /// Explicit address range as typed (resolved at execution).
        range: Option<AddressRange>,
    },
    /// `:q[!]`, `:quit[!]`.
    Quit {
        /// `!` — quit even with unsaved changes.
        force: bool,
    },
    /// `:wq[!]`, and `:x[!]` (`only_if_modified` for `:x`).
    WriteQuit {
        /// `!` — quit even if the write would fail (shell's concern;
        /// carried for the effect).
        force: bool,
        /// `:x` writes only when the buffer was modified.
        only_if_modified: bool,
        /// Optional path argument (`:wq file`).
        path: Option<String>,
        /// Explicit address range as typed (resolved at execution);
        /// `None` writes the whole buffer (issue #645).
        range: Option<AddressRange>,
    },
    /// `:e[!] [file]`, `:edit[!]`.
    Edit {
        /// Optional path (a lone `%` expands to the current file).
        path: Option<String>,
        /// `!` — discard changes without writing.
        force: bool,
    },
    /// `:[range]bd[elete][!] [name]`, `:bd[elete][!] [N]` (#532) —
    /// unload/delete a buffer. Unlike other ex commands the leading
    /// address range names *buffer numbers*, not lines: a single
    /// absolute address is the buffer count (`:2bd`), `N,M`/`%` is a
    /// buffer-number range, and `.`/`$`/offsets are buffer-relative.
    /// `name` is the verbatim buffer-name argument (`:bd foo.txt`,
    /// `:bd 2`, `:bd %`/`#`); resolution (E94/E516/E89) belongs to
    /// the shell, which owns the buffer list.
    BufferDelete {
        /// Leading address range (buffer numbers; see above);
        /// `None` when no address was typed (current buffer, unless
        /// `name` selects another).
        range: Option<AddressRange>,
        /// Optional buffer-name argument, verbatim after trimming
        /// surrounding blanks (further arguments stay in the string;
        /// Vim allows `:bd N1 N2 …`).
        name: Option<String>,
        /// `!` — delete even when the target buffer is modified.
        force: bool,
    },
    /// `:bnext`/`bn[ext]`, `:bprevious`/`bp[revious]`,
    /// `:bfirst`/`bf[irst]`, `:blast`/`bl[ast]` (#739): buffer
    /// navigation. A leading address range is legal Vim (start
    /// from that buffer) but is parsed and dropped — the
    /// shell-facing tab commands have no addressed channel yet;
    /// `:buffer N` covers addressed switching.
    BufferNext,
    /// See [`ExCommand::BufferNext`].
    BufferPrevious,
    /// See [`ExCommand::BufferNext`].
    BufferFirst,
    /// See [`ExCommand::BufferNext`].
    BufferLast,
    /// `:buffer {name}` / `:b{uffer} {name}` (#739): like
    /// [`ExCommand::BufferDelete`], the leading address is a
    /// buffer number/range carried verbatim for the shell to
    /// resolve against its buffer list, and `name` is the
    /// verbatim buffer-name argument; both `None` means the
    /// current buffer.
    BufferSwitch {
        /// Leading buffer-number address range, if typed.
        range: Option<AddressRange>,
        /// Optional buffer-name argument, verbatim.
        name: Option<String>,
        /// `!` was given.
        force: bool,
    },
    /// `:split [file]` / `:sp[lit]`, `:vsplit [file]` /
    /// `:vs[plit]` (#739).
    Split {
        /// `:vsplit` when true, `:split` when false.
        vertical: bool,
        /// Optional file to open in the new split.
        path: Option<String>,
    },
    /// `:close` / `clo[se]` (#739).
    WindowClose,
    /// `:only` / `on[ly]` (#739).
    WindowOnly,
    /// `:tabnext` / `tabn[ext]` (#739): routed to the same
    /// buffer-tab command `gt` emits. A typed tab number/range
    /// is rejected with E481 by the parser (like `:split`).
    TabNext,
    /// `:tabprevious` / `tabp[revious]` (#739). See
    /// [`ExCommand::TabNext`].
    TabPrevious,
    /// `:tabfirst` / `tabf[irst]` (#739). See
    /// [`ExCommand::TabNext`].
    TabFirst,
    /// `:tablast` / `tabl[ast]` (#739). See
    /// [`ExCommand::TabNext`].
    TabLast,
    /// `:s/pat/repl/flags`, with optional address range.
    Substitute {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// The pattern (empty = last search pattern).
        pattern: String,
        /// The replacement template (see module docs).
        replacement: String,
        /// Flags after the last delimiter.
        flags: SubFlags,
        /// Bare `:s` with no delimiter: repeat the last substitution.
        repeat_last: bool,
    },
    /// `:d`, `:{range}d`, `:d {register}` — delete whole lines.
    /// Execution reports the deleted linewise text (and register)
    /// in [`ExOutcome::deleted`] for the caller to store.
    Delete {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// Register named after the command (`:d a`, `:d "a`);
        /// `None` routes like an unnamed large delete.
        register: Option<RegisterName>,
    },
    /// `:m[ove] {address}` — move whole lines to after the address.
    Move {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// Destination address (lines land after it).
        dest: LineExpr,
    },
    /// `:t[copy] {address}`, `:co[py] {address}` — copy whole
    /// lines to after the address.
    Copy {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// Destination address (copies land after it).
        dest: LineExpr,
    },
    /// `:y[ank] [register]` — yank whole lines linewise without
    /// changing the text. Execution reports the yanked text in
    /// [`ExOutcome::yanked`] for the caller to store.
    Yank {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// Register named after the command (`:y a`).
        register: Option<RegisterName>,
    },
    /// `:j[oin][!]` — join the range lines into one (#629). The
    /// default range is the cursor line and the next one; a single
    /// address likewise takes that line and the next. `!` joins the
    /// lines verbatim (no leading-blank trim, no inserted space);
    /// without it, leading blanks of each joined line are dropped
    /// and a space is inserted between lines (two after a sentence
    /// end, Vim's default `'joinspaces'`).
    Join {
        /// Address range; `None` joins the cursor line and next.
        range: Option<AddressRange>,
        /// `!` — concatenate lines exactly as written.
        force: bool,
    },
    /// `:>` / `:<` — shift the range lines right/left by
    /// `shiftwidth` columns per step (#629), like the `>>`/`<<`
    /// operators. A doubled word (`:>>`, `:> >`) shifts `times`
    /// steps (the run length as typed).
    Shift {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// `true` for `:>`, `false` for `:<`.
        right: bool,
        /// How many shift steps were typed (`>>` = 2).
        times: usize,
    },
    /// `:p[rint] [count]` — print the range lines as the outcome
    /// message (#629). With a `count`, that many lines are printed
    /// starting at the range's last line instead of the range.
    Print {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// Optional positive line count after the command word.
        count: Option<usize>,
    },
    /// `:g/pat/cmd`, `:v/pat/cmd` (and `:g!/pat/cmd`): run `cmd`
    /// on every matching (or, when `invert`, non-matching) line
    /// inside `range` (whole buffer when `None`).
    Global {
        /// Restricting address range.
        range: Option<AddressRange>,
        /// The pattern (empty = last search pattern).
        pattern: String,
        /// `:v` / `:g!` — select non-matching lines.
        invert: bool,
        /// The command to run per selected line (empty = print).
        cmd: String,
    },
    /// `:normal {keys}` — execute `keys` as Normal-mode input on
    /// each line of `range`. Parsed here, executed by the
    /// `VimState` replay layer ([`execute_ex`] reports it as
    /// unknown, like `:set`).
    Normal {
        /// Address range; `None` means the cursor line.
        range: Option<AddressRange>,
        /// The keystrokes, verbatim after the command name.
        keys: String,
    },
    /// `:<line>` (also `:$`, `:.`, `:+n` …): go to a line.
    GotoLine(LineExpr),
    /// `:noh[l[s[e[arch]]]]`.
    NoHighlight,
    /// Anything else (including `:set`, owned by #96): the executor
    /// reports `E492: Not an editor command: <name>`.
    Unknown {
        /// The command name as typed.
        name: String,
    },
}

/// Parses one ex command line (with or without the leading `:`).
/// Returns `Err(message)` for malformed input (bad address, bad `:s`
/// flags, unterminated substitute).
pub fn parse_ex(input: &str) -> Result<ExCommand, String> {
    let s = input.trim().strip_prefix(':').unwrap_or(input.trim());
    let (range, rest) = parse_address_range(s)?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        // Bare address: goto. `%` alone goes to the last line.
        return Ok(match range {
            Some(r) => ExCommand::GotoLine(r.end),
            None => ExCommand::GotoLine(LineExpr {
                base: LineBase::Dot,
                offset: 0,
            }),
        });
    }
    // `:>` / `:<` have no alphabetic command word: intercept them
    // here, or `split_command_name` yields an empty name and the
    // command falls through to Unknown/E492 (#629).
    if rest.starts_with('>') || rest.starts_with('<') {
        return parse_shift(range, rest);
    }
    let (name, args) = split_command_name(rest);
    let (name, force) = match name.strip_suffix('!') {
        Some(n) => (n, true),
        None => (name, false),
    };
    let raw_args = args;
    let args = args.trim();
    Ok(match name {
        "w" | "write" => ExCommand::Write {
            path: nonempty(args),
            range,
        },
        "q" | "quit" => {
            // Vim E481 (issue #645): :quit takes no range.
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::Quit { force }
        }
        "wq" => ExCommand::WriteQuit {
            force,
            only_if_modified: false,
            path: nonempty(args),
            range,
        },
        "x" => ExCommand::WriteQuit {
            force,
            only_if_modified: true,
            path: nonempty(args),
            range,
        },
        "e" | "edit" => {
            // Vim E481 (issue #645): :edit takes no range.
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::Edit {
                path: nonempty(args),
                force,
            }
        }
        // Vim `bd[elete]` truncations (#532, Vim-9.1-probed: `bde`,
        // `bdel`, … all work; bare `b` is `:buffer`, handled
        // elsewhere/unknown here). The leading address range was
        // already consumed by `parse_address_range` — for `:bd` it
        // addresses buffer numbers, not lines, so it is carried
        // verbatim for the shell to resolve against its buffer list.
        "bd" | "bde" | "bdel" | "bdele" | "bdelet" | "bdelete" => ExCommand::BufferDelete {
            range,
            name: nonempty(args),
            force,
        },
        // Buffer/window/tab navigation (#739; Vim-probed
        // progressive abbreviations: every prefix down to the
        // minimum works). Bare `b` is `:buffer`. `:split`/
        // `:close`/`:only`/`:tab*` take no range (E481, like
        // `:quit` above); `:bnext` &co accept a range but drop
        // it (see the variant docs).
        "b" | "bu" | "buf" | "buff" | "buffe" | "buffer" => ExCommand::BufferSwitch {
            range,
            name: nonempty(args),
            force,
        },
        "bn" | "bne" | "bnex" | "bnext" => ExCommand::BufferNext,
        "bp" | "bpr" | "bpre" | "bprev" | "bprevi" | "bprevio" | "bpreviou" | "bprevious" => {
            ExCommand::BufferPrevious
        }
        "bf" | "bfi" | "bfir" | "bfirs" | "bfirst" => ExCommand::BufferFirst,
        "bl" | "bla" | "blas" | "blast" => ExCommand::BufferLast,
        "sp" | "spl" | "spli" | "split" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::Split {
                vertical: false,
                path: nonempty(args),
            }
        }
        "vs" | "vsp" | "vspl" | "vspli" | "vsplit" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::Split {
                vertical: true,
                path: nonempty(args),
            }
        }
        "cl" | "clo" | "clos" | "close" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::WindowClose
        }
        "on" | "onl" | "only" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::WindowOnly
        }
        "tabn" | "tabne" | "tabnex" | "tabnext" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::TabNext
        }
        "tabp" | "tabpr" | "tabpre" | "tabprev" | "tabprevi" | "tabprevio" | "tabpreviou"
        | "tabprevious" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::TabPrevious
        }
        "tabf" | "tabfi" | "tabfir" | "tabfirs" | "tabfirst" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::TabFirst
        }
        "tabl" | "tabla" | "tablas" | "tablast" => {
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::TabLast
        }
        "noh" | "nohl" | "nohls" | "nohlse" | "nohlsearch" => {
            // Vim E481 (issue #645): :noh takes no range — `:2noh`
            // must error instead of silently clearing highlight.
            if range.is_some() {
                return Err("E481: No range allowed".into());
            }
            ExCommand::NoHighlight
        }
        "s" | "substitute" => parse_substitute(range, args)?,
        "d" | "del" | "delete" => parse_delete(range, args)?,
        "m" | "move" => parse_move_copy(range, args, name, true)?,
        "t" | "co" | "copy" => parse_move_copy(range, args, name, false)?,
        "y" | "yank" => ExCommand::Yank {
            range,
            register: parse_register_arg(args)?,
        },
        // `:j[oin][!]` (#629): no argument is allowed.
        "j" | "jo" | "joi" | "join" => {
            if !args.is_empty() {
                return Err(format!("E488: Trailing characters: {args}"));
            }
            ExCommand::Join { range, force }
        }
        // `:p[rint] [count]` (#629).
        "p" | "pr" | "pri" | "prin" | "print" => parse_print(range, args, force)?,
        "g" | "global" => parse_global(range, args, force)?,
        "v" | "vglobal" => parse_global(range, args, true)?,
        "norm" | "normal" => {
            // Blanks after the command name are separator, not
            // keys (probed: `:normal  ix` inserts at column 0);
            // the rest is verbatim, trailing blanks included.
            let keys = raw_args.trim_start();
            if keys.is_empty() {
                return Err("E471: Argument required: normal".into());
            }
            ExCommand::Normal {
                range,
                keys: keys.to_string(),
            }
        }
        other => ExCommand::Unknown {
            name: other.to_string(),
        },
    })
}

fn nonempty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn split_command_name(rest: &str) -> (&str, &str) {
    let end = rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_alphabetic())
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(end);
    if let Some(stripped) = tail.strip_prefix('!') {
        // Re-attach so the caller sees one `!`; simpler: return name
        // with the bang and the remaining args.
        let full = &rest[..end + 1];
        let _ = name;
        return (full, stripped);
    }
    (name, tail)
}

/// Skips ex-address blanks (space/tab), which Vim accepts around
/// addresses, the range comma, and offset signs (issue #643).
fn skip_blanks(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

fn dot_line_expr() -> LineExpr {
    LineExpr {
        base: LineBase::Dot,
        offset: 0,
    }
}

/// Whether what follows can only be a command (or nothing), so a
/// missing comma side may default to `.` (issue #643). The bare
/// `:>`/`:<` shift words count as commands too (#629).
fn command_follows(s: &str) -> bool {
    s.chars()
        .next()
        .is_none_or(|c| c.is_ascii_alphabetic() || matches!(c, '>' | '<'))
}

/// Parses an optional address (or `a,b` / `%`) prefix. Returns the
/// range and the unconsumed remainder. Blanks around the comma are
/// skipped, and a missing comma side defaults to `.` when a command
/// (or the end) follows (issue #643).
fn parse_address_range(s: &str) -> Result<(Option<AddressRange>, &str), String> {
    let s = skip_blanks(s);
    if let Some(rest) = s.strip_prefix('%') {
        return Ok((
            Some(AddressRange {
                start: LineExpr {
                    base: LineBase::Absolute(1),
                    offset: 0,
                },
                end: LineExpr {
                    base: LineBase::Dollar,
                    offset: 0,
                },
            }),
            rest,
        ));
    }
    if let Some(after_comma) = s.strip_prefix(',') {
        let after_comma = skip_blanks(after_comma);
        return match parse_line_expr(after_comma)? {
            (Some(end), rest) => Ok((
                Some(AddressRange {
                    start: dot_line_expr(),
                    end,
                }),
                rest,
            )),
            (None, _) if command_follows(after_comma) => Ok((
                Some(AddressRange {
                    start: dot_line_expr(),
                    end: dot_line_expr(),
                }),
                after_comma,
            )),
            (None, _) => Err("E16: Invalid address".into()),
        };
    }
    let (Some(first), rest1) = parse_line_expr(s)? else {
        return Ok((None, s));
    };
    if let Some(rest2) = skip_blanks(rest1).strip_prefix(',') {
        let rest2 = skip_blanks(rest2);
        return match parse_line_expr(rest2)? {
            (Some(second), rest3) => Ok((
                Some(AddressRange {
                    start: first,
                    end: second,
                }),
                rest3,
            )),
            (None, _) if command_follows(rest2) => Ok((
                Some(AddressRange {
                    start: first,
                    end: dot_line_expr(),
                }),
                rest2,
            )),
            (None, _) => Err("E16: Invalid address".into()),
        };
    }
    Ok((
        Some(AddressRange {
            start: first.clone(),
            end: first,
        }),
        rest1,
    ))
}

/// Whether `c` names a mark in an address or motion (`a`–`z`,
/// `A`–`Z`, `0`–`9`, plus `<`/`>` visual marks and the `'`/`` ` ``
/// context-mark spellings).
pub(crate) fn is_mark_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '<' | '>' | '\'' | '`')
}

/// Parses one `LineExpr` (`12`, `$`, `.`, `+2`, `2-1`, `$-1`, `'a`,
/// `` `a ``, `'<`…).
fn parse_line_expr(s: &str) -> Result<(Option<LineExpr>, &str), String> {
    let (base, mut rest) = match s.chars().next() {
        Some(c) if c.is_ascii_digit() => {
            let digits: usize = s.chars().take_while(|c| c.is_ascii_digit()).count();
            let n: u32 = s[..digits]
                .parse()
                .map_err(|_| "E16: Invalid address".to_string())?;
            // `0` stays 0: as a range address it resolves clamped to
            // the first line (as before), but it is the valid
            // "before the first line" destination for `:m`/`:t`
            // (see `execute_move_copy`).
            (LineBase::Absolute(n), &s[digits..])
        }
        Some('$') => (LineBase::Dollar, &s[1..]),
        Some('.') => (LineBase::Dot, &s[1..]),
        Some('/') => parse_pattern_address(s, false)?,
        Some('?') => parse_pattern_address(s, true)?,
        Some('+') | Some('-') => (LineBase::Dot, s),
        Some('\'') | Some('`') => {
            let mut it = s[1..].chars();
            match it.next() {
                Some(name) if is_mark_name(name) => {
                    (LineBase::Mark(name), &s[1 + name.len_utf8()..])
                }
                _ => return Err("E16: Invalid address".into()),
            }
        }
        _ => return Ok((None, s)),
    };
    let mut offset: i64 = 0;
    loop {
        // Blanks may surround the offset sign and its digits
        // (`:2 + 1d`, issue #643); they are only consumed when a
        // sign actually follows.
        let after_blanks = skip_blanks(rest);
        let bytes = after_blanks.as_bytes();
        match bytes.first().copied() {
            Some(b'+') | Some(b'-') => {
                let sign: i64 = if bytes[0] == b'-' { -1 } else { 1 };
                let after_sign = skip_blanks(&after_blanks[1..]);
                let digits: usize = after_sign
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                let n: i64 = if digits == 0 {
                    1
                } else {
                    after_sign[..digits]
                        .parse()
                        .map_err(|_| "E16: Invalid address".to_string())?
                };
                offset = offset.saturating_add(sign * n);
                rest = &after_sign[digits..];
            }
            _ => break,
        }
    }
    Ok((Some(LineExpr { base, offset }), rest))
}

/// Parses a `/pat/` (forward) or `?pat?` (backward) address starting
/// at the opening delimiter of `s` (#421). A backslash-escaped
/// delimiter is a literal character in the pattern (`\/` → `/`);
/// any other escape sequence passes through untouched for the
/// regex translator (`\?`, `\\`, `\d`, …). An unterminated address
/// reports `E16: Invalid address`.
fn parse_pattern_address(s: &str, backward: bool) -> Result<(LineBase, &str), String> {
    let delim = if backward { '?' } else { '/' };
    let mut pattern = String::new();
    let mut chars = s.char_indices();
    let _ = chars.next(); // opening delimiter
    while let Some((i, ch)) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some((_, escaped)) if escaped == delim => pattern.push(delim),
                Some((_, other)) => {
                    pattern.push('\\');
                    pattern.push(other);
                }
                None => return Err("E16: Invalid address".into()),
            }
        } else if ch == delim {
            return Ok((
                LineBase::Pattern { pattern, backward },
                &s[i + ch.len_utf8()..],
            ));
        } else {
            pattern.push(ch);
        }
    }
    Err("E16: Invalid address".into())
}

fn parse_substitute(range: Option<AddressRange>, args: &str) -> Result<ExCommand, String> {
    let args = args.trim();
    if args.is_empty() {
        return Ok(ExCommand::Substitute {
            range,
            pattern: String::new(),
            replacement: String::new(),
            flags: SubFlags::default(),
            repeat_last: true,
        });
    }
    let mut chars = args.chars();
    let delim = chars.next().unwrap();
    if delim.is_ascii_alphanumeric() || delim == ' ' || delim == '\\' {
        return Err(format!(
            "E146: Regular expressions can only be used with a delimiter: {delim}"
        ));
    }
    let body = &args[delim.len_utf8()..];
    // Split pattern/replacement/flags on unescaped delimiters.
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.peek() {
                Some(&next) if next == delim => {
                    cur.push(delim);
                    it.next();
                }
                _ => {
                    cur.push('\\');
                }
            }
        } else if c == delim {
            parts.push(std::mem::take(&mut cur));
            if parts.len() == 2 {
                break;
            }
        } else {
            cur.push(c);
        }
    }
    let (pattern, replacement, flags_str) = if parts.len() == 2 {
        let flags: String = it.collect();
        (parts[0].clone(), parts[1].clone(), flags)
    } else if parts.len() == 1 {
        // `:s/pat/repl` with no trailing delimiter: the tail (if `it`
        // still has chars) belongs to the replacement.
        let tail: String = it.collect();
        (parts[0].clone(), format!("{cur}{tail}"), String::new())
    } else {
        (cur, String::new(), String::new())
    };
    let mut flags = SubFlags::default();
    for (idx, f) in flags_str.trim().chars().enumerate() {
        match f {
            // `&` reuses the previous substitution's flags and is
            // only valid as the first flag character (Vim rejects
            // `g&`-style placements as trailing characters).
            '&' if idx == 0 => flags.reuse_last = true,
            'g' => flags.global = true,
            'i' => {
                flags.ignore_case = true;
                flags.case_sensitive = false;
            }
            'I' => {
                flags.case_sensitive = true;
                flags.ignore_case = false;
            }
            'c' => flags.confirm = true,
            'e' => flags.suppress_error = true,
            'n' => flags.count_only = true,
            'p' => flags.print_lines = true,
            '#' | 'l' | 'r' => {
                // Accepted Vim flags with no meaning in this layer
                // (`#`/`l` print like `p`; `r` is a legacy no-op here).
                flags.print_lines = true;
            }
            other => return Err(format!("E488: Trailing characters: {other}")),
        }
    }
    Ok(ExCommand::Substitute {
        range,
        pattern,
        replacement,
        flags,
        repeat_last: false,
    })
}

fn parse_delete(range: Option<AddressRange>, args: &str) -> Result<ExCommand, String> {
    Ok(ExCommand::Delete {
        range,
        register: parse_register_arg(args)?,
    })
}

/// Parses the optional register argument of `:d` / `:y` (`a` and
/// `"a` both name the register, probed).
fn parse_register_arg(args: &str) -> Result<Option<RegisterName>, String> {
    let args = args.trim();
    if args.is_empty() {
        return Ok(None);
    }
    let name = args.strip_prefix('"').unwrap_or(args);
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => match RegisterName::from_char(c) {
            Some(reg) => Ok(Some(reg)),
            None => Err(format!("E354: Invalid register name: '{c}'")),
        },
        _ => Err(format!("E488: Trailing characters: {args}")),
    }
}

/// Parses `:m[ove] {address}` / `:t[copy] {address}` bodies: one
/// destination address and nothing else.
fn parse_move_copy(
    range: Option<AddressRange>,
    args: &str,
    name: &str,
    is_move: bool,
) -> Result<ExCommand, String> {
    let args = args.trim();
    if args.is_empty() {
        return Err(format!("E471: Argument required: {name}"));
    }
    let (Some(dest), rest) = parse_line_expr(args)? else {
        return Err("E16: Invalid address".into());
    };
    let rest = rest.trim();
    if !rest.is_empty() {
        return Err(format!("E488: Trailing characters: {rest}"));
    }
    Ok(if is_move {
        ExCommand::Move { range, dest }
    } else {
        ExCommand::Copy { range, dest }
    })
}

/// Parses `:>` / `:<` shift words (#629): a run of the same shift
/// character (blanks may separate them, as in `:> >`), then nothing
/// else. Each character is one shift step, so `:>>` shifts twice.
/// `!` is E477 (Vim-probed); anything else trailing is E488.
fn parse_shift(range: Option<AddressRange>, rest: &str) -> Result<ExCommand, String> {
    let right = rest.starts_with('>');
    let ch = if right { '>' } else { '<' };
    let mut times = 0usize;
    let mut rest = rest;
    loop {
        let after_blanks = skip_blanks(rest);
        match after_blanks.strip_prefix(ch) {
            Some(stripped) => {
                times += 1;
                rest = stripped;
            }
            None => {
                rest = after_blanks;
                break;
            }
        }
    }
    let rest = rest.trim();
    if rest.starts_with('!') {
        return Err("E477: No ! allowed".into());
    }
    if !rest.is_empty() {
        return Err(format!("E488: Trailing characters: {rest}"));
    }
    Ok(ExCommand::Shift {
        range,
        right,
        times,
    })
}

/// Parses `:p[rint] [count]` bodies (#629): an optional positive
/// line count and nothing else. `!` is E477; a zero count is E939;
/// other trailing text is E488 (all Vim-probed).
fn parse_print(range: Option<AddressRange>, args: &str, force: bool) -> Result<ExCommand, String> {
    if force {
        return Err("E477: No ! allowed".into());
    }
    let args = args.trim();
    if args.is_empty() {
        return Ok(ExCommand::Print { range, count: None });
    }
    let digits: usize = args.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return Err(format!("E488: Trailing characters: {args}"));
    }
    // Only overflow can fail the parse (the slice is all digits);
    // an absurd count just prints to EOF like Vim's clamped one.
    let count: usize = args[..digits].parse().unwrap_or(usize::MAX);
    let rest = args[digits..].trim();
    if !rest.is_empty() {
        return Err(format!("E488: Trailing characters: {rest}"));
    }
    if count == 0 {
        return Err("E939: Positive count required".into());
    }
    Ok(ExCommand::Print {
        range,
        count: Some(count),
    })
}

/// Parses `:g{delim}{pat}{delim}{cmd}` / `:v…` bodies. The command
/// after the second delimiter is verbatim (it may contain the
/// delimiter, e.g. an inner `:s/a/b/`); a missing second delimiter
/// means an empty command (print the matching lines).
fn parse_global(
    range: Option<AddressRange>,
    args: &str,
    invert: bool,
) -> Result<ExCommand, String> {
    let args = args.trim_start();
    let (delim, body) = match args.chars().next() {
        Some(c) if !c.is_ascii_alphanumeric() && c != ' ' && c != '\\' => {
            (c, &args[c.len_utf8()..])
        }
        _ => return Err("E146: Regular expressions can't be delimited by letters".into()),
    };
    let mut pattern = String::new();
    let mut cmd = String::new();
    let mut found_second = false;
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && it.peek() == Some(&delim) {
            pattern.push(delim);
            it.next();
        } else if c == delim {
            found_second = true;
            break;
        } else {
            pattern.push(c);
        }
    }
    if found_second {
        cmd = it.collect();
    }
    Ok(ExCommand::Global {
        range,
        pattern,
        invert,
        cmd,
    })
}

/// What the shell must do after an ex command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExEffect {
    /// Write the buffer (`:w`); `path` is the `:w file` argument
    /// when given, else the current file name (`ctx.filename`),
    /// else `None` (unnamed buffer). `range` is the resolved
    /// 0-based inclusive line range for a ranged write (`:1,2w`
    /// writes those lines only, issue #645); `None` writes the
    /// whole buffer.
    Write {
        /// Target path: the explicit argument, or the current
        /// file name for a bare `:w` (issue #684).
        path: Option<String>,
        /// Resolved line range to write, if one was typed.
        range: Option<(usize, usize)>,
    },
    /// Quit the buffer/window (`:q`).
    Quit,
    /// Write-then-quit (`:wq`, `:x`).
    WriteQuit {
        /// `:x` writes only when modified; `:wq` always writes.
        only_if_modified: bool,
        /// `!` was given.
        force: bool,
        /// Target path: the explicit `:wq file` argument, or the
        /// current file name for a bare `:wq`/`:x` (issue #684).
        path: Option<String>,
        /// Resolved line range to write (see [`ExEffect::Write`]).
        range: Option<(usize, usize)>,
    },
    /// Open/reload a file (`:e`).
    Edit {
        /// Path to open (`None` = reload current).
        path: Option<String>,
        /// `!` discards unsaved changes.
        force: bool,
    },
    /// Delete a buffer (`:bd[elete]`, #532). Carries the parsed
    /// target verbatim — buffer-number `range` and/or buffer-name
    /// `name` (both `None` = the current buffer) plus `force` — for
    /// the shell to resolve against its buffer list (Vim's E94 no
    /// matching buffer / E516 no buffers deleted / E89 modified
    /// without `!` outcomes are resolution-time, hence shell-side).
    BufferDelete {
        /// Leading buffer-number address range, if typed.
        range: Option<AddressRange>,
        /// Verbatim buffer-name argument, if typed.
        name: Option<String>,
        /// `!` was given (delete even if modified).
        force: bool,
    },
    /// Run a shell command by registry id (#739): buffer/window/
    /// tab navigation (`buffer.nextTab`, `window.splitBelow`,
    /// `window.closeOthers`, … — the ids `gt`/`<C-w>` sequences
    /// already emit).
    Command(&'static str),
    /// Switch to a buffer (`:buffer {name}`, #739). Carries the
    /// parsed target verbatim like [`ExEffect::BufferDelete`]
    /// (both `None` = the current buffer) for the shell to
    /// resolve against its buffer list.
    BufferSwitch {
        /// Leading buffer-number address range, if typed.
        range: Option<AddressRange>,
        /// Verbatim buffer-name argument, if typed.
        name: Option<String>,
        /// `!` was given.
        force: bool,
    },
    /// Clear search highlighting (`:noh`).
    ClearHighlight,
}

/// Buffer facts the executor needs but the shell owns.
#[derive(Debug, Clone, Copy)]
pub struct ExContext<'a> {
    /// Current file name (for `:e %` and same-file logic).
    pub filename: Option<&'a str>,
    /// Whether the buffer has unsaved changes (`:q` guard, `:x`).
    pub modified: bool,
    /// The last `:s` command body (for bare `:s` repeat).
    pub last_substitute: Option<&'a str>,
    /// Marks as `(name, 0-based line)` pairs for mark addresses
    /// (`'a`, `'<,'>`, …); empty when the caller tracks none.
    pub marks: &'a [(char, usize)],
    /// Indent step in columns for `:>`/`:<` (Vim `'shiftwidth'`,
    /// #629); `0` is treated as 1 by the shift executor.
    pub shiftwidth: usize,
}

/// The outcome of executing an ex command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExOutcome {
    /// New buffer text (unchanged unless `:s` applied).
    pub text: String,
    /// New cursor (char offset).
    pub cursor: usize,
    /// Shell side effects, in order.
    pub effects: Vec<ExEffect>,
    /// Status-bar message (`E###:` errors, `:s` counts, `:s…p` lines).
    pub message: Option<String>,
    /// How many substitutions were made (or would be, with `n`).
    pub substituted: usize,
    /// The raw `:s` body to remember for a later bare `:s`.
    pub last_substitute: Option<String>,
    /// Lines deleted by `:d` (or the last `:d` inside a `:g`):
    /// `(register, linewise text without trailing newline)` for
    /// the caller to store with large-delete routing.
    pub deleted: Option<(RegisterName, String)>,
    /// Lines yanked by `:y` (or the last `:y` inside a `:g`):
    /// `(register, linewise text without trailing newline)` for
    /// the caller to store with yank routing (`0` included, no
    /// numbered-delete shift).
    pub yanked: Option<(RegisterName, String)>,
}

impl ExOutcome {
    fn unchanged(text: &str, cursor: usize) -> Self {
        Self {
            text: text.to_string(),
            cursor,
            effects: Vec::new(),
            message: None,
            substituted: 0,
            last_substitute: None,
            deleted: None,
            yanked: None,
        }
    }
}

/// Resolves an optional typed range for :w/:wq (issue #645) to the
/// 0-based inclusive line pair the effect carries; `None` (no range
/// typed) stays `None` (whole buffer).
fn resolve_optional_range(
    range: &Option<AddressRange>,
    text: &str,
    cursor: usize,
    ctx: &ExContext<'_>,
    search: &mut SearchState,
) -> Result<Option<(usize, usize)>, String> {
    match range {
        Some(r) => resolve_range_lines(r, text, cursor, ctx.marks, search).map(Some),
        None => Ok(None),
    }
}

/// Executes a parsed command. `confirm` is consulted per match when
/// the `c` flag is set: `(match_number, matched_text, replacement) ->
/// accept`.
pub fn execute_ex(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    cmd: &ExCommand,
    ctx: &ExContext<'_>,
    confirm: &mut dyn FnMut(usize, &str, &str) -> bool,
) -> ExOutcome {
    let chars_all: Vec<char> = text.chars().collect();
    let cursor = clamp_normal_cursor(&chars_all, cursor);
    // A bare `:w`/`:wq` targets the current file (issue #684);
    // only an unnamed buffer yields `path: None`.
    let write_path = |path: &Option<String>| -> Option<String> {
        path.clone()
            .or_else(|| ctx.filename.map(ToString::to_string))
    };
    match cmd {
        ExCommand::Write { path, range } => {
            match resolve_optional_range(range, text, cursor, ctx, search) {
                Ok(range) => ExOutcome {
                    effects: vec![ExEffect::Write {
                        path: write_path(path),
                        range,
                    }],
                    ..ExOutcome::unchanged(text, cursor)
                },
                Err(message) => ExOutcome {
                    message: Some(message),
                    ..ExOutcome::unchanged(text, cursor)
                },
            }
        }
        ExCommand::Quit { force } => {
            if ctx.modified && !force {
                ExOutcome {
                    message: Some("E37: No write since last change (add ! to override)".into()),
                    ..ExOutcome::unchanged(text, cursor)
                }
            } else {
                ExOutcome {
                    effects: vec![ExEffect::Quit],
                    ..ExOutcome::unchanged(text, cursor)
                }
            }
        }
        ExCommand::WriteQuit {
            force,
            only_if_modified,
            path,
            range,
        } => match resolve_optional_range(range, text, cursor, ctx, search) {
            Ok(range) => ExOutcome {
                effects: vec![ExEffect::WriteQuit {
                    only_if_modified: *only_if_modified,
                    force: *force,
                    path: write_path(path),
                    range,
                }],
                ..ExOutcome::unchanged(text, cursor)
            },
            Err(message) => ExOutcome {
                message: Some(message),
                ..ExOutcome::unchanged(text, cursor)
            },
        },
        ExCommand::BufferDelete { range, name, force } => ExOutcome {
            // The target (buffer number/range/name) is surfaced
            // verbatim (#532): this layer owns one buffer snapshot,
            // not the shell's buffer list, so E94/E516/E89 and the
            // "current buffer" fallback resolve shell-side. Never
            // silently retarget a named/numbered deletion onto the
            // current buffer.
            effects: vec![ExEffect::BufferDelete {
                range: range.clone(),
                name: name.clone(),
                force: *force,
            }],
            ..ExOutcome::unchanged(text, cursor)
        },
        // Buffer/window/tab navigation (#739): shell commands by
        // the same ids `gt`/`gT`/`<C-w>` sequences emit.
        ExCommand::BufferNext | ExCommand::TabNext => ExOutcome {
            effects: vec![ExEffect::Command("buffer.nextTab")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::BufferPrevious | ExCommand::TabPrevious => ExOutcome {
            effects: vec![ExEffect::Command("buffer.previousTab")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::BufferFirst | ExCommand::TabFirst => ExOutcome {
            effects: vec![ExEffect::Command("buffer.firstTab")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::BufferLast | ExCommand::TabLast => ExOutcome {
            effects: vec![ExEffect::Command("buffer.lastTab")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::BufferSwitch { range, name, force } => ExOutcome {
            // Same verbatim-target contract as `:bd` (#532).
            effects: vec![ExEffect::BufferSwitch {
                range: range.clone(),
                name: name.clone(),
                force: *force,
            }],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::Split { vertical, path } => {
            let mut effects = vec![ExEffect::Command(if *vertical {
                "window.splitRight"
            } else {
                "window.splitBelow"
            })];
            if let Some(path) = path {
                // `:split file`: split first, then open the file
                // in the new split (effect order is the order).
                effects.push(ExEffect::Edit {
                    path: Some(path.clone()),
                    force: false,
                });
            }
            ExOutcome {
                effects,
                ..ExOutcome::unchanged(text, cursor)
            }
        }
        ExCommand::WindowClose => ExOutcome {
            effects: vec![ExEffect::Command("window.close")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::WindowOnly => ExOutcome {
            effects: vec![ExEffect::Command("window.closeOthers")],
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::Edit { path, force } => {
            let path = path.as_deref().map(|p| {
                if p == "%" {
                    ctx.filename
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "%".into())
                } else {
                    p.to_string()
                }
            });
            ExOutcome {
                effects: vec![ExEffect::Edit {
                    path,
                    force: *force,
                }],
                ..ExOutcome::unchanged(text, cursor)
            }
        }
        ExCommand::GotoLine(expr) => {
            if expr.missing_mark(ctx.marks).is_some() {
                ExOutcome {
                    message: Some("E20: Mark not set".into()),
                    ..ExOutcome::unchanged(text, cursor)
                }
            } else {
                // Pattern-aware (also sets @/ for pattern
                // addresses, whose offsets Vim clamps). Bare goto
                // overflow is E16 with no move, exactly like a
                // command address (Vim 9.1 probed, issue #727:
                // `:99` does not clamp to the last line).
                match resolve_line_lines(expr, text, cursor, ctx.marks, search, false) {
                    Ok(li) => {
                        let ranges = line_ranges(&chars_all);
                        ExOutcome {
                            cursor: first_nonblank(&chars_all, ranges[li]),
                            ..ExOutcome::unchanged(text, cursor)
                        }
                    }
                    Err(message) => ExOutcome {
                        message: Some(message),
                        ..ExOutcome::unchanged(text, cursor)
                    },
                }
            }
        }
        ExCommand::NoHighlight => {
            search.clear_highlight();
            ExOutcome {
                effects: vec![ExEffect::ClearHighlight],
                ..ExOutcome::unchanged(text, cursor)
            }
        }
        ExCommand::Unknown { name } => ExOutcome {
            message: Some(format!("E492: Not an editor command: {name}")),
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::Delete { range, register } => {
            execute_delete(text, cursor, search, range.clone(), *register, ctx)
        }
        ExCommand::Move { range, dest } => {
            execute_move_copy(text, cursor, search, range.clone(), dest, true, ctx)
        }
        ExCommand::Copy { range, dest } => {
            execute_move_copy(text, cursor, search, range.clone(), dest, false, ctx)
        }
        ExCommand::Yank { range, register } => {
            execute_yank(text, cursor, search, range.clone(), *register, ctx)
        }
        ExCommand::Join { range, force } => {
            execute_join(text, cursor, search, range.clone(), *force, ctx)
        }
        ExCommand::Shift {
            range,
            right,
            times,
        } => execute_shift(text, cursor, search, range.clone(), *right, *times, ctx),
        ExCommand::Print { range, count } => {
            execute_print(text, cursor, search, range.clone(), *count, ctx)
        }
        ExCommand::Global {
            range,
            pattern,
            invert,
            cmd,
        } => execute_global(
            text,
            cursor,
            search,
            range.clone(),
            pattern,
            *invert,
            cmd,
            ctx,
            confirm,
        ),
        ExCommand::Normal { .. } => ExOutcome {
            // Executed by the VimState replay layer (it feeds keys);
            // direct execute_ex callers must route through it.
            message: Some("E492: Not an editor command: normal".into()),
            ..ExOutcome::unchanged(text, cursor)
        },
        ExCommand::Substitute {
            range,
            pattern,
            replacement,
            flags,
            repeat_last,
        } => execute_substitute(
            text,
            cursor,
            search,
            range.clone(),
            pattern,
            replacement,
            *flags,
            *repeat_last,
            ctx,
            confirm,
        ),
    }
}

/// `:d`: removes whole lines (with their terminators; deleting
/// through EOF also removes the preceding newline so the buffer
/// does not sprout a phantom trailing line). The deleted text is
/// reported linewise in [`ExOutcome::deleted`]; storing it (the
/// numbered-register shift included) is the caller's register
/// routing, matching the VimState `:d` path.
fn execute_delete(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    register: Option<RegisterName>,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cur_line = line_of(&chars, cursor);
    let (first, last) = match range {
        Some(r) => match resolve_range_lines(&r, text, cursor, ctx.marks, search) {
            Ok(pair) => pair,
            Err(e) => {
                return ExOutcome {
                    message: Some(e),
                    ..ExOutcome::unchanged(text, cursor)
                };
            }
        },
        None => (cur_line, cur_line),
    };
    let deleted_text: Vec<String> = (first..=last)
        .map(|li| chars[ranges[li].0..ranges[li].1].iter().collect())
        .collect();
    let (mut start, mut end) = (ranges[first].0, ranges[last].1);
    if last == ranges.len() - 1 {
        if first > 0 {
            // Eat the preceding break: a CRLF pair goes as one
            // (#639, from #766), or its '\r' would strand at EOF.
            if start >= 2 && chars[start - 1] == '\n' && chars[start - 2] == '\r' {
                start -= 2;
            } else {
                start -= 1;
            }
        }
    } else {
        end += 1; // eat the last deleted line's newline
    }
    let mut new_chars = chars;
    splice(&mut new_chars, start..end, &[]);
    let new_ranges = line_ranges(&new_chars);
    let li = first.min(new_ranges.len() - 1);
    ExOutcome {
        text: new_chars.iter().collect(),
        cursor: first_nonblank(&new_chars, new_ranges[li]),
        deleted: Some((
            register.unwrap_or(RegisterName::Unnamed),
            deleted_text.join("\n"),
        )),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// `:m[ove]` / `:t[copy] {address}`: relocate (or duplicate)
/// whole lines to just after the destination address. The cursor
/// lands on the first moved/copied line. Moving lines to after
/// a line inside the moved block is `E134`; copying into the
/// block is allowed. Line-vector surgery + `join` round-trips
/// the buffer exactly (a trailing newline is the final empty
/// line in `line_ranges` terms).
#[allow(clippy::too_many_arguments)]
fn execute_move_copy(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    dest: &LineExpr,
    is_move: bool,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cur_line = line_of(&chars, cursor);
    let failed = |message: String| ExOutcome {
        message: Some(message),
        ..ExOutcome::unchanged(text, cursor)
    };
    let (first, last) = match &range {
        Some(r) => match resolve_range_lines(r, text, cursor, ctx.marks, search) {
            Ok(pair) => pair,
            Err(e) => return failed(e),
        },
        None => (cur_line, cur_line),
    };
    // Destination as an insertion position in original line
    // coordinates: `pos` lines stay before the inserted block.
    // A plain address N lands after line N (`pos = N`); address
    // `0` is the top of the buffer (`pos = 0`), which the 0-based
    // resolver cannot express, so it is computed directly.
    let pos: i64 = if matches!(dest.base, LineBase::Absolute(0)) {
        // Checked like every other command address (issue #636):
        // the 1-based value must stay within `[0, len]` (`0` is the
        // top, `len` is after the last line). The direct computation
        // used to skip this and the clamp below silently clamped
        // `0-1` to the top and `0+999` to the bottom.
        let value = dest.offset;
        if value < 0 || value > ranges.len() as i64 {
            return failed("E16: Invalid range".into());
        }
        value
    } else {
        match resolve_line_lines(dest, text, cursor, ctx.marks, search, false) {
            Ok(line) => line as i64 + 1,
            Err(e) => return failed(e),
        }
    };
    let pos = pos.clamp(0, ranges.len() as i64) as usize;
    if is_move && pos > first && pos <= last + 1 {
        return failed("E134: Cannot move lines into themselves".into());
    }
    let lines: Vec<String> = ranges
        .iter()
        .map(|&(a, b)| chars[a..b].iter().collect())
        .collect();
    let block: Vec<String> = lines[first..=last].to_vec();
    let count = block.len();
    let mut new_lines = lines;
    // For a move, removal shifts positions below the block up.
    let insert_at = if is_move {
        new_lines.drain(first..=last);
        if pos > last + 1 {
            pos - count
        } else {
            pos
        }
    } else {
        pos
    };
    for (i, line) in block.iter().enumerate() {
        new_lines.insert(insert_at + i, line.clone());
    }
    let new_text = new_lines.join("\n");
    let new_chars: Vec<char> = new_text.chars().collect();
    let new_ranges = line_ranges(&new_chars);
    let cursor_line = insert_at.min(new_ranges.len() - 1);
    ExOutcome {
        text: new_text,
        cursor: first_nonblank(&new_chars, new_ranges[cursor_line]),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// `:y[ank] [register]`: report the range's lines linewise for
/// yank-register routing; text and cursor are unchanged.
fn execute_yank(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    register: Option<RegisterName>,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cur_line = line_of(&chars, cursor);
    let (first, last) = match &range {
        Some(r) => match resolve_range_lines(r, text, cursor, ctx.marks, search) {
            Ok(pair) => pair,
            Err(e) => {
                return ExOutcome {
                    message: Some(e),
                    ..ExOutcome::unchanged(text, cursor)
                };
            }
        },
        None => (cur_line, cur_line),
    };
    let yanked_text: Vec<String> = (first..=last)
        .map(|li| chars[ranges[li].0..ranges[li].1].iter().collect())
        .collect();
    ExOutcome {
        yanked: Some((
            register.unwrap_or(RegisterName::Unnamed),
            yanked_text.join("\n"),
        )),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// Resolves the range for `:j`/`:>`/`:p`-style commands (#629):
/// the typed range, or the cursor line when none was typed.
fn resolve_line_range(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: &Option<AddressRange>,
    ctx: &ExContext<'_>,
    chars: &[char],
) -> Result<(usize, usize), String> {
    match range {
        Some(r) => resolve_range_lines(r, text, cursor, ctx.marks, search),
        None => {
            let cur = line_of(chars, cursor);
            Ok((cur, cur))
        }
    }
}

/// `:j[oin][!]`: join the range lines into a single line (#629).
/// Default (and single-address) ranges span two lines: the first
/// line and the next one. Without `!`, each following line loses
/// its leading blanks and a space is inserted before it — two
/// spaces after a sentence end (`.`/`!`/`?`, Vim's default
/// `'joinspaces'`), none when the accumulated text already ends
/// in a blank; an all-blank joined line consumes the sentence
/// extra, so the next insertion is a single space. With `!` the
/// lines are concatenated verbatim. The cursor lands on the first
/// non-blank of the joined line; a range that is a single last
/// line joins nothing and the cursor keeps its column there.
fn execute_join(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    force: bool,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let failed = |message: String| ExOutcome {
        message: Some(message),
        ..ExOutcome::unchanged(text, cursor)
    };
    let (first, mut last) = match resolve_line_range(text, cursor, search, &range, ctx, &chars) {
        Ok(pair) => pair,
        Err(e) => return failed(e),
    };
    if first == last {
        // Default/single-address form: take the next line too.
        last = (first + 1).min(ranges.len() - 1);
    }
    if first == last {
        // A single last line: Vim joins nothing and keeps the
        // cursor column (clamped to the line) on that line.
        let cur_line = line_of(&chars, cursor);
        let cur_col = cursor - ranges[cur_line].0;
        let (ls, le) = ranges[first];
        let col = if le > ls { cur_col.min(le - ls - 1) } else { 0 };
        return ExOutcome {
            cursor: ls + col,
            ..ExOutcome::unchanged(text, cursor)
        };
    }
    let lines: Vec<String> = ranges
        .iter()
        .map(|&(a, b)| chars[a..b].iter().collect())
        .collect();
    let joined = if force {
        lines[first..=last].concat()
    } else {
        join_lines_vim(&lines[first..=last])
    };
    let mut new_lines: Vec<String> = lines[..first].to_vec();
    new_lines.push(joined);
    new_lines.extend_from_slice(&lines[last + 1..]);
    let new_text = new_lines.join("\n");
    let new_chars: Vec<char> = new_text.chars().collect();
    let new_ranges = line_ranges(&new_chars);
    ExOutcome {
        text: new_text,
        cursor: first_nonblank(&new_chars, new_ranges[first]),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// The non-`!` join of [`execute_join`]'s docs over `segment`
/// lines, in order.
fn join_lines_vim(segment: &[String]) -> String {
    let mut joined = String::new();
    // Whether the previous segment line was all blanks: such a
    // line inserts nothing itself and suppresses the sentence
    // extra for the next insertion (Vim-probed).
    let mut prev_blank = false;
    for (i, line) in segment.iter().enumerate() {
        if i == 0 {
            joined.push_str(line);
            prev_blank = line.trim_matches([' ', '\t']).is_empty();
            continue;
        }
        let seg = line.trim_start_matches([' ', '\t']);
        if seg.is_empty() {
            prev_blank = true;
            continue;
        }
        if !joined.is_empty() {
            if prev_blank {
                if !joined.ends_with([' ', '\t']) {
                    joined.push(' ');
                }
            } else {
                joined.push_str(join_separator(&joined));
            }
        }
        joined.push_str(seg);
        prev_blank = false;
    }
    joined
}

/// The separator inserted before a joined segment (#629): Vim's
/// `'joinspaces'` rule for the `>`-side text built so far. A
/// trailing tab (or other blank ending) keeps what is there,
/// except that trailing spaces after a sentence end are topped
/// up to two; a bare sentence end gets two spaces, anything else
/// one.
fn join_separator(joined: &str) -> &'static str {
    let trailing_spaces = joined.len() - joined.trim_end_matches(' ').len();
    let before_trailing = &joined.as_bytes()[..joined.len() - trailing_spaces];
    let sentence_end = before_trailing
        .iter()
        .rev()
        .find(|&&b| b != b' ' && b != b'\t')
        .is_some_and(|&b| matches!(b, b'.' | b'!' | b'?'));
    if joined.ends_with('\t') {
        return "";
    }
    if trailing_spaces > 0 {
        // Top a single trailing space after a sentence end up to two.
        return if sentence_end && trailing_spaces == 1 {
            " "
        } else {
            ""
        };
    }
    if sentence_end {
        "  "
    } else {
        " "
    }
}

/// `:>` / `:<`: shift the range lines by `shiftwidth` columns per
/// step (#629), mirroring the `>>`/`<<` operators
/// (`shift_lines_str`): right inserts that many spaces at each
/// non-empty line start (empty lines stay empty); left drops up
/// to that many columns of leading blanks (a tab counts as one
/// full step). The cursor lands on the first non-blank of the
/// range's last line.
fn execute_shift(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    right: bool,
    times: usize,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let failed = |message: String| ExOutcome {
        message: Some(message),
        ..ExOutcome::unchanged(text, cursor)
    };
    let (first, last) = match resolve_line_range(text, cursor, search, &range, ctx, &chars) {
        Ok(pair) => pair,
        Err(e) => return failed(e),
    };
    let sw = ctx.shiftwidth.max(1);
    let step = sw.saturating_mul(times.max(1));
    let mut new_lines: Vec<String> = ranges
        .iter()
        .map(|&(a, b)| chars[a..b].iter().collect())
        .collect();
    for line in &mut new_lines[first..=last] {
        if right {
            if !line.is_empty() {
                *line = format!("{}{line}", " ".repeat(step));
            }
        } else {
            let mut cols = 0usize;
            let mut remove_end = 0usize;
            for c in line.chars() {
                if cols >= step {
                    break;
                }
                match c {
                    ' ' => {
                        cols += 1;
                        remove_end += c.len_utf8();
                    }
                    '\t' => {
                        cols += sw;
                        remove_end += c.len_utf8();
                    }
                    _ => break,
                }
            }
            line.drain(..remove_end);
        }
    }
    let new_text = new_lines.join("\n");
    let new_chars: Vec<char> = new_text.chars().collect();
    let new_ranges = line_ranges(&new_chars);
    ExOutcome {
        text: new_text,
        cursor: first_nonblank(&new_chars, new_ranges[last]),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// `:p[rint] [count]`: report the range lines in the outcome
/// message (#629); the cursor lands at the start of the last
/// printed line. With a count, that many lines starting at the
/// range's last line are printed instead (clamped at EOF).
fn execute_print(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    count: Option<usize>,
    ctx: &ExContext<'_>,
) -> ExOutcome {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let (first, last) = match resolve_line_range(text, cursor, search, &range, ctx, &chars) {
        Ok(pair) => pair,
        Err(e) => {
            return ExOutcome {
                message: Some(e),
                ..ExOutcome::unchanged(text, cursor)
            };
        }
    };
    let (from, to) = match count {
        Some(n) => {
            let to = last
                .saturating_add(n.saturating_sub(1))
                .min(ranges.len() - 1);
            (last, to)
        }
        None => (first, last),
    };
    let printed: Vec<String> = (from..=to)
        .map(|li| chars[ranges[li].0..ranges[li].1].iter().collect())
        .collect();
    ExOutcome {
        cursor: ranges[to].0,
        message: Some(printed.join("\n")),
        ..ExOutcome::unchanged(text, cursor)
    }
}

/// `:g` / `:v` over pure ex inner commands, recursing through
/// [`execute_ex`] per selected line (cursor to column 0 first,
/// line numbers tracked across edits). Inner `:normal`/`:g`
/// commands are declined with E492: the VimState layer intercepts
/// those before calling `execute_ex`. Inner `E###` errors are
/// suppressed and processing continues, as probed in Vim.
#[allow(clippy::too_many_arguments)]
fn execute_global(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    pattern: &str,
    invert: bool,
    cmd_str: &str,
    ctx: &ExContext<'_>,
    confirm: &mut dyn FnMut(usize, &str, &str) -> bool,
) -> ExOutcome {
    // Vim resolves the range BEFORE the :g pattern replaces
    // @/: an empty // in the range reuses the preset pattern,
    // and an empty :g pattern reuses whatever pattern the
    // range just set (issue #599).
    let chars0: Vec<char> = text.chars().collect();
    let ranges0 = line_ranges(&chars0);
    let (first, last) = match range {
        Some(r) => match resolve_range_lines(&r, text, cursor, ctx.marks, search) {
            Ok(pair) => pair,
            Err(e) => {
                return ExOutcome {
                    message: Some(e),
                    ..ExOutcome::unchanged(text, cursor)
                };
            }
        },
        None => (0, ranges0.len() - 1),
    };
    let pattern_eff = if pattern.is_empty() {
        search.pattern().to_string()
    } else {
        pattern.to_string()
    };
    if pattern_eff.is_empty() {
        return ExOutcome {
            message: Some("E35: No previous regular expression".into()),
            ..ExOutcome::unchanged(text, cursor)
        };
    }
    let case = case_sensitivity(&pattern_eff, &search.options());
    let re = match compile_with_case(&pattern_eff, case) {
        Ok(re) => re,
        Err(e) => {
            return ExOutcome {
                message: Some(e),
                ..ExOutcome::unchanged(text, cursor)
            };
        }
    };
    // Vim: `:g` sets the search pattern (probed via getreg('/')),
    // after the range has resolved (issue #599).
    let _ = search.set_pattern(&pattern_eff, SearchDirection::Forward);
    // Candidate lines are the lines a match STARTS on, computed
    // over the whole buffer so `\n` patterns select their start
    // line and CRLF lines lose their `\r` for `$` (issue #644).
    let mut has_match = vec![false; ranges0.len()];
    for li in match_start_lines(&re, &pattern_haystack(text), ranges0.len()) {
        has_match[li] = true;
    }
    let matched: Vec<usize> = (first..=last)
        .filter(|&li| has_match[li] != invert)
        .collect();
    if cmd_str.trim().is_empty() {
        // Bare `:g/pat/` prints the selected lines (Vim-probed).
        let lines: Vec<String> = matched
            .iter()
            .map(|&li| chars0[ranges0[li].0..ranges0[li].1].iter().collect())
            .collect();
        let new_cursor = matched.last().map(|&li| ranges0[li].0).unwrap_or(cursor);
        return ExOutcome {
            cursor: new_cursor,
            message: if lines.is_empty() {
                None
            } else {
                Some(lines.join("\n"))
            },
            ..ExOutcome::unchanged(text, cursor)
        };
    }
    let inner = match parse_ex(cmd_str) {
        Ok(c) => c,
        Err(e) => {
            return ExOutcome {
                message: Some(e),
                ..ExOutcome::unchanged(text, cursor)
            };
        }
    };
    match &inner {
        ExCommand::Normal { .. } => {
            return ExOutcome {
                message: Some("E492: Not an editor command: normal".into()),
                ..ExOutcome::unchanged(text, cursor)
            };
        }
        ExCommand::Global { .. } => {
            return ExOutcome {
                message: Some("E492: Not an editor command: global".into()),
                ..ExOutcome::unchanged(text, cursor)
            };
        }
        _ => {}
    }
    let mut cur_text = text.to_string();
    let mut cur_cursor = cursor;
    let mut effects: Vec<ExEffect> = Vec::new();
    let mut deleted: Option<(RegisterName, String)> = None;
    let mut yanked: Option<(RegisterName, String)> = None;
    let mut last_substitute: Option<String> = None;
    let mut delta: i64 = 0;
    for &li in &matched {
        let chars: Vec<char> = cur_text.chars().collect();
        let ranges = line_ranges(&chars);
        if ranges.is_empty() {
            break;
        }
        let target = (li as i64 + delta).clamp(0, ranges.len() as i64 - 1) as usize;
        let before_lines = ranges.len() as i64;
        let out = execute_ex(&cur_text, ranges[target].0, search, &inner, ctx, confirm);
        cur_text = out.text;
        cur_cursor = out.cursor;
        effects.extend(out.effects);
        if out.deleted.is_some() {
            deleted = out.deleted;
        }
        if out.yanked.is_some() {
            yanked = out.yanked;
        }
        if out.last_substitute.is_some() {
            last_substitute = out.last_substitute;
        }
        let now_lines = cur_text.bytes().filter(|&b| b == b'\n').count() as i64 + 1;
        delta += now_lines - before_lines;
    }
    let final_chars: Vec<char> = cur_text.chars().collect();
    ExOutcome {
        text: cur_text,
        cursor: clamp_normal_cursor(&final_chars, cur_cursor),
        effects,
        message: None,
        substituted: 0,
        last_substitute,
        deleted,
        yanked,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_substitute(
    text: &str,
    cursor: usize,
    search: &mut SearchState,
    range: Option<AddressRange>,
    pattern: &str,
    replacement: &str,
    flags: SubFlags,
    repeat_last: bool,
    ctx: &ExContext<'_>,
    confirm: &mut dyn FnMut(usize, &str, &str) -> bool,
) -> ExOutcome {
    let (pattern, replacement, flags, remember) = if repeat_last {
        match ctx.last_substitute.and_then(parse_substitute_body) {
            Some((p, r, mut f)) => {
                // Stored bodies hold effective flags (never `&`);
                // clear defensively so a hand-built body containing
                // `&` repeats its typed flags instead of re-merging.
                f.reuse_last = false;
                let remember = body_to_string(&p, &r, &f);
                (p, r, f, remember)
            }
            None => {
                return ExOutcome {
                    message: Some("E35: No previous substitute".into()),
                    ..ExOutcome::unchanged(text, cursor)
                };
            }
        }
    } else {
        let previous = ctx
            .last_substitute
            .and_then(parse_substitute_body)
            .map(|(_, r, _)| r)
            .unwrap_or_default();
        // `~` (issue #736): in the replacement it splices the
        // previous replacement template in as template text; in
        // the pattern it matches that text literally. Resolving
        // both before storing makes the remembered body carry the
        // resolved strings, like Vim.
        let pattern = resolve_pattern_tilde(pattern, &previous);
        let replacement = resolve_replacement_tilde(replacement, &previous);
        let flags = merge_reused_flags(flags, ctx.last_substitute.and_then(parse_substitute_body));
        let remember = body_to_string(&pattern, &replacement, &flags);
        (pattern, replacement, flags, remember)
    };
    // The range resolves BEFORE an empty :s pattern is filled from
    // @/: a pattern-address range (`:/foo/s//bar/`) sets @/ while
    // resolving, and the empty pattern then reuses that — Vim 9.1
    // probed, the same ordering `execute_global` applies (#599,
    // issue #715).
    let mut chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cur_line = line_of(&chars, cursor);
    let (first, last) = match range {
        Some(r) => match resolve_range_lines(&r, text, cursor, ctx.marks, search) {
            Ok(pair) => pair,
            Err(e) => {
                return ExOutcome {
                    message: Some(e),
                    ..ExOutcome::unchanged(text, cursor)
                };
            }
        },
        None => (cur_line, cur_line),
    };
    let pattern = if pattern.is_empty() {
        search.pattern().to_string()
    } else {
        pattern
    };
    if pattern.is_empty() {
        return ExOutcome {
            message: Some("E35: No previous regular expression".into()),
            ..ExOutcome::unchanged(text, cursor)
        };
    }
    let case = if flags.case_sensitive {
        CaseSensitivity::Sensitive
    } else if flags.ignore_case {
        CaseSensitivity::Insensitive
    } else {
        case_sensitivity(&pattern, &search.options())
    };
    let re = match compile_with_case(&pattern, case) {
        Ok(re) => re,
        Err(e) => {
            return ExOutcome {
                message: Some(e),
                ..ExOutcome::unchanged(text, cursor)
            }
        }
    };
    // Plan in document order: the `c`-flag confirmer is consulted
    // match by match from the top of the range down (Vim prompts
    // in that order — issue #716), and scripted answers queue in
    // the same order. Applying the accepted edits is a separate
    // bottom-up pass so earlier-line offsets stay put above a
    // splice. Without `g` only each line's first match is
    // eligible — even when the confirmer rejects it (probed).
    struct PlannedMatch {
        start: usize,
        end: usize,
        repl: String,
        accept: bool,
    }
    let mut plans: Vec<(usize, Vec<PlannedMatch>)> = Vec::new();
    let mut match_no = 0usize;
    let mut counted = 0usize;
    for (off, &(ls, le)) in ranges[first..=last].iter().enumerate() {
        let li = first + off;
        let full_line: String = chars[ls..le].iter().collect();
        // #744: a CRLF line's trailing `'\r'` is ending, not
        // content — match against the content (Vim dos
        // `:s/foo$/…/` works; `:s/\r//` is E486 there). The apply
        // pass below strips the same CR, so planned byte offsets
        // stay valid in both passes, and restores it on rebuild.
        let had_cr = le > ls && chars[le - 1] == '\r' && le < chars.len() && chars[le] == '\n';
        let line_text: &str = if had_cr {
            &full_line[..full_line.len() - 1]
        } else {
            &full_line
        };
        let mut planned: Vec<PlannedMatch> = Vec::new();
        for (idx, caps) in re.captures_iter(line_text).enumerate() {
            if !flags.global && idx > 0 {
                break;
            }
            match_no += 1;
            let whole = caps.get(0).unwrap();
            let groups: Vec<Option<String>> = caps
                .iter()
                .map(|g| g.map(|m| m.as_str().to_string()))
                .collect();
            let repl = expand_replacement(&groups, &replacement);
            let accept = if flags.confirm {
                confirm(match_no, &line_text[whole.start()..whole.end()], &repl)
            } else {
                true
            };
            if flags.count_only {
                counted += 1;
            }
            planned.push(PlannedMatch {
                start: whole.start(),
                end: whole.end(),
                repl,
                accept,
            });
        }
        plans.push((li, planned));
    }
    let mut substituted = counted;
    let mut printed_lines: Vec<String> = Vec::new();
    // Vim leaves the cursor on the first non-blank of the LAST
    // changed line (probed: `:%s/foo/x/` on two matching lines lands
    // on line 2). The apply loop runs bottom-up, so keep the maximum
    // line index with an accepted replacement instead of overwriting
    // it with earlier lines as that loop descends.
    let mut last_changed_line: Option<usize> = None;
    if !flags.count_only {
        // Apply bottom-up line by line so offsets in earlier lines
        // stay put. Splicing slices `line_text` by byte offsets
        // from the regex matches, never char counts (#412).
        for (li, planned) in plans.iter().rev() {
            let (ls, le) = ranges[*li];
            let full_line: String = chars[ls..le].iter().collect();
            // Strip the CRLF CR exactly as the planning pass did
            // (#744), so planned byte offsets index this text;
            // the CR is restored below before the splice.
            let had_cr = le > ls && chars[le - 1] == '\r' && le < chars.len() && chars[le] == '\n';
            let line_text: &str = if had_cr {
                &full_line[..full_line.len() - 1]
            } else {
                &full_line
            };
            let mut rebuilt = String::new();
            let mut last_byte = 0usize;
            let mut line_count = 0usize;
            for m in planned {
                if m.accept {
                    rebuilt.push_str(&line_text[last_byte..m.start]);
                    rebuilt.push_str(&m.repl);
                    last_byte = m.end;
                    line_count += 1;
                    last_changed_line =
                        Some(last_changed_line.map_or(*li, |prev: usize| prev.max(*li)));
                }
            }
            if line_count > 0 {
                rebuilt.push_str(&line_text[last_byte..]);
                substituted += line_count;
                if flags.print_lines {
                    // Printed lines show content only (no CR), as
                    // in Vim dos (#744).
                    printed_lines.push(rebuilt.clone());
                }
                if had_cr {
                    rebuilt.push('\r');
                }
                let new_line: Vec<char> = rebuilt.chars().collect();
                splice(&mut chars, ls..le, &new_line);
            }
        }
        printed_lines.reverse();
    }
    if substituted == 0 && !flags.count_only {
        // Vim stores the pattern in @/ even when nothing matched
        // (probed, with and without the `e` flag; issue #715).
        let _ = search.set_pattern(&pattern, SearchDirection::Forward);
        return ExOutcome {
            message: if flags.suppress_error {
                None
            } else {
                Some(format!("E486: Pattern not found: {pattern}"))
            },
            last_substitute: Some(remember),
            ..ExOutcome::unchanged(text, cursor)
        };
    }
    // Vim: :s sets the search pattern (and highlight).
    let _ = search.set_pattern(&pattern, SearchDirection::Forward);
    let new_cursor = match last_changed_line {
        Some(li) => {
            let new_ranges = line_ranges(&chars);
            let idx = li.min(new_ranges.len() - 1);
            first_nonblank(&chars, new_ranges[idx])
        }
        None => cursor,
    };
    let message = if flags.count_only {
        Some(substituted.to_string())
    } else if flags.print_lines {
        Some(printed_lines.join("\n"))
    } else {
        None
    };
    ExOutcome {
        text: chars.iter().collect(),
        cursor: if flags.count_only { cursor } else { new_cursor },
        effects: Vec::new(),
        message,
        substituted,
        last_substitute: Some(remember),
        deleted: None,
        yanked: None,
    }
}

/// Resolves a leading `&` flag: boolean flags OR with the previous
/// substitution's, while a case flag (`i`/`I`) typed after the `&`
/// overrides the reused case. Without `&` — or without a previous
/// substitution — the typed flags stand (the `&` is then a no-op,
/// as in Vim). The returned flags never carry `reuse_last`.
fn merge_reused_flags(flags: SubFlags, last: Option<(String, String, SubFlags)>) -> SubFlags {
    if !flags.reuse_last {
        return flags;
    }
    let mut flags = flags;
    flags.reuse_last = false;
    let Some((_, _, last)) = last else {
        return flags;
    };
    // A stored body could itself carry `&` only if a caller built it
    // by hand; treat its typed flags as effective (no recursion).
    flags.global |= last.global;
    flags.confirm |= last.confirm;
    flags.suppress_error |= last.suppress_error;
    flags.count_only |= last.count_only;
    flags.print_lines |= last.print_lines;
    if !flags.ignore_case && !flags.case_sensitive {
        flags.ignore_case = last.ignore_case;
        flags.case_sensitive = last.case_sensitive;
    }
    flags
}

/// Resolves unescaped `~` in a `:s` replacement template to the
/// previous replacement template (Vim `:help :s`): the inserted
/// text is itself template language (backrefs and case operators
/// in it act on the current match), `\~` stays escaped (expands
/// to a literal `~`), and backslash pairs pass through untouched
/// so `\\~` is a literal backslash followed by a substituted
/// `~`. With no previous substitute the expansion is empty.
/// Unlike the pattern side this is not governed by `\v`/`\V`/
/// `\m`/`\M` in the pattern (Vim-probed): it follows the global
/// `magic` option, which this engine only ever runs on, so the
/// magic-mode reading above is unconditional here.
fn resolve_replacement_tilde(template: &str, previous: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some(d) = chars.next() {
                    out.push(d);
                }
            }
            '~' => out.push_str(previous),
            _ => out.push(c),
        }
    }
    out
}

/// Resolves `~` in a `:s` pattern to the previous replacement as
/// literal text (Vim-probed: the stored `b.r` matches `b.r`, not
/// `bxr`). Magic-dependent, like the translator (Vim-probed with
/// `nomagic`): bare `~` expands in magic/very-magic modes and is a
/// literal tilde in no-magic/very-no-magic; `\~` is the inverse.
/// A `~` inside a `[...]` class is a literal class member in
/// every mode (Vim-probed: `[~]` matches `~`). Mode switches
/// (`\v` `\V` `\m` `\M`) are tracked exactly as the translator
/// tracks them, and the inserted text is escaped for the mode at
/// the insertion point so it re-reads as literal characters
/// (`/` needs no escape: `body_to_string` escapes it when the
/// resolved pattern is remembered, and the translator reads it
/// literally).
fn resolve_pattern_tilde(pattern: &str, previous: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Magic,
        VeryMagic,
        NoMagic,
        VeryNoMagic,
    }
    fn literal_previous(previous: &str, mode: Mode) -> String {
        let mut out = String::new();
        for c in previous.chars() {
            let escape = match mode {
                // `(` `)` `|` `+` `?` `{` `}` are already literal
                // unescaped in magic; `\` quotes the rest literally.
                Mode::Magic => matches!(c, '.' | '*' | '[' | ']' | '^' | '$' | '~' | '\\'),
                Mode::VeryMagic => {
                    matches!(
                        c,
                        '.' | '*'
                            | '['
                            | ']'
                            | '^'
                            | '$'
                            | '~'
                            | '\\'
                            | '('
                            | ')'
                            | '|'
                            | '+'
                            | '?'
                            | '{'
                            | '}'
                    )
                }
                // In no-magic `.` and `()`|+?{}` are bare literals;
                // only `*`, classes and anchors stay special.
                Mode::NoMagic => matches!(c, '*' | '[' | ']' | '^' | '$' | '\\'),
                Mode::VeryNoMagic => c == '\\',
            };
            if escape {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
    let mut mode = Mode::Magic;
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    // Inside a `[...]` class `~` never expands. `first` mirrors
    // the translator: a `]` right after `[`/`[^` is a member.
    let mut in_class = false;
    let mut class_first = false;
    while let Some(c) = chars.next() {
        if in_class {
            out.push(c);
            if c == '\\' {
                if let Some(d) = chars.next() {
                    out.push(d);
                }
            } else if c == ']' && !class_first {
                in_class = false;
            }
            class_first = false;
            continue;
        }
        match c {
            '\\' => match chars.next() {
                Some('v') => {
                    mode = Mode::VeryMagic;
                    out.push_str("\\v");
                }
                Some('V') => {
                    mode = Mode::VeryNoMagic;
                    out.push_str("\\V");
                }
                Some('m') => {
                    mode = Mode::Magic;
                    out.push_str("\\m");
                }
                Some('M') => {
                    mode = Mode::NoMagic;
                    out.push_str("\\M");
                }
                Some('~') => {
                    if matches!(mode, Mode::NoMagic | Mode::VeryNoMagic) {
                        out.push_str(&literal_previous(previous, mode));
                    } else {
                        out.push('~');
                    }
                }
                Some(d) => {
                    out.push('\\');
                    out.push(d);
                }
                None => out.push('\\'),
            },
            '[' if mode != Mode::VeryNoMagic => {
                in_class = true;
                class_first = true;
                out.push(c);
                if chars.peek() == Some(&'^') {
                    out.push('^');
                    chars.next();
                }
            }
            '~' if matches!(mode, Mode::Magic | Mode::VeryMagic) => {
                out.push_str(&literal_previous(previous, mode));
            }
            _ => out.push(c),
        }
    }
    out
}

fn body_to_string(pattern: &str, replacement: &str, flags: &SubFlags) -> String {
    let mut f = String::new();
    if flags.global {
        f.push('g');
    }
    if flags.case_sensitive {
        f.push('I');
    } else if flags.ignore_case {
        f.push('i');
    }
    if flags.confirm {
        f.push('c');
    }
    if flags.suppress_error {
        f.push('e');
    }
    if flags.count_only {
        f.push('n');
    }
    if flags.print_lines {
        f.push('p');
    }
    let esc = |s: &str| s.replace('/', "\\/");
    format!("/{}/{}/{}", esc(pattern), esc(replacement), f)
}

fn parse_substitute_body(body: &str) -> Option<(String, String, SubFlags)> {
    // Stored bodies are `pattern/replacement/flags` with the pattern
    // and replacement already unescaped of `/`; a literal `/` inside
    // them would be ambiguous, so stored bodies escape it as `\/`
    // via body_to_string? No — body_to_string inserts raw text. To
    // keep repeat-lossless, the caller stores the original args; if
    // the stored form does not parse back into exactly three
    // `\/`-aware parts we return None and the caller reports E35.
    // The state layer stores the *original* typed args instead, which
    // always re-parse through parse_ex.
    match parse_ex(&format!("s{body}")) {
        Ok(ExCommand::Substitute {
            pattern,
            replacement,
            flags,
            ..
        }) => Some((pattern, replacement, flags)),
        _ => None,
    }
}

/// Expands a `:s` replacement template over a match's capture
/// `groups` (`groups[0]` is the whole match; see module docs for the
/// template language).
pub fn expand_replacement(groups: &[Option<String>], template: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        None,
        Upper,
        Lower,
    }
    fn map_char(ch: char, region: Case, next: &mut Option<Case>) -> String {
        let mapped = match (*next, region) {
            (Some(Case::Upper), _) | (_, Case::Upper) => ch.to_uppercase().collect::<String>(),
            (Some(Case::Lower), _) | (_, Case::Lower) => ch.to_lowercase().collect::<String>(),
            _ => ch.to_string(),
        };
        *next = None;
        mapped
    }
    let group = |i: usize| -> &str { groups.get(i).and_then(|g| g.as_deref()).unwrap_or("") };
    let mut out = String::new();
    let mut region_case = Case::None;
    let mut next_case: Option<Case> = None;
    let push_text = |out: &mut String, s: &str, region: Case, next: &mut Option<Case>| {
        for ch in s.chars() {
            let mapped = map_char(ch, region, next);
            out.push_str(&mapped);
        }
    };
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        match c {
            '&' => push_text(&mut out, group(0), region_case, &mut next_case),
            '\\' => match chars.next() {
                Some(d @ '0'..='9') => {
                    let i = d as usize - '0' as usize;
                    push_text(&mut out, group(i), region_case, &mut next_case);
                }
                Some('u') => next_case = Some(Case::Upper),
                Some('l') => next_case = Some(Case::Lower),
                Some('U') => region_case = Case::Upper,
                Some('L') => region_case = Case::Lower,
                Some('E') => region_case = Case::None,
                Some('r') => out.push('\n'),
                Some('n') => out.push('\0'),
                Some(other) => push_text(&mut out, &other.to_string(), region_case, &mut next_case),
                None => out.push('\\'),
            },
            _ => push_text(&mut out, &c.to_string(), region_case, &mut next_case),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchOptions;

    fn run(text: &str, cmd_line: &str) -> ExOutcome {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        execute_ex(text, 0, &mut search, &cmd, &ctx, &mut |_, _, _| true)
    }

    #[test]
    fn parse_common_commands() {
        assert_eq!(
            parse_ex("w").unwrap(),
            ExCommand::Write {
                path: None,
                range: None,
            }
        );
        assert!(matches!(
            parse_ex("wq").unwrap(),
            ExCommand::WriteQuit {
                only_if_modified: false,
                ..
            }
        ));
        assert!(matches!(
            parse_ex("q!").unwrap(),
            ExCommand::Quit { force: true }
        ));
        assert!(matches!(parse_ex("noh").unwrap(), ExCommand::NoHighlight));
        // Vim's optional-suffix abbreviations `noh[l[s[e[arch]]]]`
        // (issue #526): `:nohls` used to be E492.
        for abbrev in ["nohl", "nohls", "nohlse", "nohlsearch"] {
            assert!(
                matches!(parse_ex(abbrev).unwrap(), ExCommand::NoHighlight),
                "{abbrev}"
            );
        }
        assert!(matches!(parse_ex("no").unwrap(), ExCommand::Unknown { .. }));
        assert!(matches!(parse_ex("2").unwrap(), ExCommand::GotoLine(_)));
        assert!(matches!(parse_ex("$").unwrap(), ExCommand::GotoLine(_)));
    }

    #[test]
    fn write_carries_explicit_range() {
        // Regression (issue #645): `:1,2w file` writes lines 1-2 only
        // in Vim; the range must survive parsing instead of being
        // silently dropped (whole-buffer write).
        match parse_ex("1,2w /tmp/x").unwrap() {
            ExCommand::Write { path, range } => {
                assert_eq!(path.as_deref(), Some("/tmp/x"));
                let range = range.expect("explicit range carried");
                assert_eq!(range.start.base, LineBase::Absolute(1));
                assert_eq!(range.end.base, LineBase::Absolute(2));
            }
            other => panic!("expected Write, got {other:?}"),
        }
        match parse_ex("w").unwrap() {
            ExCommand::Write { range, .. } => assert_eq!(range, None),
            other => panic!("expected Write, got {other:?}"),
        }
    }

    #[test]
    fn ranged_write_effect_carries_resolved_lines() {
        // The effect handed to the shell carries the resolved
        // 0-based inclusive line range (None = whole buffer).
        let out = run("a\nb\nc", ":2,3w /tmp/x");
        assert_eq!(
            out.effects,
            vec![ExEffect::Write {
                path: Some("/tmp/x".to_string()),
                range: Some((1, 2)),
            }]
        );
        let out = run("a\nb", ":w");
        assert_eq!(
            out.effects,
            vec![ExEffect::Write {
                path: None,
                range: None,
            }]
        );
        // :wq takes the same ranged write (plus quit).
        let out = run("a\nb\nc", ":1wq");
        assert_eq!(
            out.effects,
            vec![ExEffect::WriteQuit {
                only_if_modified: false,
                force: false,
                path: None,
                range: Some((0, 0)),
            }]
        );
    }

    #[test]
    fn no_range_allowed_commands_reject_explicit_range() {
        // Regression (issue #645): Vim E481 — `:2noh` must not
        // silently clear highlighting, and :q/:e take no range
        // either. Bare forms stay valid (covered elsewhere).
        for cmd in ["2noh", "1,2q", "2e foo.rs", "%noh"] {
            assert_eq!(
                parse_ex(cmd).err().as_deref(),
                Some("E481: No range allowed"),
                "{cmd}"
            );
        }
        assert!(parse_ex("noh").is_ok());
        assert!(parse_ex("q").is_ok());
        assert!(parse_ex("e foo.rs").is_ok());
    }

    #[test]
    fn substitute_global_and_single() {
        let out = run("foo bar foo\nfoo baz", ":%s/foo/qux/g");
        assert_eq!(out.text, "qux bar qux\nqux baz");
        assert_eq!(out.substituted, 3);
        let out = run("foo bar foo", ":s/foo/qux/");
        assert_eq!(out.text, "qux bar foo");
        let out = run("foo bar foo\nfoo baz", ":2s/foo/qux/");
        assert_eq!(out.text, "foo bar foo\nqux baz");
    }

    #[test]
    fn substitute_cursor_lands_on_last_changed_line() {
        // Vim-probed: after `:%s` the cursor sits on the first
        // non-blank of the LAST changed line (bottom-up apply used
        // to overwrite the remembered line with the earliest one).
        let out = run("foo bar\nfoo baz foo", ":%s/foo/x/");
        assert_eq!(out.text, "x bar\nx baz foo");
        assert_eq!(out.cursor, 6);
        let out = run("  foo bar\n  foo baz foo", ":%s/foo/x/");
        assert_eq!(out.text, "  x bar\n  x baz foo");
        assert_eq!(out.cursor, 10);
        let out = run("foo\nx\nfoo\nfoo", ":2,3s/foo/Y/");
        assert_eq!(out.text, "foo\nx\nY\nfoo");
        assert_eq!(out.cursor, 6);
    }

    #[test]
    fn substitute_single_with_multibyte_after_second_match() {
        // Regression (#412): a non-global :s stops at the second
        // match; the stop index must be a byte offset into the
        // rebuilt line, not its char count.
        let out = run("x = 1;x = 1;é", ":s/x/y/");
        assert_eq!(out.text, "y = 1;x = 1;é");
        assert_eq!(out.substituted, 1);
        let out = run("éé x x", ":s/x/y/");
        assert_eq!(out.text, "éé y x");
    }

    #[test]
    fn substitute_flags() {
        let out = run("FOO foo", ":s/foo/bar/gi");
        assert_eq!(out.text, "bar bar");
        let out = run("foo foo", ":s/foo/bar/gn");
        assert_eq!(out.text, "foo foo");
        assert_eq!(out.substituted, 2);
        assert_eq!(out.message.as_deref(), Some("2"));
        let out = run("foo foo", ":s/zzz/bar/");
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: zzz"));
        let out = run("foo foo", ":s/zzz/bar/e");
        assert_eq!(out.message, None);
    }

    #[test]
    fn substitute_dollar_matches_before_crlf() {
        // #744 sibling: :s matches per line, and a CRLF line's
        // trailing CR is line ending, not content — `foo$` matches
        // (Vim 9.1 dos), while an explicit `\r` never matches the
        // ending (E486 there too).
        let out = run("foo\r\nbar\r\n", ":%s/foo$/BAZ/");
        assert_eq!(out.text, "BAZ\r\nbar\r\n");
        assert_eq!(out.substituted, 1);
        let out = run("foo\r\nfoo\r\n", ":%s/^foo$/x/g");
        assert_eq!(out.text, "x\r\nx\r\n");
        assert_eq!(out.substituted, 2);
        let out = run("foo\r\n", ":%s/\\r//g");
        assert_eq!(out.text, "foo\r\n");
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: \\r"));
    }

    #[test]
    fn substitute_groups_and_ampersand() {
        let out = run("hello world", r":s/\(\w\+\) \(\w\+\)/\2 \1/");
        assert_eq!(out.text, "world hello");
        let out = run("hello world", r":s/\w\+/[&]/");
        assert_eq!(out.text, "[hello] world");
        let out = run("hello world", r":s/hello/\U&/");
        assert_eq!(out.text, "HELLO world");
        let out = run("ab cd", r":s/\w\+/\u&/");
        assert_eq!(out.text, "Ab cd");
    }

    #[test]
    fn substitute_empty_pattern_reuses_search() {
        let cmd = parse_ex(":s//baz/g").unwrap();
        let mut search = SearchState::default();
        search.set_pattern("foo", SearchDirection::Forward).unwrap();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let out = execute_ex("foo foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert_eq!(out.text, "baz baz");
    }

    #[test]
    fn substitute_sets_search_register() {
        let cmd = parse_ex(":s/foo/bar/").unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let _ = execute_ex("foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert_eq!(search.pattern(), "foo");
    }

    #[test]
    fn goto_lines() {
        let out = run("one\ntwo\nthree", ":2");
        assert_eq!(out.cursor, 4);
        let out = run("one\ntwo\nthree", ":$");
        assert_eq!(out.cursor, 8);
        let out = run("one\n  two\nthree", ":+1");
        // `.` at line 1 + 1 -> line 2, first non-blank.
        assert_eq!(out.cursor, 6);
    }

    #[test]
    fn quit_guards_modified() {
        let cmd = parse_ex("q").unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: true,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let out = execute_ex("x", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert!(out.effects.is_empty());
        assert!(out.message.unwrap().starts_with("E37"));
        let cmd = parse_ex("q!").unwrap();
        let out = execute_ex("x", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert_eq!(out.effects, vec![ExEffect::Quit]);
    }

    #[test]
    fn noh_clears_highlight_keeps_pattern() {
        let mut search = SearchState::default();
        search.set_options(crate::search::SearchOptions {
            hlsearch: true,
            ..crate::search::SearchOptions::default()
        });
        search.set_pattern("one", SearchDirection::Forward).unwrap();
        assert!(search.highlight_active());
        let cmd = parse_ex("noh").unwrap();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let out = execute_ex("one", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert_eq!(out.effects, vec![ExEffect::ClearHighlight]);
        assert!(!search.highlight_active());
        assert_eq!(search.pattern(), "one");
    }

    #[test]
    fn confirm_flag_consults_callback() {
        let cmd = parse_ex(":s/foo/bar/gc").unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let mut answers = vec![true, false].into_iter();
        let out = execute_ex("foo foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| {
            answers.next().unwrap_or(false)
        });
        assert_eq!(out.text, "bar foo");
        assert_eq!(out.substituted, 1);
    }

    #[test]
    fn substitute_empty_pattern_reuses_range_set_pattern() {
        // Regression (issue #715, Vim 9.1 probed): the address
        // range resolves first, so `:/foo/` sets @/='foo' and the
        // empty :s pattern reuses it — not the preset @/='bar'.
        let cmd = parse_ex(":/foo/s//BAZ/").unwrap();
        let mut search = SearchState::default();
        search.set_pattern("bar", SearchDirection::Forward).unwrap();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        // Cursor on the 'bar' line (char 4); /foo/ lands strictly
        // after it, on line 3.
        let out = execute_ex(
            "foo\nbar\nfoo",
            4,
            &mut search,
            &cmd,
            &ctx,
            &mut |_, _, _| true,
        );
        assert_eq!(out.text, "foo\nbar\nBAZ");
        assert_eq!(search.pattern(), "foo");
    }

    #[test]
    fn failed_substitute_still_sets_search_register() {
        // Regression (issue #715, Vim 9.1 probed): a not-found :s
        // stores its pattern in @/ anyway — with the `e` flag too.
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let mut search = SearchState::default();
        let cmd = parse_ex(":s/zzz/BAZ/").unwrap();
        let out = execute_ex("foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert!(out.message.unwrap().starts_with("E486"));
        assert_eq!(search.pattern(), "zzz");

        let mut search = SearchState::default();
        let cmd = parse_ex(":s/zzz/BAZ/e").unwrap();
        let out = execute_ex("foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        assert_eq!(out.message, None);
        assert_eq!(search.pattern(), "zzz");
    }

    #[test]
    fn confirm_flag_consults_in_document_order() {
        // Regression (issue #716, Vim 9.1 probed): confirmations
        // run top-down, so answers y,n,n replace only the first
        // line's match — planning is document-ordered even though
        // application splices bottom-up.
        let cmd = parse_ex(":%s/foo/bar/gc").unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let mut answers = vec![true, false, false].into_iter();
        let seen = std::cell::RefCell::new(Vec::new());
        let out = execute_ex(
            "foo one\nfoo two\nfoo three",
            0,
            &mut search,
            &cmd,
            &ctx,
            &mut |no, _, _| {
                seen.borrow_mut().push(no);
                answers.next().unwrap_or(false)
            },
        );
        assert_eq!(out.text, "bar one\nfoo two\nfoo three");
        assert_eq!(*seen.borrow(), vec![1, 2, 3]);
    }

    #[test]
    fn buffer_delete_parses_count_name_force_and_abbreviations() {
        // #532 (Vim 9.1 probed): bare :bd targets the current buffer.
        assert_eq!(
            parse_ex(":bd").unwrap(),
            ExCommand::BufferDelete {
                range: None,
                name: None,
                force: false,
            }
        );
        assert_eq!(
            parse_ex(":bdelete").unwrap(),
            ExCommand::BufferDelete {
                range: None,
                name: None,
                force: false,
            }
        );
        // `bd[elete]` truncations all parse (bare `b` is
        // `:buffer`, issue #739).
        for abbrev in ["bde", "bdel", "bdele", "bdelet"] {
            assert!(
                matches!(parse_ex(abbrev).unwrap(), ExCommand::BufferDelete { .. }),
                "{abbrev}"
            );
        }
        assert!(matches!(
            parse_ex(":b").unwrap(),
            ExCommand::BufferSwitch {
                range: None,
                name: None,
                force: false
            }
        ));
        // Leading count: the address parser's range carries the
        // buffer number (start == end for a single address). This
        // used to fall through to Unknown -> E492.
        assert!(matches!(
            parse_ex(":2bdelete").unwrap(),
            ExCommand::BufferDelete {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Absolute(2),
                        offset: 0,
                    },
                    end: LineExpr {
                        base: LineBase::Absolute(2),
                        offset: 0,
                    },
                }),
                name: None,
                force: false,
            }
        ));
        // Buffer-number ranges and `%` parse as ranges too.
        assert!(matches!(
            parse_ex(":1,3bd").unwrap(),
            ExCommand::BufferDelete {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Absolute(1),
                        ..
                    },
                    end: LineExpr {
                        base: LineBase::Absolute(3),
                        ..
                    },
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":%bd").unwrap(),
            ExCommand::BufferDelete {
                range: Some(AddressRange {
                    end: LineExpr {
                        base: LineBase::Dollar,
                        ..
                    },
                    ..
                }),
                ..
            }
        ));
        // Name argument, kept verbatim (never silently dropped).
        assert_eq!(
            parse_ex(":bd foo.txt").unwrap(),
            ExCommand::BufferDelete {
                range: None,
                name: Some("foo.txt".to_string()),
                force: false,
            }
        );
        // A numeric argument stays a name string; the shell resolves
        // buffer-number-or-name (Vim's own ambiguity there).
        assert!(matches!(
            parse_ex(":bd 2").unwrap(),
            ExCommand::BufferDelete {
                name: Some(ref n),
                ..
            } if n == "2"
        ));
        // `!` forces, with count and/or name alongside.
        assert_eq!(
            parse_ex(":bd! foo.txt").unwrap(),
            ExCommand::BufferDelete {
                range: None,
                name: Some("foo.txt".to_string()),
                force: true,
            }
        );
        assert!(matches!(
            parse_ex(":2bdelete! foo.txt").unwrap(),
            ExCommand::BufferDelete {
                name: Some(ref n),
                force: true,
                range: Some(_),
            } if n == "foo.txt"
        ));
        // Regression: a bare address is still a goto, not a :bd.
        assert!(matches!(parse_ex(":2").unwrap(), ExCommand::GotoLine(_)));
    }

    #[test]
    fn buffer_delete_executes_as_typed_effect() {
        // #532: the executor surfaces the target for the shell;
        // text/cursor are untouched and no E492 is reported. The
        // named form must NOT degrade to a bare current-buffer
        // delete (the old placeholder behaviour).
        let out = run("hello", ":bd foo.txt");
        assert_eq!(out.text, "hello");
        assert_eq!(out.message, None);
        assert_eq!(
            out.effects,
            vec![ExEffect::BufferDelete {
                range: None,
                name: Some("foo.txt".to_string()),
                force: false,
            }]
        );
        let out = run("hello", ":2bd");
        assert_eq!(out.message, None);
        assert!(matches!(
            out.effects.as_slice(),
            [ExEffect::BufferDelete {
                range: Some(_),
                name: None,
                force: false,
            }]
        ));
        let out = run("hello", ":bd");
        assert_eq!(
            out.effects,
            vec![ExEffect::BufferDelete {
                range: None,
                name: None,
                force: false,
            }]
        );
    }

    #[test]
    fn unknown_and_bad_flags_error() {
        let out = run("x", ":frobnicate");
        assert_eq!(
            out.message.as_deref(),
            Some("E492: Not an editor command: frobnicate")
        );
        assert!(parse_ex(":s/foo/bar/z").is_err());
    }

    fn run_marks(text: &str, cmd_line: &str, marks: &[(char, usize)]) -> ExOutcome {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks,
            shiftwidth: 8,
        };
        execute_ex(text, 0, &mut search, &cmd, &ctx, &mut |_, _, _| true)
    }

    fn run_with_last(text: &str, cmd_line: &str, last: Option<&str>) -> ExOutcome {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: last,
            marks: &[],
            shiftwidth: 8,
        };
        execute_ex(text, 0, &mut search, &cmd, &ctx, &mut |_, _, _| true)
    }

    #[test]
    fn mark_addresses_parse() {
        assert!(matches!(
            parse_ex(":'a,'bs/x/y/").unwrap(),
            ExCommand::Substitute {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Mark('a'),
                        ..
                    },
                    end: LineExpr {
                        base: LineBase::Mark('b'),
                        ..
                    },
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":'<,'>s/x/y/").unwrap(),
            ExCommand::Substitute {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Mark('<'),
                        ..
                    },
                    end: LineExpr {
                        base: LineBase::Mark('>'),
                        ..
                    },
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":''").unwrap(),
            ExCommand::GotoLine(LineExpr {
                base: LineBase::Mark('\''),
                ..
            })
        ));
        assert!(parse_ex(":' s/x/y/").is_err());
    }

    #[test]
    fn substitute_over_mark_and_visual_ranges() {
        let text = "aa x\nbb x\ncc x";
        let out = run_marks(text, ":'a,'bs/x/y/", &[('a', 1)]);
        assert_eq!(out.message.as_deref(), Some("E20: Mark not set"));
        assert_eq!(out.text, text);
        let out = run_marks(text, ":'a,'bs/x/y/", &[('a', 1), ('b', 2)]);
        assert_eq!(out.text, "aa x\nbb y\ncc y");
        let out = run_marks(text, ":'<,'>s/x/y/g", &[('<', 0), ('>', 0)]);
        assert_eq!(out.text, "aa y\nbb x\ncc x");
        // Backtick spelling resolves the same line.
        let out = run_marks(text, ":`a,$s/x/y/", &[('a', 2)]);
        assert_eq!(out.text, "aa x\nbb x\ncc y");
    }

    #[test]
    fn goto_mark_line_and_unset_mark_errors() {
        let out = run_marks("one\n  two\nthree", ":'a", &[('a', 1)]);
        assert_eq!(out.cursor, 6);
        let out = run_marks("one\ntwo", ":'z", &[]);
        assert_eq!(out.message.as_deref(), Some("E20: Mark not set"));
        assert_eq!(out.cursor, 0);
    }

    /// Runs a command with a chosen cursor/options/preset search
    /// pattern, returning the outcome and the mutated search state
    /// (pattern addresses read options and set `@/`).
    fn run_search(
        text: &str,
        cmd_line: &str,
        cursor: usize,
        options: SearchOptions,
        preset: Option<&str>,
    ) -> (ExOutcome, SearchState) {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::new(options);
        if let Some(p) = preset {
            search.set_pattern(p, SearchDirection::Forward).unwrap();
        }
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth: 8,
        };
        let out = execute_ex(text, cursor, &mut search, &cmd, &ctx, &mut |_, _, _| true);
        (out, search)
    }

    #[test]
    fn pattern_addresses_parse() {
        assert!(matches!(
            parse_ex(":/bb/s/bb/XX/g").unwrap(),
            ExCommand::Substitute {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Pattern {
                            pattern: ref p,
                            backward: false
                        },
                        offset: 0,
                    },
                    ..
                }),
                ..
            } if p == "bb"
        ));
        assert!(matches!(
            parse_ex(":?aa?,$s/x/y/").unwrap(),
            ExCommand::Substitute {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Pattern { backward: true, .. },
                        ..
                    },
                    ..
                }),
                ..
            }
        ));
        // Offsets apply after the found line.
        assert!(matches!(
            parse_ex(":/bb/+1").unwrap(),
            ExCommand::GotoLine(LineExpr {
                base: LineBase::Pattern { .. },
                offset: 1,
            })
        ));
        // An escaped delimiter is a literal; other escapes pass through.
        assert!(matches!(
            parse_ex(":/a\\/b/s/x/y/").unwrap(),
            ExCommand::Substitute {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Pattern { pattern: ref p, .. },
                        ..
                    },
                    ..
                }),
                ..
            } if p == "a/b"
        ));
        assert_eq!(
            parse_ex(":/bb").err().as_deref(),
            Some("E16: Invalid address")
        );
    }

    #[test]
    fn pattern_substitute_searches_strictly_below_cursor_line() {
        // Vim-probed (#421): the cursor line's own match is skipped;
        // the next matching line below is the address.
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let (out, search) = run_search(text, ":/bb/s/bb/XX/g", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "aa bb\ncc dd\nXX ee\nff gg");
        assert_eq!(out.substituted, 1);
        assert_eq!(search.pattern(), "bb");
        assert_eq!(search.direction(), SearchDirection::Forward);
    }

    #[test]
    fn pattern_goto_wraps_back_to_cursor_line() {
        // Only match is on the cursor line: wrapscan circles back.
        let text = "aa bb\ncc dd\nee ff";
        let (out, _) = run_search(text, ":/bb/", 6, SearchOptions::default(), None);
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn pattern_backward_searches_strictly_above() {
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let (out, search) = run_search(text, ":?bb?", 12, SearchOptions::default(), None);
        assert_eq!(out.cursor, 0);
        assert_eq!(search.pattern(), "bb");
        assert_eq!(search.direction(), SearchDirection::Backward);
        let (out, _) = run_search(text, ":?bb?,$s/ff/FF/", 12, SearchOptions::default(), None);
        assert_eq!(out.text, "aa bb\ncc dd\nbb ee\nFF gg");
    }

    #[test]
    fn pattern_address_offsets_apply_after_found_line() {
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let (out, _) = run_search(text, ":/bb/+1", 0, SearchOptions::default(), None);
        assert_eq!(out.cursor, 18);
        let (out, _) = run_search(text, ":/bb/-1", 0, SearchOptions::default(), None);
        assert_eq!(out.cursor, 6);
    }

    #[test]
    fn pattern_no_match_messages() {
        let text = "aa bb\ncc dd\nee ff";
        // wrapscan on: a full circle finds nothing -> E486.
        let (out, _) = run_search(text, ":/zz/s/a/b/", 0, SearchOptions::default(), None);
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: zz"));
        assert_eq!(out.text, text);
        // wrapscan off: hits the buffer edge first.
        let nowrap = SearchOptions {
            wrapscan: false,
            ..SearchOptions::default()
        };
        let (out, _) = run_search(text, ":/bb/s/bb/XX/", 0, nowrap, None);
        assert_eq!(
            out.message.as_deref(),
            Some("E385: Search hit BOTTOM without match for: bb")
        );
        assert_eq!(out.text, text);
        let (out, _) = run_search(text, ":?zz?s/a/b/", 0, nowrap, None);
        assert_eq!(
            out.message.as_deref(),
            Some("E384: Search hit TOP without match for: zz")
        );
    }

    #[test]
    fn multiline_pattern_address_matches_across_lines() {
        // Regression (issue #644): a pattern containing \n spans
        // lines; the address is the line the match STARTS on. Per-line
        // matching could never find it (no single line contains \n).
        let text = "l1\nfoo\nbar\nl4";
        let (out, _) = run_search(text, ":/foo\\nbar/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "l1\nbar\nl4");
        // Bare goto lands at the match-start line (offset of "foo").
        let (out, _) = run_search(text, ":/foo\\nbar/", 0, SearchOptions::default(), None);
        assert_eq!(out.cursor, 3);
        // Backward finds the same start line from below.
        let (out, _) = run_search(
            text,
            ":?foo\\nbar?",
            text.len(),
            SearchOptions::default(),
            None,
        );
        assert_eq!(out.cursor, 3);
    }

    #[test]
    fn multiline_global_selects_match_start_lines() {
        // Regression (issue #644): :g with a \n pattern selects each
        // line a match starts on (Vim semantics), not lines that
        // contain the whole pattern.
        let text = "a foo\nbar x\nmid\nfoo\nbar y";
        let (out, _) = run_search(text, ":g/foo\\nbar/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "bar x\nmid\nbar y");
    }

    #[test]
    fn overlapping_multiline_global_selects_every_start_line() {
        // Regression (issue #743, Vim 9.1 probed): :g/a\na/ on
        // "a\na\na" marks lines 1 and 2 — the second match starts
        // inside the first. A non-overlapping scan deletes only
        // the first line.
        let (out, _) = run_search("a\na\na\n", ":g/a\\na/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "a\n");
    }

    #[test]
    fn overlapping_pattern_addresses_find_inner_starts() {
        // Regression (issue #743, Vim 9.1 probed): backward from
        // the last line, ?a.\na? lands on the second overlapping
        // start ("a2"), not the first ("a1") a non-overlapping
        // scan would report.
        let text = "x\na1\na2\na3\ny";
        let (out, _) = run_search(
            text,
            ":?a.\\na?d",
            text.len(),
            SearchOptions::default(),
            None,
        );
        assert_eq!(out.text, "x\na1\na3\ny");
        // Forward from the top finds the first start; the bare
        // goto lands on its line.
        let (out, _) = run_search(text, ":/a.\\na/", 0, SearchOptions::default(), None);
        assert_eq!(out.cursor, 2);
    }

    #[test]
    fn crlf_pattern_address_dollar_anchor_matches() {
        // Regression (issue #644): in a CRLF buffer the trailing \r
        // is line-ending, not content, so $ anchors after "foo x".
        // Pre-fix the line text was "foo x\r" and /foo x$/ missed.
        let text = "l1\r\nfoo x\r\nbar\r\nl4";
        let (out, _) = run_search(text, ":/foo x$/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "l1\r\nbar\r\nl4");
        // Backward direction honors the same anchor.
        let (out, _) = run_search(
            text,
            ":?foo x$?",
            text.len(),
            SearchOptions::default(),
            None,
        );
        assert_eq!(out.cursor, 4);
    }

    #[test]
    fn crlf_global_dollar_anchor_matches() {
        // Regression (issue #644): :g candidates strip the CRLF's \r
        // the same way, so $-anchored patterns hit dos lines. The
        // surviving bytes keep their CRLF endings exactly.
        let text = "foo1\r\nbar\r\nfoo2\r\n";
        let (out, _) = run_search(text, ":g/foo.$/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "bar\r\n");
    }

    #[test]
    fn pattern_addresses_honour_case_options() {
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let insensitive = SearchOptions {
            ignorecase: true,
            ..SearchOptions::default()
        };
        let (out, _) = run_search(text, ":/BB/s/bb/XX/g", 0, insensitive, None);
        assert_eq!(out.text, "aa bb\ncc dd\nXX ee\nff gg");
        // smartcase: an uppercase pattern stays case-sensitive.
        let smart = SearchOptions {
            ignorecase: true,
            smartcase: true,
            ..SearchOptions::default()
        };
        let (out, _) = run_search(text, ":/BB/s/bb/XX/g", 0, smart, None);
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: BB"));
        assert_eq!(out.text, text);
    }

    #[test]
    fn pattern_empty_reuses_last_search_pattern() {
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let (out, _) = run_search(
            text,
            "://s/bb/XX/g",
            0,
            SearchOptions::default(),
            Some("bb"),
        );
        assert_eq!(out.text, "aa bb\ncc dd\nXX ee\nff gg");
        let (out, _) = run_search(text, "://", 0, SearchOptions::default(), None);
        assert_eq!(
            out.message.as_deref(),
            Some("E35: No previous regular expression")
        );
    }

    #[test]
    fn pattern_substitute_pattern_overwrites_address_pattern() {
        // Vim-probed: the address sets @/, then :s sets it again.
        let text = "aa bb\ncc dd\nbb cc\nff gg";
        let (out, search) = run_search(text, ":/bb/s/cc/DD/", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "aa bb\ncc dd\nbb DD\nff gg");
        assert_eq!(search.pattern(), "cc");
    }

    #[test]
    fn backwards_ranges_error_e493() {
        // Regression (#727, correcting #599): Vim 9.1 probed
        // directly — backwards ranges of every flavour are
        // `E493: Backwards range given` with the buffer
        // untouched, never swapped. (`:6,2d` and `:/ff/,/bb/d`
        // from line 1 both error; the swap expectation this
        // test previously encoded was wrong.) Line 0 is the
        // virtual line before 1, so `:1,0` is backwards while
        // `:0,2` stays legal.
        let text = "aa\nbb\ncc\ndd\nee\nff";
        let (out, _) = run_search(text, ":/ff/,/bb/d", 0, SearchOptions::default(), None);
        assert_eq!(out.message.as_deref(), Some("E493: Backwards range given"));
        assert_eq!(out.text, text);
        for cmd in [
            ":6,2d",
            ":3,1d",
            ":3,1y",
            ":3,1s/o/O/g",
            ":3,1g/o/d",
            ":1,0d",
        ] {
            let out = run(text, cmd);
            assert_eq!(out.text, text, "{cmd}");
            assert_eq!(
                out.message.as_deref(),
                Some("E493: Backwards range given"),
                "{cmd}"
            );
        }
        assert_eq!(run(text, ":0,2d").text, "cc\ndd\nee\nff");
    }

    #[test]
    fn global_resolves_range_before_setting_its_pattern() {
        // Regression (#599): Vim resolves the :g range first
        // (an empty // reuses the preset @/), then sets @/ to
        // the :g pattern. Setting @/ first resolved // against
        // cc and deleted the wrong line.
        let text = "aa x\nbb x\ncc x\ndd x";
        let (out, search) = run_search(text, "://g/cc/d", 0, SearchOptions::default(), Some("bb"));
        assert_eq!(out.text, text);
        assert_eq!(search.pattern(), "cc");
        // Empty :g pattern reuses the pattern the range set.
        let (out, search) = run_search(text, ":/aa/g//d", 0, SearchOptions::default(), Some("bb"));
        assert_eq!(out.text, "bb x\ncc x\ndd x");
        assert_eq!(search.pattern(), "aa");
    }

    #[test]
    fn failed_pattern_address_sets_search_pattern() {
        // Regression (#599): Vim stores the pattern in @/ even
        // when it is not found, so a following // reuses it
        // (and fails the same way) instead of the older preset.
        let text = "l1\nl2\nl3\nl4\nl5";
        let (out, search) = run_search(text, ":/zz/", 0, SearchOptions::default(), Some("l2"));
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: zz"));
        assert_eq!(search.pattern(), "zz");
    }

    #[test]
    fn pattern_address_smartcase_counts_non_ascii_uppercase() {
        // Regression (#599): É is uppercase for smartcase, so
        // the address is case-sensitive and wraps back to its
        // own line instead of the lowercase match above it.
        let text = "éclair\nÉclair\nzz";
        let options = SearchOptions {
            ignorecase: true,
            smartcase: true,
            ..SearchOptions::default()
        };
        let (out, _) = run_search(text, ":/É/", 7, options, None);
        assert_eq!(out.cursor, 7);
    }

    #[test]
    fn out_of_range_command_addresses_error_e16() {
        // Regression (#598): a command-following address outside the
        // buffer is E16 in Vim, not a silent clamp to the edge line
        // (`:1,999d` used to delete the whole buffer).
        let five = "l1\nl2\nl3\nl4\nl5";
        for cmd in [":1,999d", ":999d", ":$+1d", ":2m999", ":999s/l5/L5/"] {
            let out = run(five, cmd);
            assert_eq!(out.text, five, "{cmd}");
            assert_eq!(out.message.as_deref(), Some("E16: Invalid range"), "{cmd}");
        }
        // The typed-count prefill shape `2:s/...` on the last line
        // (`. , .+1`) errors the same way instead of substituting it.
        let (out, _) = run_search(five, ":.+1s/l5/L5/", 12, SearchOptions::default(), None);
        assert_eq!(out.text, five);
        assert_eq!(out.message.as_deref(), Some("E16: Invalid range"));
    }

    #[test]
    fn zero_and_offset_addresses_at_the_edge_stay_legal() {
        // Result exactly line 0 (1-based) is legal in Vim: `:1-1d`
        // and `:0d` both address the first line.
        let five = "l1\nl2\nl3\nl4\nl5";
        assert_eq!(run(five, ":1-1d").text, "l2\nl3\nl4\nl5");
        assert_eq!(run(five, ":0d").text, "l2\nl3\nl4\nl5");
    }

    #[test]
    fn pattern_address_offsets_still_clamp() {
        // Vim clamps pattern-base offsets even with a command.
        let text = "l1\nl2 foo\nl3\nl4\nl5";
        assert_eq!(run(text, ":/foo/+999d").text, "l1\nl2 foo\nl3\nl4");
    }

    #[test]
    fn goto_overflow_and_underflow_error_e16() {
        // Regression (#727): bare goto overflow is E16 with no
        // move in Vim 9.1 (`:99`, `:1+99`, `:$+1` all error and
        // the cursor stays) — it does not clamp to the last
        // line. Underflow below line 0 is E16 too. (Pattern-base
        // offsets still clamp; see
        // `pattern_address_offsets_still_clamp`.)
        let five = "l1\nl2\nl3\nl4\nl5";
        for cmd in [":999", ":1+99", ":$+1", ":1-2", ":-5"] {
            let out = run(five, cmd);
            assert_eq!(out.text, five, "{cmd}");
            assert_eq!(out.cursor, 0, "{cmd}");
            assert_eq!(out.message.as_deref(), Some("E16: Invalid range"), "{cmd}");
        }
        // In-range gotos still land: `:5` last line, `:0` line 1.
        assert_eq!(run(five, ":5").cursor, 12);
        assert_eq!(run(five, ":0").cursor, 0);
    }

    #[test]
    fn pattern_delete_and_regex_pattern() {
        let text = "aa bb\ncc dd\nbb ee\nff gg";
        let (out, _) = run_search(text, ":/bb/d", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "aa bb\ncc dd\nff gg");
        let (out, _) = run_search(text, ":/b./s/bb/XX/g", 0, SearchOptions::default(), None);
        assert_eq!(out.text, "aa bb\ncc dd\nXX ee\nff gg");
    }

    #[test]
    fn substitute_ampersand_flag_reuses_global() {
        // Vim-probed pair: `:s/a/b/g` then `:s/b/c/&` replaces all.
        let out = run_with_last("b b b", ":s/b/c/&", Some("/a/b/g"));
        assert_eq!(out.text, "c c c");
        assert_eq!(out.substituted, 3);
        // The remembered body carries the effective (merged) flags.
        assert_eq!(out.last_substitute.as_deref(), Some("/b/c/g"));
    }

    #[test]
    fn substitute_ampersand_flag_reuses_case_but_typed_wins() {
        // Reused `i`: lowercase pattern matches uppercase text.
        let out = run_with_last("X", ":s/x/w/&", Some("/x/Q/i"));
        assert_eq!(out.text, "w");
        // `I` typed after `&` overrides the reused `i`.
        let out = run_with_last("X", ":s/x/w/&I", Some("/x/Q/i"));
        assert_eq!(out.text, "X");
        assert_eq!(out.message.as_deref(), Some("E486: Pattern not found: x"));
    }

    #[test]
    fn substitute_ampersand_flag_merges_typed_flags() {
        // `&n` with a previous `g`: counts every match, changes none.
        let out = run_with_last("y y", ":s/y/z/&n", Some("/x/y/g"));
        assert_eq!(out.text, "y y");
        assert_eq!(out.substituted, 2);
        assert_eq!(out.message.as_deref(), Some("2"));
    }

    #[test]
    fn substitute_ampersand_flag_without_previous_is_noop() {
        let out = run("a a", ":s/a/b/&");
        assert_eq!(out.text, "b a");
        assert_eq!(out.last_substitute.as_deref(), Some("/a/b/"));
    }

    #[test]
    fn buffer_window_tab_navigation_parses() {
        // Issue #739: Vim-probed progressive abbreviations.
        for name in ["bn", "bne", "bnex", "bnext"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::BufferNext),
                "{name}"
            );
        }
        for name in ["bp", "bpr", "bpre", "bprev", "bprevious"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::BufferPrevious),
                "{name}"
            );
        }
        for name in ["bf", "bfi", "bfir", "bfirst"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::BufferFirst),
                "{name}"
            );
        }
        for name in ["bl", "bla", "blast"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::BufferLast),
                "{name}"
            );
        }
        for name in ["b", "bu", "buf", "buffer"] {
            assert!(
                matches!(
                    parse_ex(&format!("{name} foo.txt")).unwrap(),
                    ExCommand::BufferSwitch {
                        name: Some(ref n),
                        ..
                    } if n == "foo.txt"
                ),
                "{name}"
            );
        }
        // The leading address is a buffer number, verbatim.
        match parse_ex("2buffer").unwrap() {
            ExCommand::BufferSwitch { range, .. } => {
                let range = range.expect("range");
                assert_eq!(range.start.base, LineBase::Absolute(2));
                assert_eq!(range.start.offset, 0);
            }
            other => panic!("expected BufferSwitch, got {other:?}"),
        }
        for name in ["sp", "spl", "split"] {
            assert!(
                matches!(
                    parse_ex(name).unwrap(),
                    ExCommand::Split {
                        vertical: false,
                        path: None
                    }
                ),
                "{name}"
            );
        }
        for name in ["vs", "vsp", "vsplit"] {
            assert!(
                matches!(
                    parse_ex(name).unwrap(),
                    ExCommand::Split {
                        vertical: true,
                        path: None
                    }
                ),
                "{name}"
            );
        }
        assert!(matches!(
            parse_ex("split foo.txt").unwrap(),
            ExCommand::Split {
                vertical: false,
                path: Some(ref p)
            } if p == "foo.txt"
        ));
        for name in ["cl", "clo", "close"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::WindowClose),
                "{name}"
            );
        }
        for name in ["on", "onl", "only"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::WindowOnly),
                "{name}"
            );
        }
        for name in ["tabn", "tabnext"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::TabNext),
                "{name}"
            );
        }
        for name in ["tabp", "tabprev", "tabprevious"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::TabPrevious),
                "{name}"
            );
        }
        for name in ["tabf", "tabfirst"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::TabFirst),
                "{name}"
            );
        }
        for name in ["tabl", "tablast"] {
            assert!(
                matches!(parse_ex(name).unwrap(), ExCommand::TabLast),
                "{name}"
            );
        }
        // `:split`/`:close`/`:only`/`:tab*` take no range.
        for cmd in ["2split", "1,2close", "2only", "2tabnext"] {
            assert_eq!(
                parse_ex(cmd).unwrap_err(),
                "E481: No range allowed",
                "{cmd}"
            );
        }
        // `:bnext` accepts (and drops) a leading address.
        assert!(matches!(parse_ex("2bnext").unwrap(), ExCommand::BufferNext));
    }

    #[test]
    fn buffer_window_tab_navigation_executes_to_shell_commands() {
        // Issue #739: the same command ids `gt`/`<C-w>` emit.
        let cases: [(&str, &[ExEffect]); 10] = [
            (":bnext", &[ExEffect::Command("buffer.nextTab")]),
            (":bprevious", &[ExEffect::Command("buffer.previousTab")]),
            (":bfirst", &[ExEffect::Command("buffer.firstTab")]),
            (":blast", &[ExEffect::Command("buffer.lastTab")]),
            (":split", &[ExEffect::Command("window.splitBelow")]),
            (":vsplit", &[ExEffect::Command("window.splitRight")]),
            (":close", &[ExEffect::Command("window.close")]),
            (":only", &[ExEffect::Command("window.closeOthers")]),
            (":tabnext", &[ExEffect::Command("buffer.nextTab")]),
            (":tablast", &[ExEffect::Command("buffer.lastTab")]),
        ];
        for (cmd, want) in cases {
            let out = run("one\ntwo", cmd);
            assert_eq!(out.effects.as_slice(), want, "{cmd}");
            assert_eq!(out.text, "one\ntwo", "{cmd}");
            assert_eq!(out.message, None, "{cmd}");
        }
        // `:split file` splits first, then edits the file.
        let out = run("one\ntwo", ":vsplit foo.txt");
        assert_eq!(
            out.effects.as_slice(),
            [
                ExEffect::Command("window.splitRight"),
                ExEffect::Edit {
                    path: Some("foo.txt".to_string()),
                    force: false,
                },
            ]
            .as_slice()
        );
        // `:buffer` carries its target verbatim.
        let out = run("one", ":buffer foo.txt");
        assert_eq!(
            out.effects.as_slice(),
            [ExEffect::BufferSwitch {
                range: None,
                name: Some("foo.txt".to_string()),
                force: false,
            }]
            .as_slice()
        );
    }

    #[test]
    fn substitute_tilde_uses_previous_replacement() {
        // Vim-probed: `:s/foo/bar/` then `:s/foo/~/` reuses "bar",
        // and the remembered body stores the resolved replacement.
        let first = run("foo foo", ":s/foo/bar/");
        assert_eq!(first.text, "bar foo");
        let out = run_with_last(&first.text, ":s/foo/~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "bar bar");
        assert_eq!(out.last_substitute.as_deref(), Some("/foo/bar/"));
    }

    #[test]
    fn substitute_tilde_chain_stays_resolved() {
        // Vim-probed: after `:s/baz/~/` the previous replacement is
        // the resolved "baz", so a second `~` still yields "baz".
        let first = run("foo bar", ":s/foo/baz/");
        let second = run_with_last(&first.text, ":s/baz/~/", first.last_substitute.as_deref());
        assert_eq!(second.text, "baz bar");
        let out = run_with_last(&second.text, ":s/bar/~/", second.last_substitute.as_deref());
        assert_eq!(out.text, "baz baz");
    }

    #[test]
    fn substitute_tilde_without_previous_is_empty() {
        let out = run("foo", ":s/foo/~/");
        assert_eq!(out.text, "");
    }

    #[test]
    fn substitute_tilde_honours_case_operators() {
        let first = run("foo", ":s/foo/bar/");
        let out = run_with_last(
            &first.text,
            ":s/bar/\\U~/",
            first.last_substitute.as_deref(),
        );
        assert_eq!(out.text, "BAR");
    }

    #[test]
    fn substitute_escaped_tilde_is_literal() {
        // A failed substitute still stores its replacement (Vim).
        let first = run("foo", ":s/zz/baz/");
        assert_eq!(first.text, "foo");
        let out = run_with_last(&first.text, ":s/foo/\\~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "~");
    }

    #[test]
    fn substitute_tilde_reexpands_previous_template() {
        // Vim-probed: the previous replacement is spliced in as
        // template text — `\1` and `&` in it act on the new match.
        let first = run("fx", ":s/(f)oo/\\1x/");
        let out = run_with_last(&first.text, ":s/fx/~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "x");
        // Vim-probed identically: `(a)` is literal parens in magic
        // mode, so this stores "&-&" via the failed substitute;
        // the next `~` expands `&` against the "cd" match.
        let first = run("ab cd", ":s/(a)b/&-&/");
        assert_eq!(first.text, "ab cd");
        let out = run_with_last(&first.text, ":s/cd/~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "ab cd-cd");
    }

    #[test]
    fn substitute_pattern_tilde_matches_previous_replacement_literally() {
        // Vim-probed: pattern `~` is the previous replacement as
        // literal text — "b.r" does not match "bxr".
        let first = run("b.r bxr", ":s/foo/b.r/");
        let out = run_with_last(&first.text, ":s/~/x/", first.last_substitute.as_deref());
        assert_eq!(out.text, "x bxr");
    }

    #[test]
    fn substitute_double_backslash_then_tilde() {
        let first = run("foo", ":s/zz/baz/");
        let out = run_with_last(
            &first.text,
            ":s/foo/\\\\~/",
            first.last_substitute.as_deref(),
        );
        assert_eq!(out.text, "\\baz");
    }

    #[test]
    fn substitute_pattern_tilde_inside_class_is_literal() {
        // Vim-probed: `[~]` is a class matching `~`, so the
        // previous replacement ("bar") must not be spliced in.
        let first = run("a ~ b bar", ":s/foo/bar/");
        let out = run_with_last(&first.text, ":s/[~]/Y/", first.last_substitute.as_deref());
        assert_eq!(out.text, "a Y b bar");
        // Negated class and multi-member class behave the same.
        let out = run_with_last("~ x", ":s/[^~]/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "~Yx");
        let out = run_with_last("a ~ b", ":s/[a~]/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "Y ~ b");
        // `]` as the first class member is literal, `~` stays in.
        let out = run_with_last("a ~ b ]", ":s/[]~]/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "a Y b ]");
    }

    #[test]
    fn substitute_pattern_escaped_tilde_is_literal_in_magic() {
        let out = run_with_last("~ bar", ":s/\\~/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "Y bar");
        // The remembered pattern carries the literal tilde.
        assert_eq!(out.last_substitute.as_deref(), Some("/~/Y/"));
    }

    #[test]
    fn substitute_pattern_tilde_is_magic_dependent() {
        // Vim-probed under `nomagic` and via `\M`/`\V` prefixes:
        // bare `~` is literal there and `\~` expands instead.
        let out = run_with_last("~ bar", ":s/\\M~/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "Y bar");
        let out = run_with_last("~ bar", ":s/\\M\\~/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "~ Y");
        let out = run_with_last("~ bar", ":s/\\V~/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "Y bar");
        let out = run_with_last("bar ~", ":s/\\V\\~/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "Y ~");
        // Very magic expands bare `~` (and `[` still opens a class).
        let out = run_with_last("foo bar", ":s/\\v~/x/", Some("/foo/bar/"));
        assert_eq!(out.text, "foo x");
        let out = run_with_last("a ~ b", ":s/\\v[~]/Y/", Some("/foo/bar/"));
        assert_eq!(out.text, "a Y b");
    }

    #[test]
    fn substitute_pattern_tilde_escapes_previous_per_mode() {
        // Very magic: a literal `(` in the previous replacement
        // must not open a group.
        let out = run_with_last("a(b aab", ":s/\\v~/x/", Some("/zz/a(b/"));
        assert_eq!(out.text, "x aab");
        // Magic: the previous `\1` is literal text, not a backref
        // (and not a pattern error).
        let out = run_with_last("a\\1 ax", ":s/~/x/", Some("/zz/a\\1/"));
        assert_eq!(out.text, "x ax");
    }

    #[test]
    fn substitute_tilde_previous_containing_delimiter_survives() {
        // Previous replacement holds a literal `/` (typed `a\/b`):
        // both splice sides survive the remembered-body round trip.
        let first = run("foo", ":s/zz/a\\/b/");
        let out = run_with_last(&first.text, ":s/foo/~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "a/b");
        assert_eq!(out.last_substitute.as_deref(), Some("/foo/a\\/b/"));
        // Pattern side matches the literal `a/b`, and the stored
        // body re-parses to the same pattern for a bare `:s`.
        let first = run("a/b axb", ":s/zz/a\\/b/");
        let out = run_with_last(&first.text, ":s/~/x/", first.last_substitute.as_deref());
        assert_eq!(out.text, "x axb");
        assert_eq!(out.last_substitute.as_deref(), Some("/a\\/b/x/"));
        let out = run_with_last("a/b", ":s", out.last_substitute.as_deref());
        assert_eq!(out.text, "x");
    }

    #[test]
    fn substitute_tilde_previous_containing_tilde() {
        // Previous replacement is an escaped (literal) tilde: the
        // splice inserts `\~`, which expands to a literal `~`
        // and is stored resolved for the next chain step.
        let first = run("foo", ":s/zz/\\~/");
        let out = run_with_last(&first.text, ":s/foo/~/", first.last_substitute.as_deref());
        assert_eq!(out.text, "~");
        assert_eq!(out.last_substitute.as_deref(), Some("/foo/\\~/"));
    }

    #[test]
    fn substitute_tilde_replacement_ignores_pattern_magic_prefix() {
        // Vim-probed: `\V`/`\M` in the pattern do not change the
        // replacement reading — `~` still expands, `\~` is literal.
        let out = run_with_last("foo", ":s/\\Vfoo/~/", Some("/zz/bar/"));
        assert_eq!(out.text, "bar");
        let out = run_with_last("foo", ":s/\\Mfoo/\\~/", Some("/zz/bar/"));
        assert_eq!(out.text, "~");
    }

    #[test]
    fn substitute_tilde_keeps_crlf_line_endings() {
        // #786 interplay: planning strips the CR, splices the
        // resolved replacement, and restores the CR per line.
        let first = run("foo\r\nfoo\r\n", ":s/zz/bar/");
        let out = run_with_last(&first.text, ":%s/foo/~/g", first.last_substitute.as_deref());
        assert_eq!(out.text, "bar\r\nbar\r\n");
    }

    #[test]
    fn substitute_ampersand_flag_must_lead() {
        match parse_ex(":s/a/b/g&") {
            Err(e) => assert_eq!(e, "E488: Trailing characters: &"),
            Ok(cmd) => panic!("expected E488, got {cmd:?}"),
        }
        assert!(matches!(
            parse_ex(":s/a/b/&g").unwrap(),
            ExCommand::Substitute {
                flags: SubFlags {
                    reuse_last: true,
                    global: true,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn delete_parses_and_executes() {
        assert!(matches!(
            parse_ex(":2d").unwrap(),
            ExCommand::Delete { register: None, .. }
        ));
        assert!(matches!(
            parse_ex(":d a").unwrap(),
            ExCommand::Delete {
                register: Some(RegisterName::Named('a')),
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":d \"a").unwrap(),
            ExCommand::Delete {
                register: Some(RegisterName::Named('a')),
                ..
            }
        ));
        // Middle line: text, cursor on the following line, payload.
        let out = run("one\ntwo\nthree", ":2d");
        assert_eq!(out.text, "one\nthree");
        assert_eq!(out.cursor, 4);
        assert_eq!(
            out.deleted,
            Some((RegisterName::Unnamed, "two".to_string()))
        );
        // Last line: no phantom trailing newline left behind.
        let out = run("one\ntwo\nthree", ":3d");
        assert_eq!(out.text, "one\ntwo");
        assert_eq!(out.deleted.unwrap().1, "three");
        // Whole buffer.
        let out = run("one\ntwo", ":%d");
        assert_eq!(out.text, "");
        assert_eq!(out.deleted.unwrap().1, "one\ntwo");
        // Range delete joins payload lines without trailing newline.
        let out = run("a\nb\nc\nd", ":2,3d");
        assert_eq!(out.text, "a\nd");
        assert_eq!(out.deleted.unwrap().1, "b\nc");
    }

    #[test]
    fn bare_write_effects_carry_current_filename() {
        // Issue #684: a bare `:w`/`:wq`/`:x` must carry the current
        // file name, not `path: None`; an explicit argument still
        // wins, and an unnamed buffer stays `None`.
        let exec = |cmd_line: &str, filename: Option<&str>| {
            let mut search = SearchState::default();
            let cmd = parse_ex(cmd_line).unwrap();
            let ctx = ExContext {
                filename,
                modified: true,
                last_substitute: None,
                marks: &[],
                shiftwidth: 8,
            };
            execute_ex("code\n", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true).effects
        };
        let named = Some("/aoc/src/main/java/Day15.java");
        assert_eq!(
            exec(":w", named),
            vec![ExEffect::Write {
                path: named.map(ToString::to_string),
                range: None
            }]
        );
        assert_eq!(
            exec(":wq", named),
            vec![ExEffect::WriteQuit {
                only_if_modified: false,
                force: false,
                path: named.map(ToString::to_string),
                range: None
            }]
        );
        assert_eq!(
            exec(":x", named),
            vec![ExEffect::WriteQuit {
                only_if_modified: true,
                force: false,
                path: named.map(ToString::to_string),
                range: None
            }]
        );
        assert_eq!(
            exec(":w other.java", named),
            vec![ExEffect::Write {
                path: Some("other.java".to_string()),
                range: None
            }]
        );
        assert_eq!(
            exec(":w", None),
            vec![ExEffect::Write {
                path: None,
                range: None
            }]
        );
    }

    #[test]
    fn move_copy_yank_parse_and_execute() {
        // Parsing: spellings, destinations, argument errors.
        assert!(matches!(
            parse_ex(":m .+1").unwrap(),
            ExCommand::Move { .. }
        ));
        assert!(matches!(
            parse_ex(":move $").unwrap(),
            ExCommand::Move { .. }
        ));
        assert!(matches!(parse_ex(":2t.").unwrap(), ExCommand::Copy { .. }));
        assert!(matches!(
            parse_ex(":copy 3").unwrap(),
            ExCommand::Copy { .. }
        ));
        assert!(matches!(parse_ex(":co 3").unwrap(), ExCommand::Copy { .. }));
        assert!(matches!(
            parse_ex(":1,2yank a").unwrap(),
            ExCommand::Yank {
                register: Some(RegisterName::Named('a')),
                ..
            }
        ));
        assert!(parse_ex(":m").is_err(), "destination required");
        assert!(parse_ex(":2t").is_err(), "destination required");
        assert!(parse_ex(":2t. junk").is_err(), "trailing characters");

        // Move down past the destination line.
        let out = run("a\nb\nc\nd", ":2m4");
        assert_eq!(out.text, "a\nc\nd\nb");
        assert_eq!(out.cursor, 6, "cursor on the moved line");
        // Relative destination from the cursor line.
        let out = run("a\nb\nc\nd", ":m .+1");
        assert_eq!(out.text, "b\na\nc\nd");
        assert_eq!(out.cursor, 2);
        // After line 1 is where the block already sits: a no-op
        // move (cursor still lands on the block's first line).
        let out = run("a\nb\nc\nd", ":2,3m1");
        assert_eq!(out.text, "a\nb\nc\nd");
        assert_eq!(out.cursor, 2);
        // Address 0 is the top of the buffer.
        let out = run("a\nb\nc\nd", ":2,3m0");
        assert_eq!(out.text, "b\nc\na\nd");
        assert_eq!(out.cursor, 0);
        // Offsets on address 0 go through the same E16 check as
        // every other command address (issue #636): `0-1` and
        // `0+999` used to clamp silently to the edges.
        for cmd in [":2m0-1", ":1m0+999", ":1t0-1", ":1t0+999"] {
            let out = run("a\nb\nc\nd", cmd);
            assert_eq!(out.text, "a\nb\nc\nd", "{cmd}");
            assert_eq!(out.message.as_deref(), Some("E16: Invalid range"), "{cmd}");
        }
        // ...while in-range 0 offsets land exactly where the
        // equivalent plain address would (`0+1` == line 1).
        let out = run("a\nb\nc\nd", ":3m0+1");
        assert_eq!(out.text, "a\nc\nb\nd");
        let out = run("a\nb\nc\nd", ":1t0+4");
        assert_eq!(out.text, "a\nb\nc\nd\na");
        // Into itself: E134, unchanged.
        let out = run("a\nb\nc\nd", ":2,3m2");
        assert_eq!(out.text, "a\nb\nc\nd");
        assert!(
            out.message.as_deref().unwrap_or("").starts_with("E134"),
            "{out:?}"
        );
        // Full spelling, `$` destination.
        let out = run("a\nb\nc", ":move $");
        assert_eq!(out.text, "b\nc\na");

        // Copy keeps the originals; copying into the range works.
        let out = run("a\nb\nc\nd", ":1t3");
        assert_eq!(out.text, "a\nb\nc\na\nd");
        assert_eq!(out.cursor, 6, "cursor on the first copied line");
        let out = run("a\nb\nc\nd", ":2t2");
        assert_eq!(out.text, "a\nb\nb\nc\nd");

        // Yank reports linewise text and changes nothing.
        let out = run("a\nb\nc", ":2y");
        assert_eq!(out.text, "a\nb\nc");
        assert_eq!(out.yanked, Some((RegisterName::Unnamed, "b".to_string())));
        let out = run("a\nb\nc", ":1,2y a");
        assert_eq!(out.yanked.unwrap().1, "a\nb");
        assert!(out.deleted.is_none());
    }

    /// Runs a command with a chosen cursor and `shiftwidth`
    /// (the range commands of #629 read it from the context).
    fn run_at(text: &str, cmd_line: &str, cursor: usize, shiftwidth: usize) -> ExOutcome {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
            shiftwidth,
        };
        execute_ex(text, cursor, &mut search, &cmd, &ctx, &mut |_, _, _| true)
    }

    #[test]
    fn join_parses_and_executes() {
        // Parsing: `j[oin]` truncations, the `!` flag, ranges.
        for name in ["j", "jo", "joi", "join"] {
            assert!(
                matches!(
                    parse_ex(&format!(":1,3{name}")).unwrap(),
                    ExCommand::Join { .. }
                ),
                "{name}"
            );
        }
        assert_eq!(
            parse_ex(":1,3join!").unwrap(),
            ExCommand::Join {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Absolute(1),
                        offset: 0,
                    },
                    end: LineExpr {
                        base: LineBase::Absolute(3),
                        offset: 0,
                    },
                }),
                force: true,
            }
        );
        assert_eq!(
            parse_ex(":1,3join foo").err().as_deref(),
            Some("E488: Trailing characters: foo")
        );

        let text = "one two\n  three\nfour\n  five six.";
        // Explicit range (issue probe `:1,3j`): leading blanks of
        // joined lines drop, one space separates them.
        let out = run(text, ":1,3j");
        assert_eq!(out.text, "one two three four\n  five six.");
        assert_eq!(out.cursor, 0);
        assert_eq!(out.message, None);
        // No range: cursor line and the next one.
        let out = run(text, ":join");
        assert_eq!(out.text, "one two three\nfour\n  five six.");
        // Single address: that line and the next.
        let out = run(text, ":2join");
        assert_eq!(out.text, "one two\n  three four\n  five six.");
        assert_eq!(out.cursor, 10, "first non-blank of line 2");
        // Whole buffer; a reversed range is E493 (#727), untouched.
        assert_eq!(run(text, ":%join").text, "one two three four five six.");
        let out = run(text, ":3,1join");
        assert_eq!(out.text, text);
        assert_eq!(out.message.as_deref(), Some("E493: Backwards range given"));
        // Cursor lands on the first non-blank of the joined line,
        // wherever it started in the range.
        let out = run_at("  aaa\nbbb\nccc", ":1,3join", 5, 8);
        assert_eq!(out.text, "  aaa bbb ccc");
        assert_eq!(out.cursor, 2);
        // `!` concatenates verbatim: leading blanks kept, no space.
        let out = run(text, ":1,3join!");
        assert_eq!(out.text, "one two  threefour\n  five six.");
        let out = run(text, ":join!");
        assert_eq!(out.text, "one two  three\nfour\n  five six.");
        // Spacing edges (Vim-probed): existing trailing blanks
        // are kept and suppress the inserted space; empty and
        // blank-only lines contribute nothing.
        assert_eq!(run("foo \nbar", ":1,2join").text, "foo bar");
        assert_eq!(run("foo  \nbar", ":1,2join").text, "foo  bar");
        assert_eq!(run("foo\t\nbar", ":1,2join").text, "foo\tbar");
        assert_eq!(run("foo\n\nbar", ":1,3join").text, "foo bar");
        assert_eq!(run("foo\n   \nbar", ":1,3join").text, "foo bar");
        assert_eq!(run("\nbar\nbaz", ":1,3join").text, "bar baz");
        assert_eq!(run("foo\n\tbar", ":1,2join").text, "foo bar");
        // 'joinspaces' (Vim default): two spaces after `.`/`!`/`?`,
        // one elsewhere; trailing spaces after a sentence end top
        // up to two; an empty line consumes the sentence extra.
        assert_eq!(run("end.\nnext line", ":1,2join").text, "end.  next line");
        assert_eq!(run("end!\nnext", ":1,2join").text, "end!  next");
        assert_eq!(run("end?\nnext", ":1,2join").text, "end?  next");
        assert_eq!(run("end:\nnext", ":1,2join").text, "end: next");
        assert_eq!(run("end. \nnext", ":1,2join").text, "end.  next");
        assert_eq!(run("end.  \nnext", ":1,2join").text, "end.  next");
        assert_eq!(run("end.\n\nnext", ":1,3join").text, "end. next");
        assert_eq!(run("end.\"\nnext", ":1,2join").text, "end.\" next");
        // A single last line joins nothing; the cursor keeps its
        // column on that line (clamped).
        let out = run("a\nb\nc", ":$join");
        assert_eq!(out.text, "a\nb\nc");
        assert_eq!(out.cursor, 4);
        let out = run_at("aaa\n  bbb", ":join", 7, 8);
        assert_eq!(out.text, "aaa\n  bbb");
        assert_eq!(out.cursor, 7);
        // Out-of-buffer ranges are E16, unchanged (issue #598 rules).
        let out = run("a\nb", ":1,999join");
        assert_eq!(out.text, "a\nb");
        assert_eq!(out.message.as_deref(), Some("E16: Invalid range"));
    }

    #[test]
    fn shift_parses_and_executes() {
        // Parsing: the bare `>`/`<` words (no alphabetic name),
        // run-length step counts, and argument errors.
        assert_eq!(
            parse_ex(":>").unwrap(),
            ExCommand::Shift {
                range: None,
                right: true,
                times: 1,
            }
        );
        assert!(matches!(
            parse_ex(":1,2>>").unwrap(),
            ExCommand::Shift {
                right: true,
                times: 2,
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":<<").unwrap(),
            ExCommand::Shift {
                right: false,
                times: 2,
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":> >").unwrap(),
            ExCommand::Shift { times: 2, .. }
        ));
        assert!(!matches!(
            parse_ex(":1,2>").unwrap(),
            ExCommand::Unknown { .. }
        ));
        assert_eq!(
            parse_ex(":1,2>foo").err().as_deref(),
            Some("E488: Trailing characters: foo")
        );
        assert_eq!(
            parse_ex(":1,2>!").err().as_deref(),
            Some("E477: No ! allowed")
        );
        assert_eq!(
            parse_ex(":><").err().as_deref(),
            Some("E488: Trailing characters: <")
        );

        // Right shift by shiftwidth (4 here): spaces at line
        // starts, empty lines stay empty, blank-only lines grow.
        let out = run_at("foo\n\nbar", ":%>", 0, 4);
        assert_eq!(out.text, "    foo\n\n    bar");
        assert_eq!(out.cursor, 13, "first non-blank of the last line");
        let out = run_at("foo\n   \nbar", ":%>", 0, 4);
        assert_eq!(out.text, "    foo\n       \n    bar");
        // No range: the cursor line only.
        let out = run_at("a\nb", ":>", 2, 4);
        assert_eq!(out.text, "a\n    b");
        assert_eq!(out.cursor, 6);
        // Doubled word shifts twice; typed ranges restrict lines.
        let out = run_at("foo", ":>>", 0, 4);
        assert_eq!(out.text, "        foo");
        let out = run_at("a\nb\nc", ":2>", 0, 4);
        assert_eq!(out.text, "a\n    b\nc");
        // Default context width (8), like `>>`: spaces, no tab.
        let out = run("foo\nbar", ":1,2>");
        assert_eq!(out.text, "        foo\n        bar");
        // Left shift drops up to shiftwidth columns of leading
        // blanks; a tab counts as one step (mirrors `<<`).
        let out = run_at("    foo\n  bar\nbaz", ":1,2<", 0, 4);
        assert_eq!(out.text, "foo\nbar\nbaz");
        assert_eq!(out.cursor, 4, "first non-blank of the last line");
        assert_eq!(run_at("  foo", ":<", 0, 4).text, "foo");
        assert_eq!(run_at("\tfoo", ":<", 0, 4).text, "foo");
        assert_eq!(run_at("        foo", ":<<", 0, 4).text, "foo");
        assert_eq!(run_at("   \n  x", ":%<", 0, 4).text, "\nx");
        assert_eq!(run_at("foo", ":<", 0, 4).text, "foo");
        // Reversed ranges are E493 (#727); out-of-buffer are E16.
        let out = run_at("a\nb\nc", ":3,1>", 0, 4);
        assert_eq!(out.text, "a\nb\nc");
        assert_eq!(out.message.as_deref(), Some("E493: Backwards range given"));
        let out = run_at("a\nb", ":1,999>", 0, 4);
        assert_eq!(out.text, "a\nb");
        assert_eq!(out.message.as_deref(), Some("E16: Invalid range"));
        // A missing comma side before a shift word defaults to `.`.
        assert!(matches!(
            parse_ex(":1,>").unwrap(),
            ExCommand::Shift { range: Some(_), .. }
        ));
    }

    #[test]
    fn print_parses_and_executes() {
        // Parsing: `p[rint]` truncations and the count argument.
        for name in ["p", "pr", "pri", "prin", "print"] {
            assert!(
                matches!(
                    parse_ex(&format!(":2{name}")).unwrap(),
                    ExCommand::Print { .. }
                ),
                "{name}"
            );
        }
        assert_eq!(
            parse_ex(":printf").unwrap(),
            ExCommand::Unknown {
                name: "printf".to_string()
            }
        );
        assert!(matches!(
            parse_ex(":1,2print 3").unwrap(),
            ExCommand::Print { count: Some(3), .. }
        ));
        assert_eq!(
            parse_ex(":print 0").err().as_deref(),
            Some("E939: Positive count required")
        );
        assert_eq!(
            parse_ex(":1print!").err().as_deref(),
            Some("E477: No ! allowed")
        );
        assert_eq!(
            parse_ex(":print 2x").err().as_deref(),
            Some("E488: Trailing characters: x")
        );
        assert_eq!(
            parse_ex(":print foo").err().as_deref(),
            Some("E488: Trailing characters: foo")
        );

        let text = "one two\n  three\nfour\n  five six.";
        // Issue probe `:1p`: message only, text unchanged, cursor
        // at the (single) printed line's start.
        let out = run(text, ":1p");
        assert_eq!(out.text, text);
        assert_eq!(out.message.as_deref(), Some("one two"));
        assert_eq!(out.cursor, 0);
        // No range: the cursor line; cursor to its line start.
        let out = run_at(text, ":print", 10, 8);
        assert_eq!(out.message.as_deref(), Some("  three"));
        assert_eq!(out.cursor, 8);
        // Range: all of it, cursor to the last printed line.
        let out = run(text, ":1,3print");
        assert_eq!(out.message.as_deref(), Some("one two\n  three\nfour"));
        assert_eq!(out.cursor, 16);
        let out = run(text, ":%print");
        assert_eq!(
            out.message.as_deref(),
            Some("one two\n  three\nfour\n  five six.")
        );
        assert_eq!(out.cursor, 21);
        // Reversed ranges are E493 (#727).
        let out = run(text, ":3,1print");
        assert_eq!(out.message.as_deref(), Some("E493: Backwards range given"));
        // Count form: N lines starting at the range's last line.
        let out = run_at(text, ":print 2", 0, 8);
        assert_eq!(out.message.as_deref(), Some("one two\n  three"));
        assert_eq!(out.cursor, 8);
        let out = run(text, ":1,2print 2");
        assert_eq!(out.message.as_deref(), Some("  three\nfour"));
        assert_eq!(out.cursor, 16);
        let out = run(text, ":3print 99");
        assert_eq!(out.message.as_deref(), Some("four\n  five six."));
        assert_eq!(out.cursor, 21);
        // An empty line prints as an empty (but present) message.
        let out = run("\nx", ":1print");
        assert_eq!(out.message.as_deref(), Some(""));
        assert_eq!(out.cursor, 0);
        // Out-of-buffer ranges are E16, unchanged.
        let out = run(text, ":999print");
        assert_eq!(out.text, text);
        assert_eq!(out.message.as_deref(), Some("E16: Invalid range"));
    }

    #[test]
    fn address_blanks_are_accepted() {
        // Issue #643 (Vim 9.1): blanks may appear after the colon,
        // around the range comma, and around offset signs/digits.
        // The engine used to report E16/E492 for all of these.
        assert_eq!(run("a\nb\nc\nd", ":1, 3d").text, "d");
        assert_eq!(run("a\nb\nc\nd", ":1 ,3d").text, "d");
        assert_eq!(run("a\nb\nc\nd", ":1 , 3d").text, "d");
        assert_eq!(run("a\nb\nc\nd", ":1,\t2d").text, "c\nd");
        assert_eq!(run("a\nb\nc\nd", ": 2d").text, "a\nc\nd");
        assert_eq!(run("a\nb\nc\nd", ":2 +1d").text, "a\nb\nd");
        assert_eq!(run("a\nb\nc\nd", ":2+ 1d").text, "a\nb\nd");
        assert_eq!(run("a\nb\nc\nd", ":2 + 1d").text, "a\nb\nd");
        // Destination addresses in :move/:copy take blanks too.
        assert_eq!(run("a\nb\nc\nd", ":1m3 -1").text, "b\na\nc\nd");
        assert_eq!(run("a\nb\nc\nd", ":1m 3").text, "b\nc\na\nd");

        // A missing side of the comma defaults to the cursor line
        // (.): leading `,2` starts at `.`, trailing `2,` ends at `.`.
        assert!(matches!(
            parse_ex(":,2d").unwrap(),
            ExCommand::Delete {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Dot,
                        offset: 0
                    },
                    end: LineExpr {
                        base: LineBase::Absolute(2),
                        ..
                    },
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_ex(":2,d").unwrap(),
            ExCommand::Delete {
                range: Some(AddressRange {
                    start: LineExpr {
                        base: LineBase::Absolute(2),
                        ..
                    },
                    end: LineExpr {
                        base: LineBase::Dot,
                        offset: 0
                    },
                }),
                ..
            }
        ));
        // Cursor on line 3 (char 4): `,2d` is backwards
        // (. = line 3 > 2) — E493 untouched in Vim (issue #727;
        // this used to pin the swap behaviour); `1,d` is
        // forward and deletes lines 1..3.
        let (out, _) = run_search("a\nb\nc\nd", ":,2d", 4, SearchOptions::default(), None);
        assert_eq!(out.text, "a\nb\nc\nd");
        assert_eq!(out.message.as_deref(), Some("E493: Backwards range given"));
        let (out, _) = run_search("a\nb\nc\nd", ":1,d", 4, SearchOptions::default(), None);
        assert_eq!(out.text, "d");

        // A missing side followed by neither a command letter nor
        // the end of the line is still E16, not a silent default.
        assert_eq!(
            parse_ex(":1,!").err().as_deref(),
            Some("E16: Invalid address")
        );
        assert_eq!(
            parse_ex(":,!").err().as_deref(),
            Some("E16: Invalid address")
        );
    }

    #[test]
    fn global_parses() {
        assert!(matches!(
            parse_ex(":g/foo/d").unwrap(),
            ExCommand::Global {
                pattern: p,
                invert: false,
                cmd: c,
                ..
            } if p == "foo" && c == "d"
        ));
        assert!(matches!(
            parse_ex(":v/foo/d").unwrap(),
            ExCommand::Global { invert: true, .. }
        ));
        assert!(matches!(
            parse_ex(":g!/foo/d").unwrap(),
            ExCommand::Global { invert: true, .. }
        ));
        // Inner command keeps its own delimiters.
        assert!(matches!(
            parse_ex(":g/foo/s/a/b/g").unwrap(),
            ExCommand::Global { cmd: c, .. } if c == "s/a/b/g"
        ));
        // Escaped delimiter inside the pattern.
        assert!(matches!(
            parse_ex(r":g/foo\/x/d").unwrap(),
            ExCommand::Global { pattern: p, .. } if p == "foo/x"
        ));
        // Letter/space delimiters are E146 (Vim-probed wording).
        assert_eq!(
            parse_ex(":g foo d").unwrap_err(),
            "E146: Regular expressions can't be delimited by letters"
        );
        assert!(matches!(
            parse_ex(":1,2g/foo/d").unwrap(),
            ExCommand::Global { range: Some(_), .. }
        ));
    }

    #[test]
    fn global_executes_pure_inner() {
        let out = run("foo1\nbar\nfoo2", ":g/foo/s/foo/FOO/g");
        assert_eq!(out.text, "FOO1\nbar\nFOO2");
        assert_eq!(out.cursor, 9); // last matched line, column 0
        let out = run("foo1\nbar\nfoo2", ":v/foo/d");
        assert_eq!(out.text, "foo1\nfoo2");
        assert_eq!(out.deleted, Some((RegisterName::Unnamed, "bar".into())));
        let out = run("foo1\nbar\nfoo2", ":g!/foo/d");
        assert_eq!(out.text, "foo1\nfoo2");
        // A typed range restricts the candidate lines (probed).
        let out = run("foo1\nfoo2\nfoo3", ":1,2g/foo/d");
        assert_eq!(out.text, "foo3");
        let out = run("foo1\nfoo2\nfoo3", ":2,3g/foo/d");
        assert_eq!(out.text, "foo1");
        // Inner errors are suppressed; later lines still process.
        let out = run("foobar\nfoo\nbarfoo", ":g/foo/s/bar/XX/");
        assert_eq!(out.text, "fooXX\nfoo\nXXfoo");
        assert_eq!(out.message, None);
    }

    #[test]
    fn global_empty_cmd_prints() {
        let out = run("foo1\nbar\nfoo2", ":g/foo/");
        assert_eq!(out.text, "foo1\nbar\nfoo2");
        assert_eq!(out.message.as_deref(), Some("foo1\nfoo2"));
        assert_eq!(out.cursor, 9);
        let out = run("foo1\nbar", ":g/zzz/");
        assert_eq!(out.message, None);
        assert_eq!(out.cursor, 0);
    }

    #[test]
    fn normal_parses_and_execute_ex_declines() {
        assert!(matches!(
            parse_ex(":2normal A!").unwrap(),
            ExCommand::Normal {
                keys: k,
                ..
            } if k == "A!"
        ));
        // Separator blanks are not keys; inner blanks survive.
        assert!(matches!(
            parse_ex(":normal  ix").unwrap(),
            ExCommand::Normal { keys: k, .. } if k == "ix"
        ));
        assert_eq!(
            parse_ex(":normal").unwrap_err(),
            "E471: Argument required: normal"
        );
        let out = run("aa", ":normal A!");
        assert_eq!(out.text, "aa");
        assert_eq!(
            out.message.as_deref(),
            Some("E492: Not an editor command: normal")
        );
    }
}
