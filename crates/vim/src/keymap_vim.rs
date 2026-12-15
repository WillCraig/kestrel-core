//! Vim-style mapping table, key-notation tokenising and the
//! IntelliJ `<Action>(…)` → Kestrel command translation (issue #96).
//!
//! A [`Mapping`] binds a left-hand key sequence (after `<leader>`
//! expansion) in one or more mode scopes to right-hand [`RhsToken`]s:
//! plain keys, `<Action>(Id)` (looked up in [`action_to_command`]),
//! `<Plug>Name` / `<Plug>(name)` plugin entry points, and `<Nop>`. `<expr>` mappings
//! store a parsed [`ExprSpec`] (ternary over `v:count` /
//! `v:searchforward`) instead of fixed tokens.
//!
//! Behaviour is re-derived from the documented IdeaVim/Vim mapping
//! conventions; no IdeaVim, Vim or Neovim source was consulted beyond
//! Will's own `.ideavimrc` (the shipped fixture).

use crate::state::Key;

/// Mode scope bit: Normal mode (`nmap`).
pub const SCOPE_NORMAL: u8 = 1;
/// Mode scope bit: Visual mode (`xmap`, and `vmap`).
pub const SCOPE_VISUAL: u8 = 2;
/// Mode scope bit: Operator-pending mode (`omap`).
pub const SCOPE_OPERATOR: u8 = 4;
/// Mode scope bit: Insert mode (`imap`).
pub const SCOPE_INSERT: u8 = 8;
/// Mode scope bit: Select mode (`smap`).
pub const SCOPE_SELECT: u8 = 16;
/// Mode scope bit: Command-line mode (`cmap`; stored, never dispatched
/// by the replay engine).
pub const SCOPE_CMDLINE: u8 = 32;

/// One token of a mapping's right-hand side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RhsToken {
    /// A plain keystroke to feed (built-in dispatch for `noremap`,
    /// itself remapped for recursive maps).
    Key(Key),
    /// An IntelliJ action id from `<Action>(Id)`.
    Action(String),
    /// A plugin entry point from `<Plug>Name` or `<Plug>(name)`
    /// (the parenthesised form keeps its parens, e.g.
    /// `"(easymotion-s)"`, issue #460).
    Plug(String),
    /// `<Nop>` — do nothing.
    Nop,
}

/// A parsed `<expr>` condition: the subset Will's file uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprCond {
    /// `v:count == 0`
    CountIsZero,
    /// `v:count != 0`
    CountNonZero,
    /// `v:count > 0`
    CountPositive,
    /// `v:searchforward` (forward is the last search direction).
    SearchForward,
    /// `!v:searchforward`
    SearchBackward,
}

/// A parsed `<expr>` mapping body: `cond ? then : else`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprSpec {
    /// The condition.
    pub cond: ExprCond,
    /// Keys taken when the condition holds.
    pub then_tokens: Vec<RhsToken>,
    /// Keys taken when it does not.
    pub else_tokens: Vec<RhsToken>,
}

impl ExprSpec {
    /// Parses `cond ? 'a' : 'b'` (single- or double-quoted branches).
    ///
    /// # Errors
    ///
    /// Returns a message for conditions/branches outside the supported
    /// subset.
    pub fn parse(text: &str, leader: &str, localleader: &str) -> Result<Self, String> {
        let (cond_text, rest) =
            split_ternary(text.trim()).ok_or_else(|| format!("unsupported <expr>: {text:?}"))?;
        let cond = parse_cond(cond_text.trim())?;
        let (then_text, else_text) =
            split_branches(rest).ok_or_else(|| format!("unsupported <expr> branches: {text:?}"))?;
        Ok(Self {
            cond,
            then_tokens: tokenize_rhs(&unquote(&then_text)?, leader, localleader)?,
            else_tokens: tokenize_rhs(&unquote(&else_text)?, leader, localleader)?,
        })
    }

    /// Evaluates against the replay-time count and search direction,
    /// returning the chosen branch tokens.
    pub fn evaluate(&self, count: usize, search_forward: bool) -> &[RhsToken] {
        let holds = match self.cond {
            ExprCond::CountIsZero => count == 0,
            ExprCond::CountNonZero | ExprCond::CountPositive => count > 0,
            ExprCond::SearchForward => search_forward,
            ExprCond::SearchBackward => !search_forward,
        };
        if holds {
            &self.then_tokens
        } else {
            &self.else_tokens
        }
    }
}

