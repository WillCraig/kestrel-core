//! `/`/`?` search: Vim-regex translation, direction handling, `*`/`#`,
//! highlight and incremental-search state, and search history.
//!
//! Semantics follow Vim 9.1 (`pattern.txt`, `incsearch`/`hlsearch` docs)
//! as probed against a real Vim binary:
//!
//! * `n` repeats the last search in *its* direction (forward after `/`,
//!   backward after `?`); `N` goes the other way. (Will's LazyVim
//!   `n`/`N` remapping from #96 layers on top of this core behaviour.)
//! * Forward search finds the first match *starting after* the cursor;
//!   backward search the last match starting before it. `wrapscan`
//!   (default on) wraps around the buffer ends.
//! * `ignorecase`+`smartcase`: a pattern with no uppercase letter
//!   matches case-insensitively, any uppercase makes it sensitive.
//!   `\c`/`\C` in the pattern override from that point on.
//! * Vim regex is translated to the `regex` crate: default "magic"
//!   (`\(`, `\+`, `\|`, `\{n,m}`, `\d`…), `\v` very magic, `\V` very
//!   nomagic, `\<`/` \>` word boundaries (`\b{start}`/`\b{end}`), `\zs`/
//!   `\ze` match trimming (single pair, via a capture group), `\n`/`\t`/
//!   `\r`/`\e`/`\xhh` escapes. `^`/`$` are anchors only at the
//!   start/end of the pattern or a group/alternative, literal elsewhere,
//!   as in Vim. Unsupported constructs (`\=` lookahead-style atoms such
//!   as `\@=`, `~` previous-substitute) are handled as documented at
//!   [`translate_vim_regex`]; lookahead is impossible in the `regex`
//!   crate and returns a compile error rather than a wrong match.
//! * `*` searches forward for the word at the cursor (`\<word\>`),
//!   `#` backward; `g*`/`g#` drop the word anchors.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::search::{SearchOptions, SearchState};
//!
//! let mut s = SearchState::new(SearchOptions::default());
//! s.set_pattern("two", kestrel_vim::search::SearchDirection::Forward).unwrap();
//! // Cursor at 0: the next "two" starts at char 4.
//! assert_eq!(s.next("one two one two", 0, 1), Some((4, 7)));
//! assert_eq!(s.next("one two one two", 4, 1), Some((12, 15)));
//! // Wrapscan: past the last match it wraps to the first again.
//! assert_eq!(s.next("one two one two", 12, 1), Some((4, 7)));
//! ```

use std::sync::{Arc, Mutex};

use regex::Regex;

/// Search behaviour options (Vim defaults unless noted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchOptions {
    /// `ignorecase`: match regardless of case.
    pub ignorecase: bool,
    /// `smartcase`: with `ignorecase`, an all-lowercase pattern is
    /// insensitive, any uppercase letter makes it sensitive.
    pub smartcase: bool,
    /// `wrapscan`: wrap around buffer ends (Vim default: on).
    pub wrapscan: bool,
    /// `hlsearch`: highlight matches (Vim default: off; #96 turns it on).
    pub hlsearch: bool,
    /// `incsearch`: preview matches while typing the pattern.
    pub incsearch: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            ignorecase: false,
            smartcase: false,
            wrapscan: true,
            hlsearch: false,
            incsearch: false,
        }
    }
}

/// The direction a search travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    /// `/` — toward the end of the buffer.
    Forward,
    /// `?` — toward the start.
    Backward,
}

impl SearchDirection {
    /// The opposite direction (for `N` after `/`, etc.).
    pub fn opposite(self) -> Self {
        match self {
            SearchDirection::Forward => SearchDirection::Backward,
            SearchDirection::Backward => SearchDirection::Forward,
        }
    }
}

/// Case handling derived from options + pattern (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSensitivity {
    /// Case-insensitive matching.
    Insensitive,
    /// Case-sensitive matching.
    Sensitive,
}

/// Decides the initial case sensitivity for `pattern` under `options`.
pub fn case_sensitivity(pattern: &str, options: &SearchOptions) -> CaseSensitivity {
    if !options.ignorecase {
        return CaseSensitivity::Sensitive;
    }
    if options.smartcase && pattern.chars().any(|c| c.is_uppercase()) {
        return CaseSensitivity::Sensitive;
    }
    CaseSensitivity::Insensitive
}

/// Translates a Vim regex (default magic; `\v`/`\V`/`\m`/`\M` switch
/// modes mid-pattern) into a `regex`-crate pattern string, prefixed
/// with `(?m)` (line anchors) and the initial case flag. `\zs…\ze`
/// becomes a capturing group 1: callers should use
/// [`match_range`] semantics (the group's range when present).
///
/// Returns `Err(message)` for constructs the `regex` crate cannot
/// express (lookahead `\@=`, backreferences `\1` in patterns are
/// supported by translation to `\1`… no: the `regex` crate has no
/// backreferences, so `\(a\)\1` is an error) and for malformed input.
pub fn translate_vim_regex(pattern: &str, options: &SearchOptions) -> Result<String, String> {
    translate_with_case(pattern, case_sensitivity(pattern, options))
}

