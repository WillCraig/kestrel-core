//! The `.ideavimrc` subset loader (issue #96).
//!
//! [`VimConfig::load`] parses a user config (or the shipped
//! [`VimConfig::shipped`] defaults — Will's file, byte for byte) into
//! options, a mapping table, `g:` globals, `sethandler` lines,
//! `autocmd`s and a Which-Key model. Supported statements:
//!
//! * comments (`"` at line start; trailing comments on non-mapping
//!   lines),
//! * `let mapleader` / `let maplocalleader` / `let g:name = value`
//!   (string, number, or bare-word values),
//! * `set`/`setlocal` with `opt`, `noopt`, `opt!`, `opt=value`,
//!   `opt+=value`, `opt-=value`, several options per line,
//! * `nmap`/`xmap`/`omap`/`imap`/`smap`/`vmap`/`map` and every
//!   `noremap` variant, with `<expr>` (see
//!   [`crate::keymap_vim::ExprSpec`]), `<leader>`, `<localleader>`,
//!   `<Plug>`, `<Action>(Id)`, `<Nop>` and standard key notation,
//!   plus `*unmap` for completeness,
//! * `sethandler …` (parsed, recorded, otherwise ignored — key
//!   ownership is an IDEA concept),
//! * `if`/`else`/`endif` over `g:` variables, `try`/`catch`/`endtry`
//!   (an `E518` unknown-option error inside `try` lands in `catch`),
//!   `augroup`/`autocmd!`/`autocmd` (the `InsertEnter`/`InsertLeave`
//!   timeout switching in Will's file is derived and honoured).
//!
//! Loading never fails wholesale and never panics: unsupported or
//! malformed lines become [`Diagnostic`]s (1-based line + reason)
//! and are skipped. Will's real file loads with zero diagnostics.

use std::collections::BTreeMap;

use crate::keymap_vim::{
    tokenize_lhs, tokenize_rhs, ExprSpec, Mapping, MappingTable, RhsToken, SCOPE_CMDLINE,
    SCOPE_INSERT, SCOPE_NORMAL, SCOPE_OPERATOR, SCOPE_SELECT, SCOPE_VISUAL,
};
use crate::options::{is_known_option, VimOptions};
use crate::whichkey::WhichKeyModel;

/// A value from a `let` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VimValue {
    /// A quoted (or bare-word) string.
    Str(String),
    /// An integer literal.
    Int(i64),
    /// A boolean literal (`true`/`false`/`v:true`/`v:false`).
    Bool(bool),
}

impl VimValue {
    /// The value as a string (`Int`/`Bool` render in Vim notation).
    pub fn as_string(&self) -> String {
        match self {
            VimValue::Str(s) => s.clone(),
            VimValue::Int(n) => n.to_string(),
            VimValue::Bool(b) => {
                if *b {
                    "1".into()
                } else {
                    "0".into()
                }
            }
        }
    }

    /// Vim truthiness: non-zero numbers, non-empty/non-`"0"` strings.
    pub fn truthy(&self) -> bool {
        match self {
            VimValue::Str(s) => !s.is_empty() && s != "0",
            VimValue::Int(n) => *n != 0,
            VimValue::Bool(b) => *b,
        }
    }
}

/// One non-fatal load problem (unsupported line, unknown option, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// 1-based source line.
    pub line: usize,
    /// Human-readable reason.
    pub message: String,
}

/// One recorded `autocmd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Autocmd {
    /// Group name, if inside an `augroup`.
    pub group: Option<String>,
    /// Event (`InsertEnter`, …).
    pub event: String,
    /// Pattern (`*`, …).
    pub pattern: String,
    /// Command text.
    pub command: String,
}