fn parse_cond(text: &str) -> Result<ExprCond, String> {
    let squished: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    Ok(match squished.as_str() {
        "v:count==0" => ExprCond::CountIsZero,
        "v:count!=0" => ExprCond::CountNonZero,
        "v:count>0" => ExprCond::CountPositive,
        "v:searchforward" => ExprCond::SearchForward,
        "!v:searchforward" => ExprCond::SearchBackward,
        other => return Err(format!("unsupported <expr> condition: {other:?}")),
    })
}

/// Splits `cond ? rest` at the first top-level `?`.
fn split_ternary(text: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '?' => return Some((&text[..i], &text[i + 1..])),
            _ => {}
        }
    }
    None
}

/// Splits `'then' : 'else'` at the top-level `:`.
fn split_branches(text: &str) -> Option<(String, String)> {
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == ':' => {
                return Some((
                    text[..i].trim().to_string(),
                    text[i + 1..].trim().to_string(),
                ));
            }
            _ => {}
        }
    }
    None
}

fn unquote(text: &str) -> Result<String, String> {
    let text = text.trim();
    if let Some(inner) = text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        Ok(inner.replace("''", "'"))
    } else if let Some(inner) = text.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Ok(unescape_double(inner))
    } else {
        Err(format!("expected a quoted <expr> branch: {text:?}"))
    }
}

/// Vim double-quoted-string escapes (the subset config files use).
pub fn unescape_double(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Expands a leader string (e.g. `" "`, `"\\"`) into keys.
fn leader_keys(leader: &str) -> Vec<Key> {
    if leader.is_empty() {
        vec![Key::Char('\\')]
    } else {
        leader.chars().map(Key::Char).collect()
    }
}

/// Reads one `<…>` group starting after `<`; returns its inner text
/// and the byte index just past `>`.
fn read_angle(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut inner = String::new();
    let mut i = start;
    while i < chars.len() {
        if chars[i] == '>' {
            return Some((inner, i + 1));
        }
        inner.push(chars[i]);
        i += 1;
    }
    None
}

/// Tokenises a left-hand side (`<leader>ff`, `<C-w>h`, `jj`, …).
/// `<leader>`/`<localleader>` expand with the values in force.
///
/// # Errors
///
/// Returns a message for an unterminated `<…>` group.
pub fn tokenize_lhs(text: &str, leader: &str, localleader: &str) -> Result<Vec<Key>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            out.push(Key::Char(chars[i]));
            i += 1;
            continue;
        }
        let Some((inner, next)) = read_angle(&chars, i + 1) else {
            // A lone trailing `<` is the literal less-than key
            // (`xnoremap < <gv`); anything longer is malformed.
            if i + 1 >= chars.len() {
                out.push(Key::Char('<'));
                i += 1;
                continue;
            }
            return Err(format!("unterminated <…> in key notation: {text:?}"));
        };
        i = next;
        if inner.eq_ignore_ascii_case("leader") {
            out.extend(leader_keys(leader));
        } else if inner.eq_ignore_ascii_case("localleader") {
            out.extend(leader_keys(localleader));
        } else if let Some(k) = angle_key(&inner) {
            out.push(k);
        } else {
            // Unknown notation is kept literal, character by character.
            out.push(Key::Char('<'));
            out.extend(inner.chars().map(Key::Char));
            out.push(Key::Char('>'));
        }
    }
    Ok(out)
}

/// Parses one angle-bracket key name (`C-h`, `Esc`, `Space`, `A-j`,
/// `S-a`, …) into a [`Key`], if it is a plain key.
pub fn angle_key(inner: &str) -> Option<Key> {
    let lower = inner.to_ascii_lowercase();
    match lower.as_str() {
        "esc" | "escape" => return Some(Key::Esc),
        "cr" | "enter" | "return" => return Some(Key::Enter),
        "bs" | "backspace" => return Some(Key::Backspace),
        "tab" => return Some(Key::Tab),
        "space" => return Some(Key::Char(' ')),
        "lt" => return Some(Key::Char('<')),
        "bar" => return Some(Key::Char('|')),
        _ => {}
    }
    let mut chars = lower.chars();
    match (chars.next(), chars.next()) {
        (Some('c'), Some('-')) => {
            let c = chars.next()?;
            if chars.next().is_none() {
                return Some(Key::Ctrl(c));
            }
            None
        }
        (Some('a') | Some('m'), Some('-')) => {
            let c = chars.next()?;
            if chars.next().is_none() {
                return Some(Key::Alt(c));
            }
            None
        }
        (Some('s'), Some('-')) => {
            let c = chars.next()?;
            if chars.next().is_none() && c.is_ascii_alphabetic() {
                return Some(Key::Char(c.to_ascii_uppercase()));
            }
            None
        }
        _ => None,
    }
}