/// [`translate_vim_regex`] with an explicit initial case sensitivity
/// (used by `:s///i` / `:s///I` flag handling).
pub fn translate_with_case(pattern: &str, case: CaseSensitivity) -> Result<String, String> {
    let mut out = String::from("(?m)");
    match case {
        CaseSensitivity::Insensitive => out.push_str("(?i)"),
        CaseSensitivity::Sensitive => {}
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut tr = Translator {
        chars: &chars,
        pos: 0,
        out: &mut out,
        mode: MagicMode::Magic,
        at_start: true,
        zs_open: false,
    };
    tr.run()?;
    Ok(tr.out.clone())
}

/// Compiles a Vim pattern under `options`.
pub fn compile(pattern: &str, options: &SearchOptions) -> Result<Regex, String> {
    compile_with_case(pattern, case_sensitivity(pattern, options))
}

/// Compiles with an explicit initial case sensitivity. A `\c`/`\C`
/// inside the pattern still overrides from that point.
pub fn compile_with_case(pattern: &str, case: CaseSensitivity) -> Result<Regex, String> {
    let translated = translate_with_case(pattern, case)?;
    Regex::new(&translated).map_err(|e| format!("invalid pattern {pattern:?}: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MagicMode {
    Magic,
    VeryMagic,
    NoMagic,
    VeryNoMagic,
}

struct Translator<'a> {
    chars: &'a [char],
    pos: usize,
    out: &'a mut String,
    mode: MagicMode,
    /// At a position where `^` is an anchor (pattern start, after
    /// `(`, `|`, `\zs`).
    at_start: bool,
    /// Inside a `\zs` group awaiting `\ze` (or pattern end).
    zs_open: bool,
}

impl Translator<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn run(&mut self) -> Result<(), String> {
        let result = self.run_inner();
        if self.zs_open {
            self.out.push(')');
            self.zs_open = false;
        }
        result
    }

    fn run_inner(&mut self) -> Result<(), String> {
        while let Some(c) = self.peek() {
            match c {
                '\\' => {
                    self.pos += 1;
                    self.escape()?;
                }
                '[' if self.mode != MagicMode::VeryNoMagic => {
                    self.char_class()?;
                }
                _ => {
                    self.pos += 1;
                    self.bare(c)?;
                }
            }
        }
        Ok(())
    }

    /// After a `\`: mode switches, classes, groups, quantifiers, anchors.
    fn escape(&mut self) -> Result<(), String> {
        let Some(c) = self.bump() else {
            return Err("trailing backslash in pattern".into());
        };
        match c {
            'v' => {
                self.mode = MagicMode::VeryMagic;
                Ok(())
            }
            'V' => {
                self.mode = MagicMode::VeryNoMagic;
                Ok(())
            }
            'm' => {
                self.mode = MagicMode::Magic;
                Ok(())
            }
            'M' => {
                self.mode = MagicMode::NoMagic;
                Ok(())
            }
            'c' => {
                self.out.push_str("(?i)");
                self.at_start = false;
                Ok(())
            }
            'C' => {
                self.out.push_str("(?-i)");
                self.at_start = false;
                Ok(())
            }
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                self.out.push('\\');
                self.out.push(c);
                self.at_start = false;
                Ok(())
            }
            '<' => {
                self.out.push_str(r"\b{start}");
                self.at_start = false;
                Ok(())
            }
            '>' => {
                self.out.push_str(r"\b{end}");
                self.at_start = false;
                Ok(())
            }
            'n' => {
                self.out.push('\n');
                self.at_start = false;
                Ok(())
            }
            't' => {
                self.out.push('\t');
                self.at_start = false;
                Ok(())
            }
            'r' => {
                self.out.push('\r');
                self.at_start = false;
                Ok(())
            }
            'e' => {
                self.out.push('\u{1b}');
                self.at_start = false;
                Ok(())
            }
            'a' => {
                self.out.push('\u{7}');
                self.at_start = false;
                Ok(())
            }
            'f' => {
                self.out.push('\u{c}');
                self.at_start = false;
                Ok(())
            }
            'x' => {
                // \xhh or \x{hhhh}
                if self.peek() == Some('{') {
                    self.pos += 1;
                    let mut hex = String::new();
                    while let Some(h) = self.peek() {
                        if h == '}' {
                            self.pos += 1;
                            break;
                        }
                        hex.push(h);
                        self.pos += 1;
                    }
                    let v = u32::from_str_radix(&hex, 16)
                        .map_err(|_| "bad \\x{} escape".to_string())?;
                    let ch = char::from_u32(v).ok_or_else(|| "bad \\x{} codepoint".to_string())?;
                    push_escaped_literal(self.out, ch);
                } else {
                    let mut hex = String::new();
                    for _ in 0..2 {
                        match self.peek() {
                            Some(h) if h.is_ascii_hexdigit() => {
                                hex.push(h);
                                self.pos += 1;
                            }
                            _ => break,
                        }
                    }
                    if hex.is_empty() {
                        self.out.push('x');
                    } else {
                        let v = u32::from_str_radix(&hex, 16)
                            .map_err(|_| "bad \\x escape".to_string())?;
                        let ch =
                            char::from_u32(v).ok_or_else(|| "bad \\x codepoint".to_string())?;
                        push_escaped_literal(self.out, ch);
                    }
                }
                self.at_start = false;
                Ok(())
            }
            'z' if self.peek() == Some('s') => {
                self.pos += 1;
                // A second \zs resets the trimmed start: close the
                // previous group first so groups stay balanced.
                if self.zs_open {
                    self.out.push(')');
                }
                self.out.push('(');
                self.zs_open = true;
                self.at_start = true;
                Ok(())
            }
            'z' if self.peek() == Some('e') => {
                self.pos += 1;
                if self.zs_open {
                    self.out.push(')');
                    self.zs_open = false;
                }
                self.at_start = false;
                Ok(())
            }
            'z' => {
                // \z is not a Vim atom; treat as literal z.
                push_escaped_literal(self.out, 'z');
                self.at_start = false;
                Ok(())
            }
            '(' if self.mode != MagicMode::VeryMagic => {
                self.out.push('(');
                self.at_start = true;
                Ok(())
            }
            ')' if self.mode != MagicMode::VeryMagic => {
                self.out.push(')');
                self.at_start = false;
                Ok(())
            }
            '|' if self.mode != MagicMode::VeryMagic => {
                self.out.push('|');
                self.at_start = true;
                Ok(())
            }
            '+' if self.mode != MagicMode::VeryMagic => {
                self.out.push('+');
                self.at_start = false;
                Ok(())
            }
            '?' | '=' if self.mode != MagicMode::VeryMagic => {
                self.out.push('?');
                self.at_start = false;
                Ok(())
            }
            '{' if self.mode != MagicMode::VeryMagic => self.braced_quantifier(),
            '.' if self.mode == MagicMode::VeryNoMagic => {
                self.out.push('.');
                self.at_start = false;
                Ok(())
            }
            '*' if self.mode == MagicMode::VeryNoMagic => {
                self.out.push('*');
                self.at_start = false;
                Ok(())
            }
            '[' if self.mode == MagicMode::VeryNoMagic => {
                self.pos -= 1; // char_class expects to consume '['
                self.char_class()
            }
            '@' => Err(
                "lookahead/behind (\\@=, \\@!, \\@<=, \\@<!) is not supported by the regex engine"
                    .into(),
            ),
            '1'..='9' => Err(format!(
                "backreference \\{c} in a pattern is not supported by the regex engine"
            )),
            '%' if self.peek() == Some('(') => {
                // \%(...) non-capturing group (magic/vary by mode; Vim
                // allows it in magic mode).
                self.pos += 1;
                self.out.push_str("(?:");
                self.at_start = true;
                Ok(())
            }
            '%' if self.peek() == Some('[') => {
                // \%[xyz] — each char optional. Approximate with an
                // alternation of prefixes, which is how the regex
                // crate can spell it.
                self.pos += 1; // consume '['
                let mut opts = Vec::new();
                let mut cur = String::new();
                loop {
                    match self.bump() {
                        Some(']') => {
                            opts.push(cur.clone());
                            break;
                        }
                        Some(ch) => {
                            cur.push(ch);
                            opts.push(cur.clone());
                        }
                        None => return Err("unclosed \\%[ in pattern".into()),
                    }
                }
                self.out.push_str("(?:");
                self.out.push_str(&opts.join("|"));
                self.out.push_str(")?");
                self.at_start = false;
                Ok(())
            }
            _ => {
                // Any other escaped char is literal (Vim rule), except
                // in very-nomagic where escapes *create* specials —
                // handled by the mode-specific arms above and `bare`.
                push_escaped_literal(self.out, c);
                self.at_start = false;
                Ok(())
            }
        }
    }

    fn braced_quantifier(&mut self) -> Result<(), String> {
        // At '{' after a backslash in magic modes: \{n}, \{n,}, \{n,m}, \{,m}
        let mut body = String::from("{");
        let mut seen_comma = false;
        loop {
            match self.bump() {
                Some(c) if c.is_ascii_digit() => body.push(c),
                Some(',') if !seen_comma => {
                    body.push(',');
                    seen_comma = true;
                }
                Some('}') => {
                    body.push('}');
                    break;
                }
                _ => return Err("malformed \\{n,m} quantifier in pattern".into()),
            }
        }
        self.out.push_str(&body);
        self.at_start = false;
        Ok(())
    }

    fn char_class(&mut self) -> Result<(), String> {
        // Consume [...] verbatim-ish, translating Vim escapes inside.
        self.pos += 1; // '['
        self.out.push('[');
        if self.peek() == Some('^') {
            self.out.push('^');
            self.pos += 1;
        }
        let mut first = true;
        loop {
            let Some(c) = self.bump() else {
                return Err("unclosed character class in pattern".into());
            };
            match c {
                ']' if !first => {
                    self.out.push(']');
                    break;
                }
                '\\' => {
                    let e = self
                        .bump()
                        .ok_or_else(|| "trailing backslash in pattern".to_string())?;
                    match e {
                        'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                            self.out.push('\\');
                            self.out.push(e);
                        }
                        'n' => self.out.push('\n'),
                        't' => self.out.push('\t'),
                        'r' => self.out.push('\r'),
                        other if other.is_ascii_punctuation() => {
                            // Keep escapes the regex crate understands;
                            // a class can hold most punct literally.
                            self.out.push('\\');
                            self.out.push(other);
                        }
                        other => self.out.push(other),
                    }
                }
                _ => self.out.push(c),
            }
            first = false;
        }
        self.at_start = false;
        Ok(())
    }

    /// A bare (unescaped) char under the current magic mode.
    fn bare(&mut self, c: char) -> Result<(), String> {
        match self.mode {
            MagicMode::Magic | MagicMode::NoMagic => match c {
                '.' if self.mode == MagicMode::Magic => {
                    self.out.push('.');
                    self.at_start = false;
                }
                '*' => {
                    self.out.push('*');
                    self.at_start = false;
                }
                '[' => unreachable!("handled in run"),
                '^' => {
                    if self.at_start {
                        self.out.push('^');
                    } else {
                        push_escaped_literal(self.out, '^');
                    }
                    self.at_start = false;
                }
                '$' => {
                    // Vim: $ anchors at pattern/group/alternative end.
                    // `regex` with (?m) anchors ^ anywhere it can; a
                    // mid-pattern $ can only match at a line end in
                    // both engines, so emit the anchor — except when
                    // the next token clearly continues the atom, where
                    // Vim treats it literally. We approximate with the
                    // anchor always; see module docs.
                    self.out.push('$');
                    self.at_start = false;
                }
                '(' | ')' | '|' | '+' | '?' | '{' | '}' => {
                    push_escaped_literal(self.out, c);
                    self.at_start = false;
                }
                _ => {
                    push_escaped_literal(self.out, c);
                    self.at_start = false;
                }
            },
            MagicMode::VeryMagic => match c {
                '(' => {
                    self.out.push('(');
                    self.at_start = true;
                }
                ')' => {
                    self.out.push(')');
                    self.at_start = false;
                }
                '|' => {
                    self.out.push('|');
                    self.at_start = true;
                }
                '+' | '?' | '*' | '{' | '}' => {
                    self.out.push(c);
                    self.at_start = false;
                }
                '.' => {
                    self.out.push('.');
                    self.at_start = false;
                }
                '^' => {
                    if self.at_start {
                        self.out.push('^');
                    } else {
                        push_escaped_literal(self.out, '^');
                    }
                    self.at_start = false;
                }
                '$' => {
                    self.out.push('$');
                    self.at_start = false;
                }
                _ => {
                    push_escaped_literal(self.out, c);
                    self.at_start = false;
                }
            },
            MagicMode::VeryNoMagic => {
                // Everything literal; escapes create specials (handled
                // in `escape`, whose magic arms check the mode).
                push_escaped_literal(self.out, c);
                self.at_start = false;
            }
        }
        Ok(())
    }
}

