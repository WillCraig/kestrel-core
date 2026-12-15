//! `:` ex commands: parsing and execution for the common set
//! (`:w`, `:q`, `:wq`/`:x`, `:e`, `:s///` with flags, `:<line>`, `:noh`).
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
//! (`:.,$s`, `:1,2+1s`), and mark addresses (`'a`, `` `a ``,
//! `'<,'>`, `''`) resolved against [`ExContext::marks`] (an unset
//! mark reports `E20: Mark not set`). Pattern addresses (`:/pat/`)
//! are not supported in this layer.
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
//! `\n` NUL (as in Vim), `\&` literal `&`, `\\` literal backslash.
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
//! let ctx = ExContext { filename: None, modified: false, last_substitute: None, marks: &[] };
//! let out = execute_ex("foo bar foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| true);
//! assert_eq!(out.text, "qux bar qux");
//! assert_eq!(out.substituted, 2);
//! ```

use crate::register::splice;
use crate::search::{
    case_sensitivity, compile_with_case, CaseSensitivity, SearchDirection, SearchState,
};
use crate::text::*;

/// A line address expression: a base plus a signed offset, e.g. `2+3`,
/// `$`, `.`, `+1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineExpr {
    /// The base line kind.
    pub base: LineBase,
    /// Signed offset added to the base (in lines).
    pub offset: i64,
}

/// The anchor of a [`LineExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressRange {
    /// First address.
    pub start: LineExpr,
    /// Second address (same as `start` for a single address).
    pub end: LineExpr,
}

impl AddressRange {
    /// Resolves to inclusive 0-based `(first, last)` line indices.
    /// Errs with Vim's `E20: Mark not set` when either end names a
    /// mark absent from `mark_lines`.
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
        let a = self.start.resolve(cursor_line, line_count, mark_lines);
        let b = self.end.resolve(cursor_line, line_count, mark_lines);
        Ok((a.min(b), a.max(b)))
    }
}