/// Tokenises a right-hand side, recognising `<Action>(Id)`,
/// `<Plug>Name` and `<Nop>` in addition to plain keys.
///
/// # Errors
///
/// Returns a message for malformed `<Action>`/`<…>` groups.
pub fn tokenize_rhs(text: &str, leader: &str, localleader: &str) -> Result<Vec<RhsToken>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            out.push(RhsToken::Key(Key::Char(chars[i])));
            i += 1;
            continue;
        }
        let Some((inner, next)) = read_angle(&chars, i + 1) else {
            out.push(RhsToken::Key(Key::Char('<')));
            i += 1;
            continue;
        };
        let lower = inner.to_ascii_lowercase();
        if lower == "action" {
            // <Action>(Id)
            if next >= chars.len() || chars[next] != '(' {
                return Err(format!("expected (Id) after <Action> in {text:?}"));
            }
            let mut j = next + 1;
            let mut id = String::new();
            while j < chars.len() && chars[j] != ')' {
                id.push(chars[j]);
                j += 1;
            }
            if j >= chars.len() {
                return Err(format!("unterminated <Action>(…) in {text:?}"));
            }
            out.push(RhsToken::Action(id));
            i = j + 1;
            continue;
        }
        if lower == "plug" {
            // Parenthesised form `<Plug>(name)` (easymotion-style,
            // issue #460): the name keeps its parens so messages
            // render `<Plug>(name)` faithfully. The bare form
            // `<Plug>Name` reads `[A-Za-z0-9_-]` as before.
            if next < chars.len() && chars[next] == '(' {
                let mut j = next + 1;
                let mut inner = String::new();
                while j < chars.len() && chars[j] != ')' {
                    inner.push(chars[j]);
                    j += 1;
                }
                if j >= chars.len() {
                    return Err(format!("unterminated <Plug>(…) in {text:?}"));
                }
                if inner.is_empty() {
                    return Err(format!("expected a name after <Plug>( in {text:?}"));
                }
                out.push(RhsToken::Plug(format!("({inner})")));
                i = j + 1;
                continue;
            }
            let mut j = next;
            let mut name = String::new();
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-')
            {
                name.push(chars[j]);
                j += 1;
            }
            if name.is_empty() {
                return Err(format!("expected a name after <Plug> in {text:?}"));
            }
            out.push(RhsToken::Plug(name));
            i = j;
            continue;
        }
        if lower == "nop" {
            out.push(RhsToken::Nop);
            i = next;
            continue;
        }
        if lower == "leader" {
            for k in leader_keys(leader) {
                out.push(RhsToken::Key(k));
            }
            i = next;
            continue;
        }
        if lower == "localleader" {
            for k in leader_keys(localleader) {
                out.push(RhsToken::Key(k));
            }
            i = next;
            continue;
        }
        match angle_key(&inner) {
            Some(k) => {
                out.push(RhsToken::Key(k));
                i = next;
            }
            None => {
                out.push(RhsToken::Key(Key::Char('<')));
                out.extend(inner.chars().map(|c| RhsToken::Key(Key::Char(c))));
                out.push(RhsToken::Key(Key::Char('>')));
                i = next;
            }
        }
    }
    Ok(out)
}

/// One mapping-table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// Mode scopes this mapping applies in (bitmask of `SCOPE_*`).
    pub scopes: u8,
    /// Left-hand keys after leader expansion.
    pub lhs: Vec<Key>,
    /// Left-hand notation as written (for listings/debugging).
    pub lhs_display: String,
    /// Right-hand tokens (empty for `<expr>` mappings).
    pub rhs: Vec<RhsToken>,
    /// Parsed `<expr>` body, when the mapping used `<expr>`.
    pub expr: Option<ExprSpec>,
    /// Recursive map (`nmap`) vs `noremap`.
    pub recursive: bool,
    /// 1-based source line.
    pub line: usize,
}

/// The parsed mapping table plus the leader keys it was built with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingTable {
    mappings: Vec<Mapping>,
    leader: Vec<Key>,
    localleader: Vec<Key>,
}

impl MappingTable {
    /// Creates an empty table with Vim's default leader (`\`).
    pub fn new() -> Self {
        Self {
            mappings: Vec::new(),
            leader: vec![Key::Char('\\')],
            localleader: vec![Key::Char('\\')],
        }
    }

    /// Sets the leader keys (config load does this from `mapleader`).
    pub fn set_leader(&mut self, leader: Vec<Key>) {
        if !leader.is_empty() {
            self.leader = leader;
        }
    }