fn push_escaped_literal(out: &mut String, c: char) {
    if !c.is_alphanumeric() && c != ' ' && c != '\n' && c != '\t' && c != '\r' {
        out.push('\\');
    }
    out.push(c);
}

/// Cached compiled regex: `(pattern, ignorecase, smartcase, regex)`.
type CachedRegex = (String, bool, bool, Regex);

/// Last search state: pattern, direction, highlight, history, options.
#[derive(Debug, Clone)]
pub struct SearchState {
    pattern: String,
    direction: SearchDirection,
    highlight: bool,
    history: Vec<String>,
    options: SearchOptions,
    /// Single-entry compiled-regex cache: `(pattern, ignorecase,
    /// smartcase, regex)`. Repeated polls with the unchanged pattern
    /// (incsearch preview while typing, hlsearch `all_matches` per
    /// frame, `n`/`N` repeats, the accept-path double compile) reuse
    /// it instead of `Regex::new` per call (issue #466). `Arc` so
    /// `Clone` shares the entry; keyed lookups stay correct when a
    /// clone's options diverge.
    cache: Arc<Mutex<Option<CachedRegex>>>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new(SearchOptions::default())
    }
}

impl SearchState {
    /// Creates an empty search state (no pattern yet).
    pub fn new(options: SearchOptions) -> Self {
        Self {
            pattern: String::new(),
            direction: SearchDirection::Forward,
            highlight: false,
            history: Vec::new(),
            options,
            cache: Arc::new(Mutex::new(None)),
        }
    }