/// A fully parsed vimrc.
#[derive(Debug, Clone, PartialEq)]
pub struct VimConfig {
    /// Options after all `:set` lines.
    pub options: VimOptions,
    /// Mapping table (leader-expanded).
    pub mappings: MappingTable,
    /// `let` variables (`g:name` under `name`, plain names verbatim).
    pub globals: BTreeMap<String, VimValue>,
    /// Which-Key model built from `g:WhichKey*`.
    pub which_key: WhichKeyModel,
    /// Recorded `autocmd`s.
    pub autocmds: Vec<Autocmd>,
    /// Recorded `sethandler` lines (raw remainder), ignored.
    pub handlers: Vec<String>,
    /// Non-fatal problems, in line order.
    pub diagnostics: Vec<Diagnostic>,
    /// Timeout override applied while in Insert mode, derived from
    /// an `autocmd InsertEnter * set timeout` (or `notimeout`).
    pub insert_timeout: Option<bool>,
    /// Timeout override applied outside Insert mode, derived from
    /// `autocmd InsertLeave * set …timeout`.
    pub normal_timeout: Option<bool>,
}

/// Will's `.ideavimrc`, shipped unchanged as the default config.
pub const SHIPPED_IDEAVIMRC: &str = include_str!("../assets/ideavimrc");

struct IfFrame {
    parent_active: bool,
    taken: bool,
    active: bool,
}

struct TryFrame {
    caught: bool,
    in_catch: bool,
}

struct Loader {
    options: VimOptions,
    mappings: Vec<Mapping>,
    globals: BTreeMap<String, VimValue>,
    autocmds: Vec<Autocmd>,
    handlers: Vec<String>,
    diagnostics: Vec<Diagnostic>,
    leader: String,
    localleader: String,
    if_stack: Vec<IfFrame>,
    try_stack: Vec<TryFrame>,
    group: Option<String>,
    insert_timeout: Option<bool>,
    normal_timeout: Option<bool>,
}

impl VimConfig {
    /// Loads a config from `text`. Never fails: problems land in
    /// [`Self::diagnostics`].
    pub fn load(text: &str) -> Self {
        let mut loader = Loader {
            options: VimOptions::default(),
            mappings: Vec::new(),
            globals: BTreeMap::new(),
            autocmds: Vec::new(),
            handlers: Vec::new(),
            diagnostics: Vec::new(),
            leader: "\\".to_string(),
            localleader: "\\".to_string(),
            if_stack: Vec::new(),
            try_stack: Vec::new(),
            group: None,
            insert_timeout: None,
            normal_timeout: None,
        };
        for (idx, raw_line) in text.lines().enumerate() {
            loader.line(idx + 1, raw_line);
        }
        let mut table = MappingTable::new();
        table.set_leader(tokenize_lhs(&loader.leader, "\\", "\\").unwrap_or_default());
        table.set_localleader(tokenize_lhs(&loader.localleader, "\\", "\\").unwrap_or_default());
        for mapping in loader.mappings.clone() {
            table.insert(mapping);
        }
        let leader_keys = table.leader().to_vec();
        let which_key = WhichKeyModel::from_globals(&loader.globals, &leader_keys);
        Self {
            options: loader.options,
            mappings: table,
            globals: loader.globals,
            which_key,
            autocmds: loader.autocmds,
            handlers: loader.handlers,
            diagnostics: loader.diagnostics,
            insert_timeout: loader.insert_timeout,
            normal_timeout: loader.normal_timeout,
        }
    }

    /// Will's shipped defaults (`crates/vim/assets/ideavimrc`).
    pub fn shipped() -> Self {
        Self::load(SHIPPED_IDEAVIMRC)
    }
}

impl Loader {
    fn active(&self) -> bool {
        // `try` state: before catch, a caught error silences the rest
        // of the try body; inside catch, the body runs only if caught.
        if let Some(t) = self.try_stack.last() {
            if t.in_catch {
                if !t.caught {
                    return false;
                }
            } else if t.caught {
                return false;
            }
        }
        self.if_stack.last().map(|f| f.active).unwrap_or(true)
    }