    /// Sets the local-leader keys.
    pub fn set_localleader(&mut self, leader: Vec<Key>) {
        if !leader.is_empty() {
            self.localleader = leader;
        }
    }

    /// The leader keys.
    pub fn leader(&self) -> &[Key] {
        &self.leader
    }

    /// The local-leader keys.
    pub fn localleader(&self) -> &[Key] {
        &self.localleader
    }

    /// All mappings in insertion order.
    pub fn mappings(&self) -> &[Mapping] {
        &self.mappings
    }

    /// Whether the table has no mappings.
    pub fn is_empty(&self) -> bool {
        self.mappings.is_empty()
    }

    /// Number of mappings.
    pub fn len(&self) -> usize {
        self.mappings.len()
    }

    /// Inserts a mapping, replacing any existing mapping for the same
    /// left-hand side in overlapping scopes (later definitions win,
    /// as in Vim). Returns the replaced count.
    pub fn insert(&mut self, mapping: Mapping) -> usize {
        let mut replaced = 0;
        let mut scopes = mapping.scopes;
        let lhs = mapping.lhs.clone();
        self.mappings.retain_mut(|m| {
            if m.lhs == lhs && m.scopes & scopes != 0 {
                m.scopes &= !scopes;
                replaced += 1;
                m.scopes != 0
            } else {
                true
            }
        });
        let _ = &mut scopes;
        self.mappings.push(mapping);
        replaced
    }

    /// Removes mappings for `lhs` in `scopes` (for `*unmap`).
    pub fn remove(&mut self, lhs: &[Key], scopes: u8) -> usize {
        let before = self.mappings.len();
        self.mappings.retain_mut(|m| {
            if m.lhs == lhs {
                m.scopes &= !scopes;
                m.scopes != 0
            } else {
                true
            }
        });
        before - self.mappings.len()
    }

    /// The exact mapping for `lhs` in `scope`, if any.
    pub fn exact(&self, scope: u8, lhs: &[Key]) -> Option<&Mapping> {
        self.mappings
            .iter()
            .find(|m| m.scopes & scope != 0 && m.lhs.as_slice() == lhs)
    }

    /// Whether any mapping in `scope` strictly extends `prefix`.
    pub fn has_longer(&self, scope: u8, prefix: &[Key]) -> bool {
        self.mappings.iter().any(|m| {
            m.scopes & scope != 0 && m.lhs.len() > prefix.len() && m.lhs.starts_with(prefix)
        })
    }

    /// Whether `prefix` is a prefix of (or equal to) any mapping.
    pub fn has_prefix(&self, scope: u8, prefix: &[Key]) -> bool {
        self.mappings
            .iter()
            .any(|m| m.scopes & scope != 0 && m.lhs.starts_with(prefix))
    }

    /// Distinct leader-prefixed left-hand sides (normal+visual),
    /// in first-seen order.
    pub fn leader_sequences(&self) -> Vec<Vec<Key>> {
        let mut seen: Vec<Vec<Key>> = Vec::new();
        for m in &self.mappings {
            if !self.leader.is_empty()
                && m.lhs.len() > self.leader.len()
                && m.lhs.starts_with(&self.leader)
                && !seen.contains(&m.lhs)
            {
                seen.push(m.lhs.clone());
            }
        }
        seen
    }

    /// Display notation for a key sequence (leader shown as the
    /// leader keys themselves; see [`keys_to_notation`]).
    pub fn notation(keys: &[Key]) -> String {
        keys_to_notation(keys)
    }
}

/// Renders keys back to notation (`<Esc>`, `a`, `<C-s>`, …).
pub fn keys_to_notation(keys: &[Key]) -> String {
    keys.iter().map(Key::notation).collect()
}

/// What an IntelliJ `<Action>(…)` id translates to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionMap {
    /// Kestrel command id.
    pub command_id: &'static str,
    /// Human-readable title (palette + stub message).
    pub title: &'static str,
    /// Palette category.
    pub category: &'static str,
    /// Stub commands only show “Not available yet: <title>”.
    pub stub: bool,
}

const fn mapped(
    command_id: &'static str,
    title: &'static str,
    category: &'static str,
) -> ActionMap {
    ActionMap {
        command_id,
        title,
        category,
        stub: false,
    }
}

const fn stubbed(
    command_id: &'static str,
    title: &'static str,
    category: &'static str,
) -> ActionMap {
    ActionMap {
        command_id,
        title,
        category,
        stub: true,
    }
}