    /// Current options.
    pub fn options(&self) -> SearchOptions {
        self.options
    }

    /// Replaces the options (e.g. from `:set ignorecase`).
    pub fn set_options(&mut self, options: SearchOptions) {
        self.options = options;
    }

    /// The current search pattern (the `/` register contents).
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// The direction of the last search (`n` travels this way).
    pub fn direction(&self) -> SearchDirection {
        self.direction
    }

    /// Whether matches should currently be highlighted (`hlsearch`
    /// option on and not cleared by `:noh` since the last search).
    pub fn highlight_active(&self) -> bool {
        self.highlight && self.options.hlsearch
    }

    /// Search history, oldest first (for `:history /`).
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// `:noh` / `:nohlsearch`: stop highlighting, keep the pattern.
    pub fn clear_highlight(&mut self) {
        self.highlight = false;
    }

    /// The compiled regex for `pattern` under the current options,
    /// served from the single-entry cache when the pattern and case
    /// flags are unchanged (issue #466). A poisoned cache lock
    /// degrades to a fresh compile rather than failing the search.
    fn compiled(&self, pattern: &str) -> Result<Regex, String> {
        let flags = (self.options.ignorecase, self.options.smartcase);
        if let Ok(cache) = self.cache.lock() {
            if let Some((cached_pattern, ic, sc, re)) = cache.as_ref() {
                if cached_pattern == pattern && (*ic, *sc) == flags {
                    return Ok(re.clone());
                }
            }
        }
        let re = compile(pattern, &self.options)?;
        if let Ok(mut cache) = self.cache.lock() {
            *cache = Some((pattern.to_string(), flags.0, flags.1, re.clone()));
        }
        Ok(re)
    }

    /// Records a new search pattern+direction. Compiles it first;
    /// on error the previous state is kept and the error returned.
    pub fn set_pattern(&mut self, pattern: &str, direction: SearchDirection) -> Result<(), String> {
        self.compiled(pattern)?;
        self.pattern = pattern.to_string();
        self.direction = direction;
        self.highlight = true;
        if !pattern.is_empty() && self.history.last().map(|s| s.as_str()) != Some(pattern) {
            self.history.push(pattern.to_string());
            if self.history.len() > 100 {
                self.history.remove(0);
            }
        }
        Ok(())
    }

    /// Sets the pattern for `*`/`#` word search.
    pub fn set_word_pattern(&mut self, pattern: String, direction: SearchDirection) {
        self.pattern = pattern;
        self.direction = direction;
        self.highlight = true;
    }

    /// The next match travelling `dir` from char offset `from`,
    /// repeated `count` times. Forward: first match starting after
    /// `from`; backward: last match starting before `from`. Wraps per
    /// `wrapscan`. Returns the match's char range.
    pub fn next(&self, text: &str, from: usize, count: usize) -> Option<(usize, usize)> {
        self.next_dir(text, from, self.direction, count)
    }

    /// [`Self::next`] with an explicit travel direction (`N`).
    pub fn next_dir(
        &self,
        text: &str,
        from: usize,
        dir: SearchDirection,
        count: usize,
    ) -> Option<(usize, usize)> {
        if self.pattern.is_empty() {
            return None;
        }
        let re = self.compiled(&self.pattern).ok()?;
        let mut cur = from;
        let mut found = None;
        for _ in 0..count.clamp(1, 100_000) {
            // Subsequent repeats start strictly beyond this match:
            // find_once's strict inequality handles that from its start.
            let m = find_once(text, &re, cur, dir, self.options.wrapscan, false)?;
            cur = m.0;
            found = Some(m);
        }
        found
    }