    fn diag(&mut self, line: usize, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            line,
            message: message.into(),
        });
    }

    /// Reports a statement error: inside `try` it is caught (no
    /// diagnostic, control jumps to `catch`); otherwise recorded.
    fn fail(&mut self, line: usize, message: String) {
        if let Some(t) = self.try_stack.last_mut() {
            if !t.in_catch {
                t.caught = true;
                return;
            }
        }
        self.diag(line, message);
    }

    fn line(&mut self, lineno: usize, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('"') {
            return;
        }
        let keyword = trimmed.split_whitespace().next().unwrap_or("");
        match keyword {
            "if" => {
                let parent = self.active();
                let cond_text = strip_trailing_comment(trimmed[2..].trim());
                let holds = parent && self.eval_condition(cond_text);
                self.if_stack.push(IfFrame {
                    parent_active: parent,
                    taken: holds,
                    active: holds,
                });
                return;
            }
            "else" => {
                if let Some(frame) = self.if_stack.last_mut() {
                    frame.active = frame.parent_active && !frame.taken;
                    frame.taken = true;
                } else {
                    self.diag(lineno, "else without if");
                }
                return;
            }
            "elseif" | "elif" => {
                // Unsupported: treat the previous branch as taken and
                // skip this one.
                self.diag(lineno, "unsupported statement: elseif");
                if let Some(frame) = self.if_stack.last_mut() {
                    frame.active = false;
                    frame.taken = true;
                }
                return;
            }
            "endif" => {
                if self.if_stack.pop().is_none() {
                    self.diag(lineno, "endif without if");
                }
                return;
            }
            "try" => {
                let parent = self.active();
                let _ = parent;
                self.try_stack.push(TryFrame {
                    caught: false,
                    in_catch: false,
                });
                return;
            }
            "catch" => {
                if let Some(t) = self.try_stack.last_mut() {
                    t.in_catch = true;
                } else {
                    self.diag(lineno, "catch without try");
                }
                return;
            }
            "endtry" => {
                if self.try_stack.pop().is_none() {
                    self.diag(lineno, "endtry without try");
                }
                return;
            }
            "augroup" => {
                let name = trimmed.split_whitespace().nth(1).unwrap_or("");
                self.group = if name.eq_ignore_ascii_case("END") || name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                };
                return;
            }
            "autocmd!" | "autocmd" | "au!" | "au" => {
                let cleared = keyword.ends_with('!');
                if self.active() {
                    self.handle_autocmd(lineno, trimmed, cleared);
                }
                return;
            }
            _ => {}
        }
        if !self.active() {
            return;
        }
        match keyword {
            "let" => self.handle_let(lineno, trimmed),
            "set" | "setlocal" | "setglobal" => {
                let rest = strip_trailing_comment(trimmed[keyword.len()..].trim());
                for token in rest.split_whitespace() {
                    if let Err(e) = self.options.apply_token(token) {
                        self.fail(lineno, e);
                        break;
                    }
                }
            }
            "sethandler" => {
                let rest = strip_trailing_comment(trimmed[keyword.len()..].trim());
                if rest.is_empty() {
                    self.diag(lineno, "sethandler requires a key");
                } else {
                    self.handlers.push(rest.to_string());
                }
            }
            _ if is_map_command(keyword) => self.handle_map(lineno, keyword, trimmed),
            _ if is_unmap_command(keyword) => self.handle_unmap(lineno, keyword, trimmed),
            other => {
                self.diag(lineno, format!("unsupported statement: {other}"));
            }
        }
    }

    fn eval_condition(&self, text: &str) -> bool {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix('!') {
            return !self.eval_condition(rest.trim());
        }
        if let Some(inner) = text
            .strip_prefix("exists(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let arg = inner.trim().trim_matches(|c| c == '\'' || c == '"');
            if let Some(opt) = arg.strip_prefix('&') {
                return is_known_option(opt);
            }
            if let Some(name) = arg.strip_prefix("g:") {
                return self.globals.contains_key(name);
            }
            return self.globals.contains_key(arg);
        }
        if let Some(name) = text.strip_prefix("g:") {
            return self.globals.get(name).is_some_and(|v| v.truthy());
        }
        if let Ok(n) = text.parse::<i64>() {
            return n != 0;
        }
        if let Some(value) = self.globals.get(text) {
            return value.truthy();
        }
        if (text.starts_with('"') && text.ends_with('"'))
            || (text.starts_with('\'') && text.ends_with('\''))
        {
            return text.len() > 2;
        }
        false
    }

    fn handle_autocmd(&mut self, lineno: usize, line: &str, cleared: bool) {
        if cleared {
            let group = self.group.clone();
            self.autocmds.retain(|a| a.group != group);
            return;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 4 {
            self.diag(lineno, "autocmd requires event, pattern and command");
            return;
        }
        let event = tokens[1];
        let pattern = tokens[2];
        let command = tokens[3..].join(" ");
        // Derive timeout switching (InsertEnter/InsertLeave).
        if let Some(on) = parse_timeout_command(&command) {
            match event {
                "InsertEnter" => self.insert_timeout = Some(on),
                "InsertLeave" => self.normal_timeout = Some(on),
                _ => {}
            }
        }
        self.autocmds.push(Autocmd {
            group: self.group.clone(),
            event: event.to_string(),
            pattern: pattern.to_string(),
            command,
        });
    }

    fn handle_let(&mut self, lineno: usize, line: &str) {
        let rest = line[3..].trim();
        let Some((lhs, rhs)) = rest.split_once('=') else {
            self.diag(lineno, format!("malformed let: {}", trimmed_left(line)));
            return;
        };
        let lhs = lhs.trim();
        let value = parse_let_value(rhs.trim());
        match lhs {
            "mapleader" => {
                if let VimValue::Str(s) = &value {
                    self.leader = s.clone();
                }
                self.globals.insert("mapleader".to_string(), value);
            }
            "maplocalleader" => {
                if let VimValue::Str(s) = &value {
                    self.localleader = s.clone();
                }
                self.globals.insert("maplocalleader".to_string(), value);
            }
            _ => {
                let key = lhs.strip_prefix("g:").unwrap_or(lhs).to_string();
                self.globals.insert(key, value);
            }
        }
    }

    fn handle_map(&mut self, lineno: usize, keyword: &str, line: &str) {
        let recursive = !keyword.contains("nore");
        let prefix: String = keyword
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        let scopes = scopes_for_prefix(&prefix);
        let mut rest = line[keyword.len()..].trim_start();
        let mut is_expr = false;
        // Flags before the lhs.
        while let Some(token) = rest.split_whitespace().next() {
            let lower = token.to_ascii_lowercase();
            match lower.as_str() {
                "<expr>" => is_expr = true,
                "<silent>" | "<buffer>" | "<nowait>" | "<unique>" | "<special>" | "<script>" => {}
                _ => break,
            }
            rest = rest[token.len()..].trim_start();
        }
        let Some(lhs_text) = rest.split_whitespace().next().map(str::to_string) else {
            self.diag(lineno, "mapping requires a left-hand side");
            return;
        };
        let rhs_raw = rest[lhs_text.len()..].trim();
        if rhs_raw.is_empty() {
            self.diag(lineno, "mapping requires a right-hand side");
            return;
        }
        let lhs = match tokenize_lhs(&lhs_text, &self.leader, &self.localleader) {
            Ok(keys) if !keys.is_empty() => keys,
            Ok(_) => {
                self.diag(lineno, "mapping has an empty left-hand side");
                return;
            }
            Err(e) => {
                self.diag(lineno, e);
                return;
            }
        };
        let (rhs_tokens, expr) = if is_expr {
            match ExprSpec::parse(rhs_raw, &self.leader, &self.localleader) {
                Ok(spec) => (Vec::new(), Some(spec)),
                Err(e) => {
                    self.diag(lineno, e);
                    match tokenize_rhs(rhs_raw, &self.leader, &self.localleader) {
                        Ok(toks) => (toks, None),
                        Err(e) => {
                            self.diag(lineno, e);
                            return;
                        }
                    }
                }
            }
        } else {
            match tokenize_rhs(rhs_raw, &self.leader, &self.localleader) {
                Ok(toks) => (toks, None),
                Err(e) => {
                    self.diag(lineno, e);
                    return;
                }
            }
        };
        if !recursive && rhs_tokens.iter().any(|t| matches!(t, RhsToken::Action(_))) {
            self.diag(
                lineno,
                "<Action> mappings require a recursive map (nmap/xmap/…), not noremap",
            );
        }
        // Later definitions replace earlier ones in overlapping scopes.
        self.mappings.retain_mut(|m| {
            if m.lhs == lhs && m.scopes & scopes != 0 {
                m.scopes &= !scopes;
                m.scopes != 0
            } else {
                true
            }
        });
        self.mappings.push(Mapping {
            scopes,
            lhs,
            lhs_display: lhs_text,
            rhs: rhs_tokens,
            expr,
            recursive,
            line: lineno,
        });
    }

    fn handle_unmap(&mut self, lineno: usize, keyword: &str, line: &str) {
        let prefix: String = keyword
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        let scopes = scopes_for_prefix(&prefix);
        let rest = line[keyword.len()..].trim();
        let Some(lhs_text) = rest.split_whitespace().next() else {
            self.diag(lineno, "unmap requires a left-hand side");
            return;
        };
        match tokenize_lhs(lhs_text, &self.leader, &self.localleader) {
            Ok(lhs) => {
                self.mappings.retain_mut(|m| {
                    if m.lhs == lhs {
                        m.scopes &= !scopes;
                        m.scopes != 0
                    } else {
                        true
                    }
                });
            }
            Err(e) => self.diag(lineno, e),
        }
    }
}