/// The IntelliJ-action → Kestrel-command table for Will's file
/// (issue #96 checklist). Unknown ids return `None`.
pub fn action_to_command(action: &str) -> Option<ActionMap> {
    Some(match action {
        "SaveAll" => mapped("editor.saveAll", "Save All", "file"),
        "GotoFile" => mapped("finder.show", "Show File Finder", "finder"),
        "Switcher" => mapped("buffer.switcher", "Switch Buffer", "buffer"),
        "RecentFiles" => mapped("buffer.recent", "Recent Files", "buffer"),
        "NewScratchFile" => mapped("buffer.newScratch", "New Scratch File", "buffer"),
        "ActivateProjectToolWindow" => mapped("explorer.toggle", "Toggle Explorer", "explorer"),
        "SelectInProjectView" => mapped("explorer.revealCurrent", "Reveal in Explorer", "explorer"),
        "ActivateTerminalToolWindow" => {
            mapped("workbench.toggleTerminal", "Toggle Terminal", "terminal")
        }
        "CloseAllEditorsButActive" => mapped("buffer.closeOthers", "Close Other Buffers", "buffer"),
        "PinActiveTab" => mapped("buffer.togglePin", "Pin Buffer", "buffer"),
        "CloseAllUnpinnedEditors" => {
            mapped("buffer.closeUnpinned", "Close Unpinned Buffers", "buffer")
        }
        "CloseAllToTheLeft" => mapped("buffer.closeToLeft", "Close Buffers to the Left", "buffer"),
        "CloseAllToTheRight" => mapped(
            "buffer.closeToRight",
            "Close Buffers to the Right",
            "buffer",
        ),
        "FindInPath" => mapped("search.project", "Search in Project", "search"),
        "Find" => mapped("editor.find", "Find", "editor"),
        "ReplaceInPath" => mapped("search.replaceProject", "Replace in Project", "search"),
        "FileStructurePopup" => mapped("symbol.documentSymbols", "File Structure", "symbol"),
        "GotoSymbol" => mapped("symbol.workspaceSymbols", "Go to Symbol", "symbol"),
        "GotoAction" => mapped("workbench.showCommands", "Show Commands", "workbench"),
        "GotoDeclaration" => mapped("lsp.gotoDefinition", "Go to Definition", "lsp"),
        "GotoImplementation" => mapped("lsp.gotoImplementation", "Go to Implementation", "lsp"),
        "GotoTypeDeclaration" => mapped("lsp.gotoTypeDefinition", "Go to Type Definition", "lsp"),
        "FindUsages" => mapped("lsp.references", "Find Usages", "lsp"),
        "ShowHoverInfo" => mapped("lsp.hover", "Show Hover", "lsp"),
        "ParameterInfo" => mapped("lsp.signatureHelp", "Signature Help", "lsp"),
        "ShowIntentionActions" => mapped("lsp.codeActions", "Code Actions", "lsp"),
        "RenameElement" => mapped("lsp.rename", "Rename Symbol", "lsp"),
        "ReformatCode" => mapped("lsp.format", "Format", "lsp"),
        "OptimizeImports" => mapped("lsp.organizeImports", "Organize Imports", "lsp"),
        "ActivateStructureToolWindow" => mapped("outline.toggle", "Toggle Outline", "symbol"),
        "ShowErrorDescription" => {
            mapped("diagnostics.showDetail", "Show Diagnostic", "diagnostics")
        }
        "GotoNextError" => mapped("diagnostics.next", "Next Diagnostic", "diagnostics"),
        "GotoPreviousError" => mapped("diagnostics.previous", "Previous Diagnostic", "diagnostics"),
        "ActivateProblemsViewToolWindow" => {
            mapped("diagnostics.togglePanel", "Toggle Problems", "diagnostics")
        }
        "ActivateFindToolWindow" => {
            mapped("search.toggleResults", "Toggle Search Results", "search")
        }
        "SplitHorizontally" => mapped("window.splitBelow", "Split Below", "window"),
        "SplitVertically" => mapped("window.splitRight", "Split Right", "window"),
        "MaximizeEditorInSplit" => mapped("window.toggleMaximize", "Maximize Split", "window"),
        "ActivateVersionControlToolWindow" => mapped("git.togglePanel", "Toggle Git Panel", "git"),
        "ActivateCommitToolWindow" => mapped("git.commitPanel", "Commit Panel", "git"),
        "Vcs.Show.Log" => mapped("git.log", "Git Log", "git"),
        "Vcs.ShowTabbedFileHistory" => mapped("git.fileHistory", "File History", "git"),
        "Annotate" => stubbed("git.toggleBlame", "Toggle Blame", "git"),
        "Compare.SameVersion" => mapped("git.diffFile", "Diff File", "git"),
        "VcsShowNextChangeMarker" => mapped("git.nextHunk", "Next Hunk", "git"),
        "VcsShowPrevChangeMarker" => mapped("git.previousHunk", "Previous Hunk", "git"),
        "Debug" => mapped("task.run", "Run (Debug Configuration)", "task"),
        "ChooseDebugConfiguration" => mapped("task.choose", "Choose Configuration", "task"),
        "Resume" => stubbed("debug.resume", "Resume Debugger", "debug"),
        "ToggleLineBreakpoint" => stubbed("debug.toggleBreakpoint", "Toggle Breakpoint", "debug"),
        "EditBreakpoint" => stubbed("debug.editBreakpoint", "Edit Breakpoint", "debug"),
        "RunToCursor" => stubbed("debug.runToCursor", "Run to Cursor", "debug"),
        "StepInto" => stubbed("debug.stepInto", "Step Into", "debug"),
        "StepOut" => stubbed("debug.stepOut", "Step Out", "debug"),
        "StepOver" => stubbed("debug.stepOver", "Step Over", "debug"),
        "Pause" => stubbed("debug.pause", "Pause Debugger", "debug"),
        "Stop" => mapped("task.cancel", "Cancel Task", "task"),
        "ActivateDebugToolWindow" => mapped("task.toggleOutput", "Toggle Run Output", "task"),
        "EvaluateExpression" => stubbed("debug.evaluate", "Evaluate Expression", "debug"),
        "Run" => mapped("task.run", "Run", "task"),
        "RunClass" => mapped("task.runContext", "Run Context", "task"),
        "ChooseRunConfiguration" => mapped("task.choose", "Choose Run Configuration", "task"),
        "copilot.chat.show" => stubbed("ai.chat", "Copilot Chat", "ai"),
        "copilot.chat.inline" => stubbed("ai.inlineChat", "Copilot Inline Chat", "ai"),
        "copilot.openStatus" => stubbed("ai.status", "Copilot Status", "ai"),
        "copilot.settings" => stubbed("ai.settings", "Copilot Settings", "ai"),
        "InsertInlineCompletionAction" => {
            mapped("completion.accept", "Accept Completion", "completion")
        }
        "InsertInlineCompletionWordAction" => mapped(
            "completion.acceptWord",
            "Accept Completion Word",
            "completion",
        ),
        "InsertInlineCompletionLineAction" => mapped(
            "completion.acceptLine",
            "Accept Completion Line",
            "completion",
        ),
        "CallInlineCompletionAction" => {
            mapped("completion.trigger", "Trigger Completion", "completion")
        }
        "NextInlineCompletionSuggestionAction" => {
            mapped("completion.next", "Next Completion", "completion")
        }
        "PrevInlineCompletionSuggestionAction" => {
            mapped("completion.previous", "Previous Completion", "completion")
        }
        "ToggleZenMode" => mapped("workbench.toggleZen", "Toggle Zen Mode", "workbench"),
        "MoveLineDown" => mapped("editor.moveLineDown", "Move Line Down", "editor"),
        "MoveLineUp" => mapped("editor.moveLineUp", "Move Line Up", "editor"),
        _ => return None,
    })
}