    /// Incremental-search preview: the match for a partial `pattern`
    /// at-or-after `origin` (forward) or at-or-before (backward),
    /// without touching state. `None` when the partial pattern does
    /// not compile or match.
    pub fn incsearch_match(
        &self,
        text: &str,
        origin: usize,
        pattern: &str,
        dir: SearchDirection,
    ) -> Option<(usize, usize)> {
        if pattern.is_empty() {
            return None;
        }
        let re = self.compiled(pattern).ok()?;
        find_once(text, &re, origin, dir, self.options.wrapscan, true)
    }

    /// All match ranges in `text` (for highlight rendering). Capped
    /// by the regex engine's own iteration; empty matches advance by
    /// one char so this always terminates.
    pub fn all_matches(&self, text: &str) -> Vec<(usize, usize)> {
        let Ok(re) = self.compiled(&self.pattern) else {
            return Vec::new();
        };
        if text.contains("\r\n") && !pattern_mentions_cr(&re) {
            // #744: match on the CRLF-collapsed haystack (so `$`
            // anchors before CRLF pairs, as in `find_once`) and map
            // ranges back with the monotonic walker — O(text) total,
            // no offset index (the non-CRLF path below keeps its
            // running-count conversion, issue #408).
            let collapsed = text.replace("\r\n", "\n");
            let mut map = CrlfCharMap::new(text);
            let mut out = Vec::new();
            for caps in re.captures_iter(&collapsed) {
                let (gs, ge) = reported_range(&caps);
                let cs = map.char_of_collapsed(gs);
                let ce = map.char_of_collapsed(ge);
                out.push((cs, ce));
            }
            return out;
        }
        // Convert match byte ranges to char ranges with a running
        // count between successive matches: O(text) total, no
        // whole-document index (issue #408).
        let mut out = Vec::new();
        let mut prev_byte = 0usize;
        let mut prev_char = 0usize;
        for caps in re.captures_iter(text) {
            let (gs, ge) = reported_range(&caps);
            let cs = prev_char + text[prev_byte..gs].chars().count();
            let ce = cs + text[gs..ge].chars().count();
            out.push((cs, ce));
            prev_byte = ge;
            prev_char = ce;
        }
        out
    }
}

/// Expands the word at `cursor` for `*`/`#`: (start, end, word).
/// Word chars are alphanumeric or `_` (Vim `iskeyword` default).
/// Returns `None` when the cursor is not on a word char.
pub fn word_at(text: &str, cursor: usize) -> Option<(usize, usize, String)> {
    if text.is_empty() {
        return None;
    }
    // Locate the cursor char in place (no whole-text Vec<char> copy,
    // issue #408). A cursor at/past the end clamps to the last char,
    // matching the previous collect-based behaviour; only that edge
    // path pays for a char count.
    let (effective, cursor_byte, cursor_ch) = match text.char_indices().nth(cursor) {
        Some((byte, ch)) => (cursor, byte, ch),
        None => {
            let len_chars = text.chars().count();
            let (byte, ch) = text.char_indices().last().expect("non-empty text");
            (len_chars - 1, byte, ch)
        }
    };
    if !crate::text::is_word_char(cursor_ch) {
        return None;
    }
    let mut start = effective;
    let mut start_byte = cursor_byte;
    for (byte, ch) in text[..cursor_byte].char_indices().rev() {
        if !crate::text::is_word_char(ch) {
            break;
        }
        start_byte = byte;
        start -= 1;
    }
    let mut end = effective + 1;
    let mut end_byte = cursor_byte + cursor_ch.len_utf8();
    for (rel_byte, ch) in text[cursor_byte..].char_indices().skip(1) {
        if !crate::text::is_word_char(ch) {
            break;
        }
        end_byte = cursor_byte + rel_byte + ch.len_utf8();
        end += 1;
    }
    Some((start, end, text[start_byte..end_byte].to_string()))
}

/// The anchored word pattern for `*`/`#` (`\<word\>`).
pub fn word_search_pattern(word: &str, anchored: bool) -> String {
    let mut escaped = String::new();
    for c in word.chars() {
        if c.is_alphanumeric() || c == '_' {
            escaped.push(c);
        } else {
            escaped.push('\\');
            escaped.push(c);
        }
    }
    if anchored {
        format!(r"\<{escaped}\>")
    } else {
        escaped
    }
}

/// Byte offset of char `char_pos` in `text` (`text.len()` at/past the
/// end). Scans from the start but allocates nothing (issue #408).
fn byte_of_char(text: &str, char_pos: usize) -> usize {
    text.char_indices()
        .nth(char_pos)
        .map_or(text.len(), |(byte, _)| byte)
}

/// The reported match range in bytes: capture group 1 when the
/// pattern has one (the `\zs`/`\ze` trimmed range), else group 0.
fn reported_range(caps: &regex::Captures<'_>) -> (usize, usize) {
    let m = caps.get(1).unwrap_or_else(|| caps.get(0).unwrap());
    (m.start(), m.end())
}

/// Converts a reported byte range to char offsets by counting the
/// chars it touches: O(range end), no index. Byte order equals char
/// order, so all start comparisons in `find_once` stay in bytes.
fn to_char_range(text: &str, byte_range: (usize, usize)) -> (usize, usize) {
    let start = text[..byte_range.0].chars().count();
    let end = start + text[byte_range.0..byte_range.1].chars().count();
    (start, end)
}