fn trimmed_left(line: &str) -> &str {
    line.trim()
}

/// `set timeout` / `set notimeout` as an autocmd command → bool.
fn parse_timeout_command(command: &str) -> Option<bool> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if tokens.len() == 2 && tokens[0] == "set" {
        match tokens[1] {
            "timeout" => Some(true),
            "notimeout" => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

fn scopes_for_prefix(prefix: &str) -> u8 {
    // Strip the `nore`/`map` suffix: `nnoremap` -> `n`, `xmap` -> `x`,
    // bare `map`/`noremap` -> ``.
    let base = prefix
        .strip_suffix("noremap")
        .or_else(|| prefix.strip_suffix("map"))
        .unwrap_or(prefix);
    match base {
        "" => SCOPE_NORMAL | SCOPE_VISUAL | SCOPE_SELECT | SCOPE_OPERATOR,
        "n" => SCOPE_NORMAL,
        "x" => SCOPE_VISUAL,
        "o" => SCOPE_OPERATOR,
        "i" => SCOPE_INSERT,
        "s" => SCOPE_SELECT,
        "v" => SCOPE_VISUAL | SCOPE_SELECT,
        "c" => SCOPE_CMDLINE,
        _ => SCOPE_NORMAL | SCOPE_INSERT,
    }
}

fn is_map_command(keyword: &str) -> bool {
    matches!(
        keyword,
        "map"
            | "nmap"
            | "vmap"
            | "xmap"
            | "smap"
            | "omap"
            | "imap"
            | "cmap"
            | "noremap"
            | "nnoremap"
            | "vnoremap"
            | "xnoremap"
            | "snoremap"
            | "onoremap"
            | "inoremap"
            | "cnoremap"
    )
}

fn is_unmap_command(keyword: &str) -> bool {
    matches!(
        keyword,
        "unmap" | "nunmap" | "vunmap" | "xunmap" | "sunmap" | "ounmap" | "iunmap" | "cunmap"
    )
}

/// Strips a trailing `"` comment from a non-mapping line. A `"` only
/// starts a comment when preceded by whitespace and not directly
/// after `=` (a double-quoted `let` value), and never inside a
/// single-quoted string.
pub fn strip_trailing_comment(text: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_char: Option<char> = None;
    let mut prev_non_space: Option<char> = None;
    for (byte_pos, c) in text.char_indices() {
        if in_double {
            if c == '"' && prev_char != Some('\\') {
                in_double = false;
                prev_non_space = Some('"');
            }
            prev_char = Some(c);
            continue;
        }
        match c {
            '\'' => {
                in_single = !in_single;
                prev_non_space = Some('\'');
            }
            '"' if !in_single => {
                let prev_is_space = prev_char.is_some_and(|p| p.is_whitespace());
                if prev_is_space && prev_non_space != Some('=') {
                    return text[..byte_pos].trim_end();
                }
                in_double = true;
                prev_non_space = Some('"');
            }
            _ => {
                if !c.is_whitespace() {
                    prev_non_space = Some(c);
                }
            }
        }
        prev_char = Some(c);
    }
    text
}

fn parse_let_value(text: &str) -> VimValue {
    let text = strip_trailing_comment(text).trim();
    if text == "v:true" || text == "true" {
        return VimValue::Bool(true);
    }
    if text == "v:false" || text == "false" {
        return VimValue::Bool(false);
    }
    if let Some(rest) = text.strip_prefix('"') {
        // Find the closing unescaped quote.
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut prev_backslash = false;
        for c in chars.by_ref() {
            if c == '"' && !prev_backslash {
                return VimValue::Str(crate::keymap_vim::unescape_double(&out));
            }
            out.push(c);
            prev_backslash = c == '\\' && !prev_backslash;
        }
        return VimValue::Str(crate::keymap_vim::unescape_double(&out));
    }
    if let Some(rest) = text.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return VimValue::Str(rest[..end].replace("''", "'"));
        }
        return VimValue::Str(rest.to_string());
    }
    if let Ok(n) = text.parse::<i64>() {
        return VimValue::Int(n);
    }
    VimValue::Str(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Key;

    #[test]
    fn shipped_file_loads_clean_and_complete() {
        let cfg = VimConfig::shipped();
        assert!(
            cfg.diagnostics.is_empty(),
            "shipped ideavimrc must load with zero diagnostics: {:?}",
            cfg.diagnostics
        );
        assert!(cfg.options.number && cfg.options.relativenumber);
        assert_eq!(cfg.options.scrolloff, 4);
        assert_eq!(cfg.options.sidescrolloff, 8);
        assert!(!cfg.options.wrap);
        assert!(cfg.options.incsearch && cfg.options.hlsearch);
        assert!(cfg.options.ignorecase && cfg.options.smartcase);
        assert!(cfg.options.showmode && cfg.options.showcmd);
        assert!(
            cfg.options.highlightedyank,
            "shipped ideavimrc opts into yank flash (kestrel#131)"
        );
        assert_eq!(cfg.options.timeoutlen, 500);
        assert!(cfg.options.unnamedplus);
        assert!(cfg.options.commentary && cfg.options.surround);
        assert!(cfg.options.mini_ai && cfg.options.argtextobj);
        assert!(cfg.options.which_key);
        assert!(!cfg.options.timeout, "which-key block sets notimeout");
        assert_eq!(cfg.insert_timeout, Some(true));
        assert_eq!(cfg.normal_timeout, Some(false));
        assert_eq!(cfg.handlers.len(), 10);
        assert_eq!(
            cfg_which_desc_count(&cfg),
            100,
            "all WhichKeyDesc entries present"
        );
    }

    fn cfg_which_desc_count(cfg: &VimConfig) -> usize {
        cfg.globals
            .keys()
            .filter(|k| k.starts_with("WhichKeyDesc_"))
            .count()
    }

    #[test]
    fn shipped_mappings_cover_leader_table() {
        let cfg = VimConfig::shipped();
        let seqs = cfg.mappings.leader_sequences();
        // Recount of the shipped file: 93 leader-mapping lines over
        // 87 distinct leader sequences (the issue's draft table
        // estimated 66; the file wins per the issue instructions).
        // 87 leaves + 12 group labels + the hidden `jj` = the 100
        // WhichKeyDesc entries.
        assert_eq!(seqs.len(), 87, "leader sequences: {seqs:?}");
        // Every mapped leader sequence has a Which-Key description.
        for seq in &seqs {
            assert!(
                cfg.which_key.has_description(seq),
                "no WhichKeyDesc for {:?}",
                crate::keymap_vim::keys_to_notation(seq)
            );
        }
        // Non-leader mappings exist too (gd, jj, H, <C-s>, …).
        assert!(cfg.mappings.len() > 120);
        assert_eq!(
            cfg.mappings.leader(),
            &[Key::Char(' ')][..],
            "mapleader is a space"
        );
    }

    #[test]
    fn every_action_in_shipped_file_is_known() {
        let cfg = VimConfig::shipped();
        let mut found = 0;
        for m in cfg.mappings.mappings() {
            for t in &m.rhs {
                if let crate::keymap_vim::RhsToken::Action(id) = t {
                    found += 1;
                    assert!(
                        crate::keymap_vim::action_to_command(id).is_some(),
                        "unknown IntelliJ action {id} (line {})",
                        m.line
                    );
                }
            }
        }
        assert!(found >= 80, "expected many action mappings, got {found}");
    }

    #[test]
    fn unsupported_lines_diagnose_but_load_continues() {
        let cfg = VimConfig::load(
            "set number\nfrobnicate this\nset notanumber=3\nlet mapleader = \",\"\nnnoremap <leader>x <Nop>\n",
        );
        assert_eq!(cfg.diagnostics.len(), 2);
        assert_eq!(cfg.diagnostics[0].line, 2);
        assert!(cfg.options.number);
        assert_eq!(cfg.mappings.leader(), &[Key::Char(',')][..]);
        assert!(cfg
            .mappings
            .exact(1, &[Key::Char(','), Key::Char('x')])
            .is_some());
    }

    #[test]
    fn try_catch_and_if_else() {
        let cfg = VimConfig::load(
            "let g:flag = 1\ntry\n  if g:flag\n    set number\n  else\n    set relativenumber\n  endif\ncatch /E518/\n  set nonumber\nendtry\n",
        );
        assert!(cfg.diagnostics.is_empty());
        assert!(cfg.options.number && !cfg.options.relativenumber);

        let cfg = VimConfig::load(
            "try\n  set which-key\ncatch /E518/\n  let g:lazyvim_which_key = 0\nendtry\n",
        );
        // which-key is known, so the catch body is skipped.
        assert!(cfg.options.which_key);
        assert!(!cfg.globals.contains_key("lazyvim_which_key"));

        let cfg =
            VimConfig::load("try\n  set nosuchoption\ncatch /E518/\n  let g:caught = 1\nendtry\n");
        assert!(cfg.diagnostics.is_empty(), "caught E518 is silent");
        assert_eq!(cfg.globals.get("caught"), Some(&VimValue::Int(1)));
    }

    #[test]
    fn action_with_noremap_warns() {
        let cfg = VimConfig::load("nnoremap <leader>x <Action>(SaveAll)\n");
        assert_eq!(cfg.diagnostics.len(), 1);
        assert!(cfg.diagnostics[0].message.contains("<Action>"));
    }

    #[test]
    fn augroup_autocmd_timeout_derivation() {
        let cfg = VimConfig::load(
            "augroup T\n  autocmd!\naugroup END\nset notimeout\naugroup T\n  autocmd InsertEnter * set timeout\n  autocmd InsertLeave * set notimeout\naugroup END\n",
        );
        assert_eq!(cfg.insert_timeout, Some(true));
        assert_eq!(cfg.normal_timeout, Some(false));
        assert_eq!(cfg.autocmds.len(), 2);
    }

    #[test]
    fn unmap_removes_mapping() {
        let cfg = VimConfig::load("nnoremap zz:w<CR>\nnunmap zz\n");
        assert!(cfg.mappings.is_empty());
    }

    #[test]
    fn never_panics_on_garbage() {
        for text in [
            "",
            "\" just a comment",
            "let",
            "let mapleader =",
            "nnoremap <leader",
            "<Action>(\nnmap ",
            "if\nelse\nendif\nendif\ntry\ncatch\nendtry\nendtry\n",
            "set =\nset !\nlet g:x = \"unterminated\n",
            "\u{0}\u{fffd} set number",
        ] {
            let cfg = VimConfig::load(text);
            let _ = format!("{:?}", cfg.diagnostics);
        }
    }
}