/// All IntelliJ action ids in the translation table (for coverage
/// tests against the shipped file).
pub fn known_actions() -> Vec<&'static str> {
    [
        "SaveAll",
        "GotoFile",
        "Switcher",
        "RecentFiles",
        "NewScratchFile",
        "ActivateProjectToolWindow",
        "SelectInProjectView",
        "ActivateTerminalToolWindow",
        "CloseAllEditorsButActive",
        "PinActiveTab",
        "CloseAllUnpinnedEditors",
        "CloseAllToTheLeft",
        "CloseAllToTheRight",
        "FindInPath",
        "Find",
        "ReplaceInPath",
        "FileStructurePopup",
        "GotoSymbol",
        "GotoAction",
        "GotoDeclaration",
        "GotoImplementation",
        "GotoTypeDeclaration",
        "FindUsages",
        "ShowHoverInfo",
        "ParameterInfo",
        "ShowIntentionActions",
        "RenameElement",
        "ReformatCode",
        "OptimizeImports",
        "ActivateStructureToolWindow",
        "ShowErrorDescription",
        "GotoNextError",
        "GotoPreviousError",
        "ActivateProblemsViewToolWindow",
        "ActivateFindToolWindow",
        "SplitHorizontally",
        "SplitVertically",
        "MaximizeEditorInSplit",
        "ActivateVersionControlToolWindow",
        "ActivateCommitToolWindow",
        "Vcs.Show.Log",
        "Vcs.ShowTabbedFileHistory",
        "Annotate",
        "Compare.SameVersion",
        "VcsShowNextChangeMarker",
        "VcsShowPrevChangeMarker",
        "Debug",
        "ChooseDebugConfiguration",
        "Resume",
        "ToggleLineBreakpoint",
        "EditBreakpoint",
        "RunToCursor",
        "StepInto",
        "StepOut",
        "StepOver",
        "Pause",
        "Stop",
        "ActivateDebugToolWindow",
        "EvaluateExpression",
        "Run",
        "RunClass",
        "ChooseRunConfiguration",
        "copilot.chat.show",
        "copilot.chat.inline",
        "copilot.openStatus",
        "copilot.settings",
        "InsertInlineCompletionAction",
        "InsertInlineCompletionWordAction",
        "InsertInlineCompletionLineAction",
        "CallInlineCompletionAction",
        "NextInlineCompletionSuggestionAction",
        "PrevInlineCompletionSuggestionAction",
        "ToggleZenMode",
        "MoveLineDown",
        "MoveLineUp",
    ]
    .to_vec()
}