/// Resolves `range` against `text`/`cursor` (the marks-aware form
/// of [`AddressRange::resolve`] used by executors that hold the
/// buffer, including the VimState `:g`/`:normal` layer).
pub(crate) fn resolve_range_lines(
    range: &AddressRange,
    text: &str,
    cursor: usize,
    mark_lines: &[(char, usize)],
) -> Result<(usize, usize), String> {
    let chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cursor_line = line_of(&chars, cursor.min(chars.len()));
    range.resolve(cursor_line, ranges.len(), mark_lines)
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
    /// `:w [file]`, `:write`.
    Write {
        /// Optional path argument.
        path: Option<String>,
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
    },
    /// `:e[!] [file]`, `:edit[!]`.
    Edit {
        /// Optional path (a lone `%` expands to the current file).
        path: Option<String>,
        /// `!` — discard changes without writing.
        force: bool,
    },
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
    /// `:<line>` (also `:$`, `:.`, `:+n` …): go to a line.
    GotoLine(LineExpr),
    /// `:noh`, `:nohlsearch`.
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
    let (name, args) = split_command_name(rest);
    let (name, force) = match name.strip_suffix('!') {
        Some(n) => (n, true),
        None => (name, false),
    };
    let args = args.trim();
    Ok(match name {
        "w" | "write" => ExCommand::Write {
            path: nonempty(args),
        },
        "q" | "quit" => ExCommand::Quit { force },
        "wq" => ExCommand::WriteQuit {
            force,
            only_if_modified: false,
            path: nonempty(args),
        },
        "x" => ExCommand::WriteQuit {
            force,
            only_if_modified: true,
            path: nonempty(args),
        },
        "e" | "edit" => ExCommand::Edit {
            path: nonempty(args),
            force,
        },
        "noh" | "nohlsearch" => ExCommand::NoHighlight,
        "s" | "substitute" => parse_substitute(range, args)?,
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

/// Parses an optional address (or `a,b` / `%`) prefix. Returns the
/// range and the unconsumed remainder.
fn parse_address_range(s: &str) -> Result<(Option<AddressRange>, &str), String> {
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
    let (Some(first), rest1) = parse_line_expr(s)? else {
        return Ok((None, s));
    };
    if let Some(rest2) = rest1.strip_prefix(',') {
        let (Some(second), rest3) = parse_line_expr(rest2)? else {
            return Err("E16: Invalid address".into());
        };
        return Ok((
            Some(AddressRange {
                start: first,
                end: second,
            }),
            rest3,
        ));
    }
    Ok((
        Some(AddressRange {
            start: first,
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
            (LineBase::Absolute(n.max(1)), &s[digits..])
        }
        Some('$') => (LineBase::Dollar, &s[1..]),
        Some('.') => (LineBase::Dot, &s[1..]),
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
        let bytes = rest.as_bytes();
        match bytes.first().copied() {
            Some(b'+') | Some(b'-') => {
                let sign: i64 = if bytes[0] == b'-' { -1 } else { 1 };
                let digits: usize = rest[1..].chars().take_while(|c| c.is_ascii_digit()).count();
                let n: i64 = if digits == 0 {
                    1
                } else {
                    rest[1..1 + digits]
                        .parse()
                        .map_err(|_| "E16: Invalid address".to_string())?
                };
                offset = offset.saturating_add(sign * n);
                rest = &rest[1 + digits..];
            }
            _ => break,
        }
    }
    Ok((Some(LineExpr { base, offset }), rest))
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

/// What the shell must do after an ex command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExEffect {
    /// Write the buffer (`:w`); `path` overrides the file name.
    Write {
        /// Target path, if `:w file` named one.
        path: Option<String>,
    },
    /// Quit the buffer/window (`:q`).
    Quit,
    /// Write-then-quit (`:wq`, `:x`).
    WriteQuit {
        /// `:x` writes only when modified; `:wq` always writes.
        only_if_modified: bool,
        /// `!` was given.
        force: bool,
        /// Optional `:wq file` path.
        path: Option<String>,
    },
    /// Open/reload a file (`:e`).
    Edit {
        /// Path to open (`None` = reload current).
        path: Option<String>,
        /// `!` discards unsaved changes.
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
        }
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
    match cmd {
        ExCommand::Write { path } => ExOutcome {
            effects: vec![ExEffect::Write { path: path.clone() }],
            ..ExOutcome::unchanged(text, cursor)
        },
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
        } => ExOutcome {
            effects: vec![ExEffect::WriteQuit {
                only_if_modified: *only_if_modified,
                force: *force,
                path: path.clone(),
            }],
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
                let ranges = line_ranges(&chars_all);
                let cur_line = line_of(&chars_all, cursor);
                let li = expr.resolve(cur_line, ranges.len(), ctx.marks);
                ExOutcome {
                    cursor: first_nonblank(&chars_all, ranges[li]),
                    ..ExOutcome::unchanged(text, cursor)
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
            *range,
            pattern,
            replacement,
            *flags,
            *repeat_last,
            ctx,
            confirm,
        ),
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
        let flags = merge_reused_flags(flags, ctx.last_substitute.and_then(parse_substitute_body));
        let remember = body_to_string(pattern, replacement, &flags);
        (
            pattern.to_string(),
            replacement.to_string(),
            flags,
            remember,
        )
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
    let mut chars: Vec<char> = text.chars().collect();
    let ranges = line_ranges(&chars);
    let cur_line = line_of(&chars, cursor);
    let (first, last) = match range {
        Some(r) => match resolve_range_lines(&r, text, cursor, ctx.marks) {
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
    let mut substituted = 0usize;
    let mut match_no = 0usize;
    let mut printed_lines: Vec<String> = Vec::new();
    let mut first_sub_line: Option<usize> = None;
    // Work bottom-up line by line so offsets in earlier lines stay put.
    for li in (first..=last).rev() {
        let (ls, le) = ranges[li];
        let line_text: String = chars[ls..le].iter().collect();
        let mut rebuilt = String::new();
        let mut last_byte = 0usize;
        let mut line_count = 0usize;
        let mut spans: Vec<(usize, usize, Vec<Option<String>>)> = Vec::new();
        for caps in re.captures_iter(&line_text) {
            let whole = caps.get(0).unwrap();
            let groups: Vec<Option<String>> = caps
                .iter()
                .map(|g| g.map(|m| m.as_str().to_string()))
                .collect();
            spans.push((whole.start(), whole.end(), groups));
        }
        for (idx, (ms, me, groups)) in spans.into_iter().enumerate() {
            if !flags.global && idx > 0 {
                rebuilt.push_str(&line_text[last_byte..]);
                // Byte length, not the char count `le - ls`: the
                // trailing append below slices `line_text` by
                // bytes, and a char count lands mid-char (or
                // short) on multibyte lines (#412).
                last_byte = line_text.len();
                break;
            }
            match_no += 1;
            let repl = expand_replacement(&groups, &replacement);
            let accept = if flags.confirm {
                confirm(match_no, &line_text[ms..me], &repl)
            } else {
                true
            };
            if flags.count_only {
                substituted += 1;
                continue;
            }
            if accept {
                rebuilt.push_str(&line_text[last_byte..ms]);
                rebuilt.push_str(&repl);
                last_byte = me;
                line_count += 1;
                first_sub_line = Some(li);
            }
        }
        if flags.count_only {
            // Counting happened in the match loop above.
        } else if line_count > 0 {
            rebuilt.push_str(&line_text[last_byte..]);
            substituted += line_count;
            if flags.print_lines {
                printed_lines.push(rebuilt.clone());
            }
            let new_line: Vec<char> = rebuilt.chars().collect();
            splice(&mut chars, ls..le, &new_line);
        }
    }
    printed_lines.reverse();
    if substituted == 0 && !flags.count_only {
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
    let new_cursor = match first_sub_line {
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

    fn run(text: &str, cmd_line: &str) -> ExOutcome {
        let cmd = parse_ex(cmd_line).unwrap();
        let mut search = SearchState::default();
        let ctx = ExContext {
            filename: None,
            modified: false,
            last_substitute: None,
            marks: &[],
        };
        execute_ex(text, 0, &mut search, &cmd, &ctx, &mut |_, _, _| true)
    }

    #[test]
    fn parse_common_commands() {
        assert_eq!(parse_ex("w").unwrap(), ExCommand::Write { path: None });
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
        assert!(matches!(
            parse_ex("nohlsearch").unwrap(),
            ExCommand::NoHighlight
        ));
        assert!(matches!(parse_ex("2").unwrap(), ExCommand::GotoLine(_)));
        assert!(matches!(parse_ex("$").unwrap(), ExCommand::GotoLine(_)));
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
        };
        let mut answers = vec![true, false].into_iter();
        let out = execute_ex("foo foo", 0, &mut search, &cmd, &ctx, &mut |_, _, _| {
            answers.next().unwrap_or(false)
        });
        assert_eq!(out.text, "bar foo");
        assert_eq!(out.substituted, 1);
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
}