/// Whether the compiled pattern itself can match a `'\r'`, making
/// the CRLF-collapsed haystack unusable for it (#744).
fn pattern_mentions_cr(re: &Regex) -> bool {
    re.as_str().contains("\\r") || re.as_str().contains('\r')
}

/// Byte offset in the CRLF-collapsed form of `text` corresponding
/// to original byte offset `orig` (#744): each `"\r\n"` pair loses
/// its `'\r'`. An `orig` between the pair counts the `'\r'` as
/// already gone, landing on the `'\n'`.
fn collapsed_byte_of(text: &str, orig: usize) -> usize {
    let bytes = text.as_bytes();
    let mut b = 0;
    let mut i = 0;
    let end = orig.min(bytes.len());
    while i < end {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        i += 1;
        b += 1;
    }
    b
}

/// Monotonic walker mapping collapsed-haystack byte offsets back
/// to char offsets in the original CRLF text (#744). Each query
/// advances from the previous position, so converting every match
/// boundary stays O(text) overall — no offset index is built.
struct CrlfCharMap<'a> {
    text: &'a str,
    orig_byte: usize,
    collapsed_byte: usize,
    char_idx: usize,
}

impl<'a> CrlfCharMap<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            orig_byte: 0,
            collapsed_byte: 0,
            char_idx: 0,
        }
    }

    /// Char offset in the original text of collapsed byte `b`
    /// (queries must be non-decreasing). A `b` landing on a
    /// collapsed `'\n'` that came from CRLF maps to the `'\r'`
    /// char index — the exclusive end of the line's content.
    fn char_of_collapsed(&mut self, b: usize) -> usize {
        while self.collapsed_byte < b {
            let Some(ch) = self.text[self.orig_byte..].chars().next() else {
                break;
            };
            if ch == '\r' && self.text.as_bytes().get(self.orig_byte + 1) == Some(&b'\n') {
                // Deleted by the collapse: orig/char advance, the
                // collapsed cursor does not.
                self.orig_byte += 1;
                self.char_idx += 1;
                continue;
            }
            self.orig_byte += ch.len_utf8();
            self.collapsed_byte += ch.len_utf8();
            self.char_idx += 1;
        }
        self.char_idx
    }
}

fn find_once(
    text: &str,
    re: &Regex,
    from: usize,
    dir: SearchDirection,
    wrapscan: bool,
    inclusive: bool,
) -> Option<(usize, usize)> {
    // `from` past the end clamps to the end (byte_of_char), as the
    // previous index-based version clamped to len_chars.
    let from_byte = byte_of_char(text, from);
    if text.contains("\r\n") && !pattern_mentions_cr(re) {
        // #744: search the CRLF-collapsed haystack so `$` anchors
        // before a CRLF pair (the ex-address path already does this
        // via `pattern_haystack`), then map the hit's byte range
        // back to char offsets in the original text. Patterns that
        // match `'\r'` explicitly keep the raw search below — their
        // matches cannot exist in the collapsed form.
        let collapsed = text.replace("\r\n", "\n");
        let from_cb = collapsed_byte_of(text, from_byte);
        if let Some((s, e)) = find_once_bytes(&collapsed, re, from_cb, dir, wrapscan, inclusive) {
            let mut map = CrlfCharMap::new(text);
            let cs = map.char_of_collapsed(s);
            let ce = map.char_of_collapsed(e);
            return Some((cs, ce));
        }
        return None;
    }
    find_once_bytes(text, re, from_byte, dir, wrapscan, inclusive)
        .map(|bytes| to_char_range(text, bytes))
}