/// A command registration spec for the shell/command registry:
/// every command id the IdeaVim table (or the engine's built-in
/// window/tab/history handling) can emit, stubs included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command id (e.g. `buffer.close`).
    pub id: &'static str,
    /// Human-readable title.
    pub title: &'static str,
    /// Palette category.
    pub category: &'static str,
    /// Stub: dispatch shows “Not available yet: <title>”.
    pub stub: bool,
}

/// Every command id reachable from Will's ideavimrc, de-duplicated
/// in first-seen order. The shell registers these in its
/// `CommandRegistry`; the engine emits [`crate::state::VimEffect::Command`]
/// for non-stubs and a “Not available yet” message for stubs.
pub fn ideavim_command_specs() -> Vec<CommandSpec> {
    let mut specs: Vec<CommandSpec> = Vec::new();
    let mut push = |id: &'static str, title: &'static str, category: &'static str, stub: bool| {
        if !specs.iter().any(|s| s.id == id) {
            specs.push(CommandSpec {
                id,
                title,
                category,
                stub,
            });
        }
    };
    for action in known_actions() {
        if let Some(info) = action_to_command(action) {
            push(info.command_id, info.title, info.category, info.stub);
        }
    }
    // Non-`<Action>` commands the file reaches via `:ex`, `<C-^>`,
    // `gt`/`gT` and `<C-w>` sequences.
    for (id, title, category) in [
        ("buffer.alternate", "Alternate Buffer", "buffer"),
        ("buffer.close", "Close Buffer", "buffer"),
        ("buffer.previousTab", "Previous Tab", "buffer"),
        ("buffer.nextTab", "Next Tab", "buffer"),
        ("buffer.firstTab", "First Tab", "buffer"),
        ("buffer.lastTab", "Last Tab", "buffer"),
        ("window.focusLeft", "Focus Split Left", "window"),
        ("window.focusDown", "Focus Split Below", "window"),
        ("window.focusUp", "Focus Split Above", "window"),
        ("window.focusRight", "Focus Split Right", "window"),
        ("window.close", "Close Split", "window"),
        ("window.cycleFocus", "Focus Next Split", "window"),
        ("window.focusPrevious", "Focus Previous Split", "window"),
        ("window.closeOthers", "Close Other Splits", "window"),
        ("window.equalizeSizes", "Equalize Split Sizes", "window"),
        ("vim.commandHistory", "Command History", "vim"),
        ("vim.searchHistory", "Search History", "vim"),
        ("vim.showRegisters", "Show Registers", "vim"),
        ("vim.showJumps", "Show Jumps", "vim"),
        ("vim.showMarks", "Show Marks", "vim"),
        ("vim.listMappings", "List Mappings", "vim"),
        ("vim.listLeaderMappings", "List Leader Mappings", "vim"),
        ("vim.clearSearchHighlight", "Clear Search Highlight", "vim"),
        ("editor.toggleLineNumbers", "Toggle Line Numbers", "editor"),
        (
            "editor.toggleRelativeLineNumbers",
            "Toggle Relative Line Numbers",
            "editor",
        ),
        ("editor.toggleWrap", "Toggle Wrap", "editor"),
    ] {
        push(id, title, category, false);
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lhs_leader_and_angles() {
        let keys = tokenize_lhs("<leader>ff", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Char(' '), Key::Char('f'), Key::Char('f')]);
        let keys = tokenize_lhs("<leader><Bar>", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Char(' '), Key::Char('|')]);
        let keys = tokenize_lhs("<C-h>", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Ctrl('h')]);
        let keys = tokenize_lhs("<leader>s\"", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Char(' '), Key::Char('s'), Key::Char('"')]);
        let keys = tokenize_lhs("[b", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Char('['), Key::Char('b')]);
        let keys = tokenize_lhs("<A-j>", " ", "\\").unwrap();
        assert_eq!(keys, vec![Key::Alt('j')]);
        assert!(tokenize_lhs("<leader", " ", "\\").is_err());
    }

    #[test]
    fn rhs_action_plug_nop() {
        let toks = tokenize_rhs("<Action>(SaveAll)", " ", "\\").unwrap();
        assert_eq!(toks, vec![RhsToken::Action("SaveAll".into())]);
        let toks = tokenize_rhs("<Plug>YSurround", " ", "\\").unwrap();
        assert_eq!(toks, vec![RhsToken::Plug("YSurround".into())]);
        let toks = tokenize_rhs("<Nop>", " ", "\\").unwrap();
        assert_eq!(toks, vec![RhsToken::Nop]);
        let toks = tokenize_rhs("<C-w>h", " ", "\\").unwrap();
        assert_eq!(
            toks,
            vec![RhsToken::Key(Key::Ctrl('w')), RhsToken::Key(Key::Char('h'))]
        );
        let toks = tokenize_rhs("<C-^>", " ", "\\").unwrap();
        assert_eq!(toks, vec![RhsToken::Key(Key::Ctrl('^'))]);
        assert!(tokenize_rhs("<Action>(SaveAll", " ", "\\").is_err());
    }

    #[test]
    fn expr_parsing_and_eval() {
        let e = ExprSpec::parse("v:count == 0 ? 'gj' : 'j'", " ", "\\").unwrap();
        assert_eq!(e.evaluate(0, true), e.then_tokens.as_slice());
        assert_eq!(e.evaluate(5, true), e.else_tokens.as_slice());
        let e = ExprSpec::parse("v:searchforward ? 'nzv' : 'Nzv'", " ", "\\").unwrap();
        assert_eq!(e.then_tokens, tokenize_rhs("nzv", " ", "\\").unwrap());
        assert_eq!(e.evaluate(0, false), e.else_tokens.as_slice());
        assert!(ExprSpec::parse("v:count == 0 ? gj : j", " ", "\\").is_err());
        assert!(ExprSpec::parse("mode() == 'n' ? 'x' : 'y'", " ", "\\").is_err());
    }

    #[test]
    fn table_insert_replace_and_prefix() {
        let mut table = MappingTable::new();
        table.set_leader(vec![Key::Char(' ')]);
        let m = Mapping {
            scopes: SCOPE_NORMAL,
            lhs: vec![Key::Char(' '), Key::Char('f')],
            lhs_display: "<leader>f".into(),
            rhs: vec![RhsToken::Nop],
            expr: None,
            recursive: false,
            line: 1,
        };
        table.insert(m.clone());
        assert!(table.has_longer(SCOPE_NORMAL, &[]));
        assert!(table.exact(SCOPE_NORMAL, &m.lhs).is_some());
        // Re-inserting the same lhs+scope replaces it.
        let mut m2 = m;
        m2.line = 2;
        table.insert(m2);
        assert_eq!(table.len(), 1);
        assert_eq!(table.mappings()[0].line, 2);
    }

    #[test]
    fn action_table_and_specs() {
        assert_eq!(
            action_to_command("SaveAll").unwrap().command_id,
            "editor.saveAll"
        );
        assert!(action_to_command("Annotate").unwrap().stub);
        assert!(action_to_command("copilot.chat.show").unwrap().stub);
        assert!(action_to_command("Resume").unwrap().stub);
        assert!(!action_to_command("Stop").unwrap().stub);
        assert!(action_to_command("NoSuchAction").is_none());
        let specs = ideavim_command_specs();
        let ids: Vec<&str> = specs.iter().map(|s| s.id).collect();
        for expected in [
            "editor.saveAll",
            "finder.show",
            "buffer.close",
            "git.toggleBlame",
            "debug.resume",
            "ai.chat",
            "completion.accept",
            "window.splitBelow",
            "vim.listMappings",
        ] {
            assert!(ids.contains(&expected), "{expected} missing from specs");
        }
        // No duplicate ids.
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len());
    }
}