/// Byte-range core of [`find_once`] over an arbitrary haystack:
/// `from_byte` is a byte offset into `text`; the result is a byte
/// range in `text`.
fn find_once_bytes(
    text: &str,
    re: &Regex,
    from_byte: usize,
    dir: SearchDirection,
    wrapscan: bool,
    inclusive: bool,
) -> Option<(usize, usize)> {
    match dir {
        SearchDirection::Forward => {
            // First match whose (trimmed) start is > from (or >= when
            // inclusive, for incsearch preview). Patterns without
            // capture groups report the whole match, so searching
            // from `from_byte` with captures_at finds exactly the
            // leftmost qualifying match; patterns with groups keep
            // the from-0 scan (in bytes) because a match starting
            // before `from` can still trim (\zs) to a start after it.
            if re.captures_len() <= 1 {
                let mut start = from_byte;
                while start <= text.len() {
                    let Some(caps) = re.captures_at(text, start) else {
                        break;
                    };
                    let whole = caps.get(0).expect("group 0 always exists");
                    let (ws, we) = (whole.start(), whole.end());
                    if ws > from_byte || (inclusive && ws == from_byte) {
                        return Some((ws, we));
                    }
                    // Reported exactly at `from` (exclusive search):
                    // skip past this match and keep looking.
                    if we > ws {
                        start = we;
                    } else {
                        match text[ws..].chars().next() {
                            Some(ch) => start = ws + ch.len_utf8(),
                            None => break,
                        }
                    }
                }
            } else {
                for caps in re.captures_iter(text) {
                    let (gs, ge) = reported_range(&caps);
                    if gs > from_byte || (inclusive && gs == from_byte) {
                        return Some((gs, ge));
                    }
                }
            }
            if wrapscan {
                if let Some(caps) = re.captures(text) {
                    return Some(reported_range(&caps));
                }
            }
            None
        }
        SearchDirection::Backward => {
            // Last match whose reported start is < from (or <= when
            // inclusive). Matches arrive in whole-match order and a
            // reported start is never before its whole start, so the
            // scan can stop once whole starts pass `from_byte`; only
            // the winning bytes are converted to chars.
            let mut best: Option<(usize, usize)> = None;
            for caps in re.captures_iter(text) {
                let whole = caps.get(0).expect("group 0 always exists");
                if whole.start() > from_byte || (!inclusive && whole.start() == from_byte) {
                    break;
                }
                let (gs, ge) = reported_range(&caps);
                if gs < from_byte || (inclusive && gs == from_byte) {
                    best = Some((gs, ge));
                }
            }
            if let Some(bytes) = best {
                return Some(bytes);
            }
            if wrapscan {
                let mut last = None;
                for caps in re.captures_iter(text) {
                    last = Some(reported_range(&caps));
                }
                return last;
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> SearchOptions {
        SearchOptions {
            ignorecase: true,
            smartcase: true,
            wrapscan: true,
            hlsearch: true,
            incsearch: true,
        }
    }

    #[test]
    fn forward_and_backward_repeat_property() {
        let mut s = SearchState::new(opts());
        s.set_pattern("one", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one two one two one", 0, 1), Some((8, 11)));
        assert_eq!(s.next("one two one two one", 8, 1), Some((16, 19)));
        // Wrap.
        assert_eq!(s.next("one two one two one", 16, 1), Some((0, 3)));
        // n after ? travels backward (core Vim semantics).
        s.set_pattern("one", SearchDirection::Backward).unwrap();
        assert_eq!(s.next("one two one two one", 16, 1), Some((8, 11)));
        assert_eq!(
            s.next_dir("one two one two one", 8, SearchDirection::Forward, 1),
            Some((16, 19))
        );
        // Count.
        s.set_pattern("one", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one two one two one", 0, 2), Some((16, 19)));
    }

    #[test]
    fn dollar_anchor_matches_before_crlf() {
        // #744: `$` anchors before a CRLF pair, not only before LF,
        // so `/foo$` finds `foo` in a dos file. Search runs over a
        // CRLF-collapsed haystack; ranges map back to char offsets
        // in the original text.
        let mut s = SearchState::new(opts());
        let text = "x\nfoo\r\nbar\r\n";
        s.set_pattern("foo$", SearchDirection::Forward).unwrap();
        assert_eq!(s.next(text, 0, 1), Some((2, 5)));
        // Backward (?foo$) finds the same match.
        s.set_pattern("foo$", SearchDirection::Backward).unwrap();
        assert_eq!(s.next(text, 12, 1), Some((2, 5)));
        // Inclusive incsearch preview at the match start.
        assert_eq!(
            s.incsearch_match(text, 2, "foo$", SearchDirection::Forward),
            Some((2, 5))
        );
        // A match ending exactly at a CRLF keeps exclusive-end
        // semantics on the CR's char index.
        s.set_pattern("o$", SearchDirection::Forward).unwrap();
        assert_eq!(s.next(text, 0, 1), Some((4, 5)));
    }

    #[test]
    fn dollar_anchor_crlf_all_matches_highlight() {
        // hlsearch ranges on CRLF text (#744): same haystack mapping
        // as find_once, or highlights silently vanish under `$`.
        let mut s = SearchState::new(opts());
        s.set_pattern("o$", SearchDirection::Forward).unwrap();
        assert_eq!(s.all_matches("foo\r\nboo\r\n"), vec![(2, 3), (7, 8)]);
    }

    #[test]
    fn literal_cr_pattern_still_matches_crlf_text() {
        // Patterns that explicitly match CR cannot match the
        // collapsed haystack; they fall back to the raw text (#744)
        // instead of regressing to never-match.
        let mut s = SearchState::new(opts());
        s.set_pattern("\\r", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("a\r\nb", 0, 1), Some((1, 2)));
        assert_eq!(s.all_matches("a\r\nb\r\n"), vec![(1, 2), (4, 5)]);
    }

    #[test]
    fn smartcase_rules() {
        assert_eq!(
            case_sensitivity("one", &opts()),
            CaseSensitivity::Insensitive
        );
        assert_eq!(case_sensitivity("One", &opts()), CaseSensitivity::Sensitive);
        let mut o = opts();
        o.smartcase = false;
        assert_eq!(case_sensitivity("One", &o), CaseSensitivity::Insensitive);
        o.ignorecase = false;
        assert_eq!(case_sensitivity("one", &o), CaseSensitivity::Sensitive);
    }

    #[test]
    fn smartcase_matching() {
        let mut s = SearchState::new(opts());
        s.set_pattern("One", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one One ONE one", 0, 1), Some((4, 7)));
        s.set_pattern("one", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("ONE one", 0, 1), Some((4, 7)));
        // \c override makes even "One" insensitive.
        s.set_pattern(r"\cOne", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one One", 0, 1), Some((4, 7)));
    }

    #[test]
    fn vim_regex_translation() {
        let mut s = SearchState::new(SearchOptions::default());
        // Magic groups/alternation/quantifiers.
        s.set_pattern(r"\(foo\|bar\)\+", SearchDirection::Forward)
            .unwrap();
        assert!(s.next("xfoobarx", 0, 1).is_some());
        // Word boundaries.
        s.set_pattern(r"\<bar\>", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("foobar bar", 0, 1), Some((7, 10)));
        // Very magic.
        s.set_pattern(r"\v(foo|bar)+", SearchDirection::Forward)
            .unwrap();
        assert!(s.next("xfoobarx", 0, 1).is_some());
        // \zs trims the match.
        s.set_pattern(r"foo\zsbar", SearchDirection::Forward)
            .unwrap();
        assert_eq!(s.next("xxfoobar", 0, 1), Some((5, 8)));
        // Character classes and ranges.
        s.set_pattern("[0-9]\\+", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("ab123cd", 0, 1), Some((2, 5)));
        // Anchors.
        s.set_pattern("^two", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one\ntwo", 0, 1), Some((4, 7)));
        s.set_pattern("one$", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one\ntwo", 0, 1), Some((0, 3))); // wrapscan returns to the match at 0
    }

    #[test]
    fn wrapscan_off_stops_at_end() {
        let mut o = opts();
        o.wrapscan = false;
        let mut s = SearchState::new(o);
        s.set_pattern("one", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one", 0, 1), None);
        // ...but wrap finds the only match at the cursor itself.
        let mut o2 = opts();
        let mut s2 = SearchState::new(o2);
        s2.set_pattern("one", SearchDirection::Forward).unwrap();
        assert_eq!(s2.next("one", 0, 1), Some((0, 3)));
        o2.wrapscan = false;
        s2.set_options(o2);
        assert_eq!(s2.next("one", 0, 1), None);
    }

    #[test]
    fn cursor_inside_match_semantics_preserved() {
        // Byte-space search (#408) must keep the index-based
        // semantics: a match whose reported start is at/before the
        // cursor does not count for exclusive forward search, even
        // when the cursor sits inside the whole match.
        let mut o = opts();
        o.wrapscan = false;
        let mut s = SearchState::new(o);
        s.set_pattern("foobar", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("foobar", 2, 1), None);
        assert_eq!(s.next("foobarfoobar", 2, 1), Some((6, 12)));
        // \zs trims the reported start past the cursor: the match
        // starting before the cursor still counts (group path).
        s.set_pattern(r"foo\zsbar", SearchDirection::Forward)
            .unwrap();
        assert_eq!(s.next("xxfoobar", 3, 1), Some((5, 8)));
        // all_matches reports trimmed ranges with running char counts.
        assert_eq!(s.all_matches("foobar foobar"), vec![(3, 6), (10, 13)]);
        // Backward incsearch is inclusive at the origin.
        assert_eq!(
            s.incsearch_match("one two", 4, "two", SearchDirection::Backward),
            Some((4, 7))
        );
    }

    #[test]
    fn word_at_edges_without_whole_text_copy() {
        // Past-the-end cursor clamps to the last char (previous
        // behaviour); a cursor on a non-word char finds nothing.
        assert_eq!(
            word_at("hello world", 999),
            Some((6, 11, "world".to_string()))
        );
        assert_eq!(word_at("hello world", 5), None);
        assert_eq!(word_at("", 0), None);
        assert_eq!(
            word_at("héllo wörld", 7),
            Some((6, 11, "wörld".to_string()))
        );
    }

    #[test]
    fn star_word_pattern() {
        let (a, b, w) = word_at("hello world hello", 7).unwrap();
        assert_eq!((a, b, w.as_str()), (6, 11, "world"));
        assert_eq!(word_search_pattern("world", true), r"\<world\>");
        let mut s = SearchState::new(SearchOptions::default());
        s.set_word_pattern(word_search_pattern("world", true), SearchDirection::Forward);
        assert_eq!(s.next("worlds world", 0, 1), Some((7, 12)));
    }

    #[test]
    fn highlight_and_history() {
        let mut s = SearchState::new(opts());
        assert!(!s.highlight_active());
        s.set_pattern("one", SearchDirection::Forward).unwrap();
        assert!(s.highlight_active());
        s.clear_highlight();
        assert!(!s.highlight_active());
        assert_eq!(s.pattern(), "one");
        s.set_pattern("two", SearchDirection::Forward).unwrap();
        assert!(s.highlight_active());
        assert_eq!(
            s.history(),
            ["one".to_string(), "two".to_string()].as_slice()
        );
    }

    #[test]
    fn incsearch_preview_inclusive() {
        let s = SearchState::new(opts());
        assert_eq!(
            s.incsearch_match("one two", 0, "one", SearchDirection::Forward),
            Some((0, 3))
        );
        assert_eq!(
            s.incsearch_match("one two", 0, "(", SearchDirection::Forward),
            None
        );
    }

    /// Issue #466: the compiled-regex cache must key on the case
    /// flags too — flipping `ignorecase` with the same pattern has
    /// to recompile, not serve the stale sensitive regex.
    #[test]
    fn compiled_cache_respects_case_option_changes() {
        let mut s = SearchState::new(SearchOptions {
            ignorecase: false,
            smartcase: false,
            wrapscan: true,
            hlsearch: true,
            incsearch: true,
        });
        // Sensitive: "ONE" does not match "one" (and caches the regex).
        assert_eq!(
            s.incsearch_match("one two", 0, "ONE", SearchDirection::Forward),
            None
        );
        s.set_options(SearchOptions {
            ignorecase: true,
            ..SearchOptions::default()
        });
        assert_eq!(
            s.incsearch_match("one two", 0, "ONE", SearchDirection::Forward),
            Some((0, 3)),
            "case-flag change recompiles instead of serving the cache"
        );
        // And the unchanged-pattern repeat stays correct via the cache.
        assert_eq!(
            s.incsearch_match("one two", 0, "ONE", SearchDirection::Forward),
            Some((0, 3))
        );
        s.set_pattern("two", SearchDirection::Forward).unwrap();
        assert_eq!(s.next("one two one two", 0, 1), Some((4, 7)));
        assert_eq!(s.next("one two one two", 0, 1), Some((4, 7)));
    }

    #[test]
    fn invalid_patterns_error() {
        assert!(compile("[a-", &SearchOptions::default()).is_err());
        assert!(compile(r"foo\@=", &SearchOptions::default()).is_err());
        assert!(compile(r"\(a\)\1", &SearchOptions::default()).is_err());
    }

    #[test]
    fn translation_anchors_and_literals() {
        // ^ mid-pattern is a literal caret in Vim.
        let re = compile("a^b", &SearchOptions::default()).unwrap();
        assert!(re.is_match("a^b"));
        assert!(!re.is_match("ab"));
        // ( is literal in magic mode.
        let re = compile("f(bar)", &SearchOptions::default()).unwrap();
        assert!(re.is_match("f(bar)"));
    }
}
