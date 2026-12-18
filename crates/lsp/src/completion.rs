//! LSP completion: trigger policy, a local re-filtering session, lazy
//! `completionItem/resolve`, and the snippet parser (issue #38).
//!
//! The flow mirrors how fast editors behave, derived from the LSP
//! specification (not from any existing editor's code):
//!
//! 1. **Trigger.** Typing a server-declared trigger character
//!    ([`TriggerPolicy::trigger_for_character`]) or invoking completion
//!    manually sends one `textDocument/completion` request.
//! 2. **Local re-filter.** The returned items are kept in a
//!    [`CompletionSession`]. Every further keystroke re-scores them
//!    locally with the `kestrel-search` fuzzy matcher
//!    ([`CompletionSession::refilter`]) — no round trip. The budget is
//!    < 2 ms for 5,000 items (`lsp/completion_refilter_5k` in
//!    `crates/bench`), so scores come from the score-only DP and matched
//!    indices are computed only for the items actually displayed.
//! 3. **`isIncomplete`.** When the server marks its list incomplete
//!    (`CompletionList::is_incomplete`), further typing asks the server
//!    again with trigger kind 3 (`TriggerForIncompleteCompletions`);
//!    see [`CompletionSession::handle_query_change`].
//! 4. **Resolve on selection.** Items are often shipped without
//!    documentation. Accepting (or focusing) one calls
//!    `completionItem/resolve` lazily ([`CompletionSession::resolve`]),
//!    and only when the server advertised a resolve provider
//!    (`CompletionOptions::resolve_provider`).
//! 5. **Snippets.** Insert text with `InsertTextFormat::Snippet` is
//!    parsed by the total [`snippet`] parser below (tabstops,
//!    placeholders, choices, variables) and expanded to plain text plus
//!    byte-range tabstops for the shell to navigate.
//!
//! Server capabilities enter through the small
//! [`CompletionOptionsProvider`] trait: `ServerCapabilities` and
//! `NegotiatedCapabilities` implement it, so the policy is derived from
//! the negotiated `initialize` result. The language-server registry
//! (issue #41, [`crate::registry`]) owns launch configuration; trigger
//! characters and the resolve provider are only known from the server's
//! advertised capabilities after `initialize`, so they deliberately do
//! not come from registry definitions (which would mean inventing
//! per-server defaults the server never promised).
//!
//! ## Example
//!
//! ```
//! use kestrel_lsp::completion::{expand_item, CompletionSession, TriggerPolicy};
//! use lsp_types::{CompletionItem, InsertTextFormat};
//!
//! let mut session = CompletionSession::from_items(
//!     TriggerPolicy::default(),
//!     vec![
//!         CompletionItem {
//!             label: "main_function".to_string(),
//!             ..Default::default()
//!         },
//!         CompletionItem {
//!             label: "mother".to_string(),
//!             ..Default::default()
//!         },
//!     ],
//!     false,
//! );
//! let hits = session.refilter("mai", 100);
//! assert_eq!(hits[0].item.label, "main_function");
//!
//! let item = CompletionItem {
//!     label: "for".to_string(),
//!     insert_text: Some("for ${1:i} in ${2:items} {$0}".to_string()),
//!     insert_text_format: Some(InsertTextFormat::SNIPPET),
//!     ..Default::default()
//! };
//! assert_eq!(expand_item(&item).text, "for i in items {}");
//! ```

use std::str::FromStr;
use std::time::Duration;

use kestrel_search::{fuzzy_match, fuzzy_score};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionOptions, CompletionParams, CompletionResponse,
    CompletionTextEdit, CompletionTriggerKind, InsertTextFormat, PartialResultParams, Position,
    ServerCapabilities, TextDocumentIdentifier, TextDocumentPositionParams, Uri,
    WorkDoneProgressParams,
};

use crate::client::{LspClient, LspError, NegotiatedCapabilities};

/// Items returned by [`CompletionSession::refilter`] when the caller does
/// not pick a limit: a completion popup never shows more than this.
pub const DEFAULT_COMPLETION_LIMIT: usize = 100;

pub mod snippet {
    //! LSP snippet syntax: tabstops, placeholders, choices and variables.
    //!
    //! Grammar (the snippet syntax from the LSP specification):
    //!
    //! ```text
    //! snippet     := (text | tabstop | placeholder | choice | variable)*
    //! tabstop     := '$' int | '${' int '}'
    //! placeholder := '${' int ':' snippet '}'
    //! choice      := '${' int '|' text (',' text)* '|}'
    //! variable    := '$' name | '${' name ('}' | ':' snippet '}')
    //! ```
    //!
    //! * `$0` is the final tabstop; when absent, expansion appends an
    //!   implicit `$0` at the end of the inserted text.
    //! * Repeated indices are *linked*: the first placeholder/choice for
    //!   an index defines the text every later occurrence of that index
    //!   expands to.
    //! * Escapes: `\$`, `\\` and `\}` are literal `$`, `\`, `}`; inside a
    //!   choice, `\,` and `\|` are literal `,` and `|`. A backslash
    //!   before anything else is a literal backslash.
    //! * Transforms (`${1/regex/replacement/flags}` and the variable
    //!   form) are parsed and ignored: a tabstop transform expands like
    //!   the bare tabstop, a variable transform like the bare variable.
    //!   Applying regex replacements needs the live buffer state, which
    //!   a pure expansion does not have.
    //! * The parser is total: malformed input never panics. An
    //!   unterminated or invalid construct degrades to literal text
    //!   (starting with the `$`), and nesting is capped at
    //!   [`MAX_DEPTH`] so hostile input cannot overflow the stack.
    //!   This module is fuzzed by `fuzz/fuzz_targets/snippet_parse.rs`.
    //! * Total work is linear in the input length: a failed descent
    //!   restores the cursor and re-parses, which nested unclosed
    //!   placeholders would otherwise do multiplicatively (issue
    //!   #241). Every cursor step is charged against a budget
    //!   proportional to the input length; past it, `$` constructs
    //!   degrade to literal text instead of descending again.
    //!
    //! ```
    //! use kestrel_lsp::completion::snippet::expand_snippet;
    //!
    //! let expanded = expand_snippet("fn ${1:name}(${2}) -> $3 { $0 }");
    //! assert_eq!(expanded.text, "fn name() ->  {  }");
    //! let order: Vec<u32> = expanded.tabstops.iter().map(|t| t.index).collect();
    //! assert_eq!(order, vec![1, 2, 3, 0]);
    //! ```

    use std::collections::HashMap;

    /// Maximum placeholder/variable nesting the parser will descend
    /// into. Deeper constructs are treated as literal text.
    pub const MAX_DEPTH: usize = 64;

    /// Parser work budget per input character, plus a fixed slack so
    /// short snippets parse exactly as written. A well-formed parse
    /// charges O(1) steps per character; the budget only binds on
    /// inputs whose failed descents would otherwise re-parse the
    /// tail per nesting level.
    const WORK_PER_CHAR: usize = 8;
    const WORK_SLACK: usize = 1024;

    /// One node of a parsed snippet.
    #[derive(Debug, Clone, PartialEq)]
    pub enum SnippetNode {
        /// Literal text (escapes already resolved).
        Text(String),
        /// `$n` or `${n}` with no default.
        TabStop(u32),
        /// `${n:default}` — `children` is the default content, which may
        /// itself contain tabstops.
        Placeholder {
            /// Tabstop index.
            index: u32,
            /// Default content.
            children: Vec<SnippetNode>,
        },
        /// `${n|a,b,c}` — `choices` holds every option as literal text.
        Choice {
            /// Tabstop index.
            index: u32,
            /// The choices, in order. Expansion inserts the first.
            choices: Vec<String>,
        },
        /// `$NAME`, `${NAME}` or `${NAME:default}`.
        Variable {
            /// Variable name (`[A-Za-z_][A-Za-z0-9_]*`).
            name: String,
            /// Default content, expanded when the variable is unset.
            default: Option<Vec<SnippetNode>>,
        },
    }

    /// A parsed snippet: the root node list.
    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct Snippet {
        /// Root nodes.
        pub nodes: Vec<SnippetNode>,
    }

    impl Snippet {
        /// Parses `input`. Total: any input yields a snippet (invalid
        /// constructs become literal text); see the module docs.
        pub fn parse(input: &str) -> Snippet {
            let chars: Vec<char> = input.chars().collect();
            let budget = chars
                .len()
                .saturating_mul(WORK_PER_CHAR)
                .saturating_add(WORK_SLACK);
            let mut parser = Parser {
                chars,
                pos: 0,
                steps: 0,
                budget,
            };
            let (nodes, _) = parser.parse_nodes(0, false);
            Snippet { nodes }
        }

        /// Expands the snippet, resolving variables through `vars`
        /// (`None` means unset: the variable's default is used, or the
        /// empty string when it has none). See [`ExpandedSnippet`].
        pub fn expand(&self, vars: &dyn Fn(&str) -> Option<String>) -> ExpandedSnippet {
            let mut expander = Expander {
                vars,
                text: String::new(),
                tabstops: Vec::new(),
                definitions: HashMap::new(),
            };
            expander.expand_nodes(&self.nodes);
            if !expander.tabstops.iter().any(|t| t.index == 0) {
                let end = expander.text.len();
                expander.tabstops.push(TabStop {
                    index: 0,
                    start: end,
                    end,
                    choices: None,
                });
            }
            // Tab order: 1, 2, …, n, then the final tabstop 0.
            expander
                .tabstops
                .sort_by_key(|t| (t.index == 0, t.index, t.start));
            ExpandedSnippet {
                text: expander.text,
                tabstops: expander.tabstops,
            }
        }
    }

    /// Parses and expands `input` with no variables defined.
    pub fn expand_snippet(input: &str) -> ExpandedSnippet {
        Snippet::parse(input).expand(&|_| None)
    }

    /// The result of expanding a snippet: plain text to insert plus the
    /// caret stops inside it.
    #[derive(Debug, Clone, PartialEq)]
    pub struct ExpandedSnippet {
        /// The text to insert (all snippet syntax resolved).
        pub text: String,
        /// Tabstops in tab order (1, 2, …, then 0). Linked (repeated)
        /// indices appear once per occurrence, all within `text`.
        pub tabstops: Vec<TabStop>,
    }

    /// One caret stop: the byte range in [`ExpandedSnippet::text`] the
    /// stop covers (empty for a bare tabstop with no default).
    #[derive(Debug, Clone, PartialEq)]
    pub struct TabStop {
        /// Tabstop index; 0 is the final cursor position.
        pub index: u32,
        /// Byte offset where the stop's text starts.
        pub start: usize,
        /// Byte offset one past the stop's text.
        pub end: usize,
        /// For a choice placeholder, every option the user can pick.
        pub choices: Option<Vec<String>>,
    }

    struct Parser {
        chars: Vec<char>,
        pos: usize,
        /// Cursor steps charged so far against `budget`.
        steps: usize,
        budget: usize,
    }

    impl Parser {
        fn charge(&mut self) {
            self.steps = self.steps.saturating_add(1);
        }

        fn exhausted(&self) -> bool {
            self.steps > self.budget
        }

        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }

        fn peek_at(&self, offset: usize) -> Option<char> {
            self.chars.get(self.pos + offset).copied()
        }

        fn bump(&mut self) -> Option<char> {
            self.charge();
            let c = self.peek();
            if c.is_some() {
                self.pos += 1;
            }
            c
        }

        /// Parses nodes until EOF (or, when `stop_at_close`, the first
        /// unescaped `}` at this level, which is consumed). Returns the
        /// nodes and whether the closing brace was found.
        fn parse_nodes(&mut self, depth: usize, stop_at_close: bool) -> (Vec<SnippetNode>, bool) {
            let mut nodes = Vec::new();
            let mut text = String::new();
            while let Some(c) = self.peek() {
                self.charge();
                if stop_at_close && c == '}' {
                    self.bump();
                    flush_text(&mut nodes, &mut text);
                    return (nodes, true);
                }
                match c {
                    '\\' => match self.peek_at(1) {
                        Some(escaped @ ('$' | '\\' | '}')) => {
                            text.push(escaped);
                            self.pos += 2;
                        }
                        _ => {
                            text.push('\\');
                            self.bump();
                        }
                    },
                    '$' => match self.parse_dollar(depth) {
                        Some(node) => {
                            flush_text(&mut nodes, &mut text);
                            nodes.push(node);
                        }
                        None => {
                            text.push('$');
                            self.bump();
                        }
                    },
                    _ => {
                        text.push(c);
                        self.bump();
                    }
                }
            }
            flush_text(&mut nodes, &mut text);
            (nodes, false)
        }

        /// Parses one `$…` construct starting at the current `$`.
        /// Returns `None` when the `$` is literal text (the caller then
        /// consumes just the `$` and continues) — the parser never
        /// fails outright.
        fn parse_dollar(&mut self, depth: usize) -> Option<SnippetNode> {
            // Past the budget the `$` is literal text and no new
            // descent (or re-descent after a restore) starts, which
            // bounds the unwind of any in-flight descents to a scan
            // per open frame: O(MAX_DEPTH * input).
            if self.exhausted() {
                return None;
            }
            self.charge();
            let after = self.peek_at(1)?;
            if after.is_ascii_digit() {
                // Bare tabstop `$12`. Consume the `$` and the digits.
                self.pos += 1;
                let index = self.parse_index()?;
                return Some(SnippetNode::TabStop(index));
            }
            if after != '{' && !is_var_start(after) {
                return None;
            }
            // Braced forms. Work on a scratch copy of the position so a
            // malformed construct can bail out as a literal `$`.
            let saved = self.pos;
            self.pos += 1; // consume '$'
            if after == '{' {
                self.bump(); // consume '{'
                match self.peek() {
                    Some(c) if c.is_ascii_digit() => {
                        let index = match self.parse_index() {
                            Some(i) => i,
                            None => {
                                self.pos = saved;
                                return None;
                            }
                        };
                        match self.peek() {
                            Some('}') => {
                                self.bump();
                                return Some(SnippetNode::TabStop(index));
                            }
                            Some(':') if depth < MAX_DEPTH => {
                                self.bump();
                                let (children, closed) = self.parse_nodes(depth + 1, true);
                                if closed {
                                    return Some(SnippetNode::Placeholder { index, children });
                                }
                            }
                            Some('|') => {
                                self.bump();
                                if let Some(choices) = self.parse_choice() {
                                    return Some(SnippetNode::Choice { index, choices });
                                }
                            }
                            // Transform (consumed through its closing
                            // brace): expand like a bare tabstop.
                            Some('/') if self.skip_transform() => {
                                return Some(SnippetNode::TabStop(index));
                            }
                            _ => {}
                        }
                    }
                    Some(c) if is_var_start(c) => {
                        let name = self.parse_name()?;
                        match self.peek() {
                            Some('}') => {
                                self.bump();
                                return Some(SnippetNode::Variable {
                                    name,
                                    default: None,
                                });
                            }
                            Some(':') if depth < MAX_DEPTH => {
                                self.bump();
                                let (children, closed) = self.parse_nodes(depth + 1, true);
                                if closed {
                                    return Some(SnippetNode::Variable {
                                        name,
                                        default: Some(children),
                                    });
                                }
                            }
                            Some('/') if self.skip_transform() => {
                                return Some(SnippetNode::Variable {
                                    name,
                                    default: None,
                                });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                self.pos = saved;
                return None;
            }
            // Bare variable `$NAME`.
            let name = self.parse_name()?;
            Some(SnippetNode::Variable {
                name,
                default: None,
            })
        }

        /// Parses a decimal tabstop index at the cursor. `None` on
        /// overflow (indices are `u32`; a hostile `99999999999` degrades
        /// to literal text rather than wrapping).
        fn parse_index(&mut self) -> Option<u32> {
            let mut value: u32 = 0;
            let mut any = false;
            while let Some(c) = self.peek() {
                let Some(digit) = c.to_digit(10) else {
                    break;
                };
                value = value.checked_mul(10)?.checked_add(digit)?;
                any = true;
                self.bump();
            }
            any.then_some(value)
        }

        /// Parses a variable name at the cursor.
        fn parse_name(&mut self) -> Option<String> {
            if !self.peek().is_some_and(is_var_start) {
                return None;
            }
            let mut name = String::new();
            while let Some(c) = self.peek() {
                if !c.is_ascii_alphanumeric() && c != '_' {
                    break;
                }
                name.push(c);
                self.bump();
            }
            Some(name)
        }

        /// Parses choice alternatives after `${n|`, up to and including
        /// the closing `|}`. Returns `None` when unterminated.
        fn parse_choice(&mut self) -> Option<Vec<String>> {
            let mut choices = Vec::new();
            let mut current = String::new();
            loop {
                match self.bump()? {
                    '\\' => match self.peek() {
                        Some(escaped @ (',' | '|' | '\\' | '}' | '$')) => {
                            current.push(escaped);
                            self.bump();
                        }
                        _ => current.push('\\'),
                    },
                    ',' => choices.push(std::mem::take(&mut current)),
                    '|' => {
                        if self.peek() == Some('}') {
                            self.bump();
                            choices.push(current);
                            return Some(choices);
                        }
                        return None;
                    }
                    '}' => return None,
                    c => current.push(c),
                }
            }
        }

        /// Consumes a `/regex/replacement/flags` transform (cursor is at
        /// the leading `/`) through its closing `}`. Returns whether
        /// the closing brace was found.
        fn skip_transform(&mut self) -> bool {
            let mut escaped = false;
            while let Some(c) = self.bump() {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '}' {
                    return true;
                }
            }
            false
        }
    }

    fn flush_text(nodes: &mut Vec<SnippetNode>, text: &mut String) {
        if !text.is_empty() {
            nodes.push(SnippetNode::Text(std::mem::take(text)));
        }
    }

    fn is_var_start(c: char) -> bool {
        c.is_ascii_alphabetic() || c == '_'
    }

    struct Expander<'a> {
        vars: &'a dyn Fn(&str) -> Option<String>,
        text: String,
        tabstops: Vec<TabStop>,
        /// First defining text per index, for linked occurrences.
        definitions: HashMap<u32, String>,
    }

    impl Expander<'_> {
        fn expand_nodes(&mut self, nodes: &[SnippetNode]) {
            for node in nodes {
                match node {
                    SnippetNode::Text(text) => self.text.push_str(text),
                    SnippetNode::TabStop(index) => self.expand_tabstop(*index),
                    SnippetNode::Placeholder { index, children } => {
                        self.expand_placeholder(*index, children, None);
                    }
                    SnippetNode::Choice { index, choices } => {
                        let first = choices.first().cloned().unwrap_or_default();
                        self.expand_placeholder_text(*index, &first, Some(choices.clone()));
                    }
                    SnippetNode::Variable { name, default } => match (self.vars)(name) {
                        Some(value) => self.text.push_str(&value),
                        None => {
                            if let Some(children) = default {
                                self.expand_nodes(children);
                            }
                        }
                    },
                }
            }
        }

        fn expand_tabstop(&mut self, index: u32) {
            if let Some(definition) = self.definitions.get(&index) {
                let definition = definition.clone();
                let start = self.text.len();
                self.text.push_str(&definition);
                self.tabstops.push(TabStop {
                    index,
                    start,
                    end: self.text.len(),
                    choices: None,
                });
            } else {
                let at = self.text.len();
                self.tabstops.push(TabStop {
                    index,
                    start: at,
                    end: at,
                    choices: None,
                });
            }
        }

        fn expand_placeholder(
            &mut self,
            index: u32,
            children: &[SnippetNode],
            choices: Option<&Vec<String>>,
        ) {
            if index != 0 {
                if let Some(definition) = self.definitions.get(&index).cloned() {
                    let start = self.text.len();
                    self.text.push_str(&definition);
                    self.tabstops.push(TabStop {
                        index,
                        start,
                        end: self.text.len(),
                        choices: choices.cloned(),
                    });
                    return;
                }
            }
            let start = self.text.len();
            self.expand_nodes(children);
            let end = self.text.len();
            if index != 0 {
                // The first definition wins; nested same-index
                // placeholders may have installed one already.
                self.definitions
                    .entry(index)
                    .or_insert_with(|| self.text[start..end].to_string());
            }
            self.tabstops.push(TabStop {
                index,
                start,
                end,
                choices: choices.cloned(),
            });
        }

        fn expand_placeholder_text(
            &mut self,
            index: u32,
            text: &str,
            choices: Option<Vec<String>>,
        ) {
            if index != 0 {
                if let Some(definition) = self.definitions.get(&index).cloned() {
                    let start = self.text.len();
                    self.text.push_str(&definition);
                    self.tabstops.push(TabStop {
                        index,
                        start,
                        end: self.text.len(),
                        choices,
                    });
                    return;
                }
                self.definitions.insert(index, text.to_string());
            }
            let start = self.text.len();
            self.text.push_str(text);
            self.tabstops.push(TabStop {
                index,
                start,
                end: self.text.len(),
                choices,
            });
        }
    }
}

pub use snippet::{expand_snippet, ExpandedSnippet, Snippet, SnippetNode, TabStop};

/// Why a `textDocument/completion` request is being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTrigger {
    /// Manual invocation (Cmd-Space / Ctrl-Space): kind `Invoked`.
    Manual,
    /// A server-declared trigger character was typed: kind
    /// `TriggerCharacter` with the character attached.
    TriggerCharacter(String),
    /// Further typing against an `isIncomplete` list: kind
    /// `TriggerForIncompleteCompletions`.
    IncompleteRefresh,
}

impl CompletionTrigger {
    /// The LSP trigger kind for this trigger.
    pub fn kind(&self) -> CompletionTriggerKind {
        match self {
            CompletionTrigger::Manual => CompletionTriggerKind::INVOKED,
            CompletionTrigger::TriggerCharacter(_) => CompletionTriggerKind::TRIGGER_CHARACTER,
            CompletionTrigger::IncompleteRefresh => {
                CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS
            }
        }
    }

    /// The trigger character, when one triggered the request.
    pub fn trigger_character(&self) -> Option<&str> {
        match self {
            CompletionTrigger::Manual | CompletionTrigger::IncompleteRefresh => None,
            CompletionTrigger::TriggerCharacter(c) => Some(c),
        }
    }

    /// The `context` object sent with the request.
    pub fn to_context(&self) -> CompletionContext {
        CompletionContext {
            trigger_kind: self.kind(),
            trigger_character: self.trigger_character().map(str::to_string),
        }
    }
}

/// Which characters trigger completion automatically, and whether the
/// server can resolve items lazily — transcribed from the server's
/// `CompletionOptions` at `initialize` time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerPolicy {
    trigger_characters: Vec<String>,
    resolve_provider: bool,
}

impl TriggerPolicy {
    /// Builds a policy from explicit parts.
    pub fn new(trigger_characters: Vec<String>, resolve_provider: bool) -> Self {
        Self {
            trigger_characters,
            resolve_provider,
        }
    }

    /// Builds a policy from a server's completion options.
    pub fn from_options(options: &CompletionOptions) -> Self {
        Self {
            trigger_characters: options.trigger_characters.clone().unwrap_or_default(),
            resolve_provider: options.resolve_provider.unwrap_or(false),
        }
    }

    /// Builds a policy from server capabilities; `None` when the server
    /// did not advertise completion at all.
    pub fn from_capabilities(capabilities: &ServerCapabilities) -> Option<Self> {
        capabilities
            .completion_provider
            .as_ref()
            .map(TriggerPolicy::from_options)
    }

    /// Builds a policy through any [`CompletionOptionsProvider`] (the
    /// seam for the issue #41 registry); `None` when the provider has
    /// no completion options.
    pub fn from_provider(provider: &dyn CompletionOptionsProvider) -> Option<Self> {
        provider
            .completion_options()
            .as_ref()
            .map(TriggerPolicy::from_options)
    }

    /// The declared trigger characters.
    pub fn trigger_characters(&self) -> &[String] {
        &self.trigger_characters
    }

    /// Whether the server supports `completionItem/resolve`.
    pub fn resolve_provider(&self) -> bool {
        self.resolve_provider
    }

    /// Whether typing `typed` should auto-trigger completion: exactly
    /// the server-declared trigger characters (identifier characters
    /// are the editor's business — it triggers on typing those itself
    /// and never needs to ask).
    pub fn is_trigger_character(&self, typed: &str) -> bool {
        !typed.is_empty() && self.trigger_characters.iter().any(|c| c == typed)
    }

    /// The auto-trigger for a just-typed string, if it is one of the
    /// declared trigger characters.
    pub fn trigger_for_character(&self, typed: &str) -> Option<CompletionTrigger> {
        self.is_trigger_character(typed)
            .then(|| CompletionTrigger::TriggerCharacter(typed.to_string()))
    }
}

/// Anything that can state a server's completion options: the negotiated
/// capabilities today, a registry entry (issue #41) tomorrow.
pub trait CompletionOptionsProvider {
    /// The server's completion options, if it advertises completion.
    fn completion_options(&self) -> Option<CompletionOptions>;
}

impl CompletionOptionsProvider for ServerCapabilities {
    fn completion_options(&self) -> Option<CompletionOptions> {
        self.completion_provider.clone()
    }
}

impl CompletionOptionsProvider for NegotiatedCapabilities {
    fn completion_options(&self) -> Option<CompletionOptions> {
        self.capabilities.completion_provider.clone()
    }
}

/// The string an item is filtered and re-ranked by: its `filter_text`
/// when present and non-empty, else its `label` (the LSP default).
pub fn filter_text(item: &CompletionItem) -> &str {
    match item.filter_text.as_deref() {
        Some(text) if !text.is_empty() => text,
        _ => &item.label,
    }
}

/// One item surviving a local re-filter, with its score and the matched
/// character indices (into [`filter_text`]) for highlighting.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionMatch<'a> {
    /// The completion item.
    pub item: &'a CompletionItem,
    /// Index of the item in the server's original order.
    pub index: usize,
    /// Fuzzy score against the filter text (`kestrel_search::fuzzy_score`,
    /// clamped to be non-negative); higher is better. `0` for every item
    /// when the query is empty.
    pub score: i32,
    /// Character indices of the query characters matched in the filter
    /// text, in order (empty for an empty query).
    pub matched_indices: Vec<u32>,
}

/// What a query change produced in [`CompletionSession::handle_query_change`].
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutcome<'a> {
    /// No session is active; nothing was sent or filtered.
    Inactive,
    /// Answered purely from the local list (the common case).
    Local(Vec<CompletionMatch<'a>>),
    /// The list was `isIncomplete`, so the server was re-asked first;
    /// these matches come from the fresh list.
    Refreshed(Vec<CompletionMatch<'a>>),
}

/// What accepting an item inserts: expanded text plus snippet tabstops
/// (empty for plain-text items). The shell applies `text` at the item's
/// edit range, then walks `tabstops`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionInsertion {
    /// Text to insert, with snippet syntax resolved.
    pub text: String,
    /// Tabstops in tab order; empty unless the item is a snippet.
    pub tabstops: Vec<TabStop>,
}

/// Expands an item for insertion: `text_edit.new_text` wins over
/// `insert_text`, which wins over `label`; the result is snippet-expanded
/// iff the item declares `InsertTextFormat::Snippet`.
///
/// ```
/// use kestrel_lsp::completion::expand_item;
/// use lsp_types::{CompletionItem, InsertTextFormat};
///
/// let item = CompletionItem {
///     label: "log".to_string(),
///     insert_text: Some("console.log($1)$0".to_string()),
///     insert_text_format: Some(InsertTextFormat::SNIPPET),
///     ..Default::default()
/// };
/// let insertion = expand_item(&item);
/// assert_eq!(insertion.text, "console.log()");
/// assert_eq!(insertion.tabstops.len(), 2);
/// ```
pub fn expand_item(item: &CompletionItem) -> CompletionInsertion {
    let raw = match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => edit.new_text.clone(),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => edit.new_text.clone(),
        None => item
            .insert_text
            .clone()
            .unwrap_or_else(|| item.label.clone()),
    };
    if item.insert_text_format == Some(InsertTextFormat::SNIPPET) {
        let expanded = expand_snippet(&raw);
        CompletionInsertion {
            text: expanded.text,
            tabstops: expanded.tabstops,
        }
    } else {
        CompletionInsertion {
            text: raw,
            tabstops: Vec::new(),
        }
    }
}

/// Builds the `textDocument/completion` parameters for one request.
pub fn completion_params(
    uri: &str,
    position: Position,
    trigger: &CompletionTrigger,
) -> Result<CompletionParams, LspError> {
    let parsed = Uri::from_str(uri).map_err(|_| LspError::InvalidUri(uri.to_string()))?;
    Ok(CompletionParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: parsed },
            position,
        },
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: None,
        },
        partial_result_params: PartialResultParams {
            partial_result_token: None,
        },
        context: Some(trigger.to_context()),
    })
}

/// Fetches completions from the server without touching any session:
/// one `textDocument/completion` request. A `null` result is a valid
/// "no completions" answer and yields `None`.
pub async fn fetch_completion(
    client: &LspClient,
    uri: &str,
    position: Position,
    trigger: &CompletionTrigger,
    timeout: Duration,
) -> Result<Option<CompletionResponse>, LspError> {
    let params = completion_params(uri, position, trigger)?;
    let value =
        serde_json::to_value(&params).map_err(|e| LspError::Serialization(e.to_string()))?;
    client
        .request_typed("textDocument/completion", value, timeout)
        .await
}

/// A live completion session: the trigger policy, the item list from the
/// last server response, and the re-filtering over it.
///
/// The session is deliberately synchronous for filtering (the frame path
/// cannot await) and async only where it talks to the server. Response
/// freshness is generation-guarded: [`begin_request`](Self::begin_request)
/// mints a generation and [`apply_response`](Self::apply_response) drops
/// anything older, so a slow earlier response cannot clobber a newer one
/// when the caller drives requests through
/// [`LspClient::send_request`](crate::LspClient::send_request) itself.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionSession {
    policy: TriggerPolicy,
    items: Vec<CompletionItem>,
    is_incomplete: bool,
    active: bool,
    generation: u64,
}

impl CompletionSession {
    /// An inactive session with the given policy.
    pub fn new(policy: TriggerPolicy) -> Self {
        Self {
            policy,
            items: Vec::new(),
            is_incomplete: false,
            active: false,
            generation: 0,
        }
    }

    /// A session pre-populated with items (the state after a successful
    /// response). Used by tests and benchmarks; live code should prefer
    /// [`request`](Self::request) / [`apply_response`](Self::apply_response).
    pub fn from_items(
        policy: TriggerPolicy,
        items: Vec<CompletionItem>,
        is_incomplete: bool,
    ) -> Self {
        Self {
            policy,
            items,
            is_incomplete,
            active: true,
            generation: 0,
        }
    }

    /// The trigger policy this session was built with.
    pub fn policy(&self) -> &TriggerPolicy {
        &self.policy
    }

    /// Whether a completion popup should be showing.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether the server marked its list incomplete (further typing
    /// should re-ask the server instead of only filtering locally).
    pub fn is_incomplete(&self) -> bool {
        self.is_incomplete
    }

    /// Number of items currently held.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether [`len`](Self::len) is zero.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The held items, in server order.
    pub fn items(&self) -> &[CompletionItem] {
        &self.items
    }

    /// Mints the generation for a new server request, invalidating any
    /// response still in flight from an earlier one.
    pub fn begin_request(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Applies a server response fetched under `generation`. Stale
    /// responses (an older generation) are dropped and report `false`.
    /// A `null` response deactivates the session.
    pub fn apply_response(
        &mut self,
        generation: u64,
        response: Option<CompletionResponse>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        match response {
            None => {
                self.items.clear();
                self.is_incomplete = false;
                self.active = false;
            }
            Some(CompletionResponse::Array(items)) => {
                self.items = items;
                self.is_incomplete = false;
                self.active = true;
            }
            Some(CompletionResponse::List(list)) => {
                self.items = list.items;
                self.is_incomplete = list.is_incomplete;
                self.active = true;
            }
        }
        true
    }

    /// Drops the session (popup dismissed or document changed under it)
    /// and invalidates any in-flight response.
    pub fn dismiss(&mut self) {
        self.items.clear();
        self.is_incomplete = false;
        self.active = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Sends one completion request with `trigger` and applies the
    /// response. On transport/RPC error the previous session state is
    /// left untouched and the error is returned.
    pub async fn request(
        &mut self,
        client: &LspClient,
        uri: &str,
        position: Position,
        trigger: CompletionTrigger,
        timeout: Duration,
    ) -> Result<(), LspError> {
        let generation = self.begin_request();
        let response = fetch_completion(client, uri, position, &trigger, timeout).await?;
        self.apply_response(generation, response);
        Ok(())
    }

    /// Re-asks the server because the held list is `isIncomplete`
    /// (trigger kind 3). A no-op returning `false` when the list is
    /// complete or the session is inactive.
    pub async fn refresh(
        &mut self,
        client: &LspClient,
        uri: &str,
        position: Position,
        timeout: Duration,
    ) -> Result<bool, LspError> {
        if !self.active || !self.is_incomplete {
            return Ok(false);
        }
        self.request(
            client,
            uri,
            position,
            CompletionTrigger::IncompleteRefresh,
            timeout,
        )
        .await?;
        Ok(true)
    }

    /// Handles a query change (the user typed more): re-filters locally,
    /// or — when the held list is `isIncomplete` — re-asks the server
    /// first and reports [`QueryOutcome::Refreshed`].
    pub async fn handle_query_change<'a>(
        &'a mut self,
        client: &LspClient,
        uri: &str,
        position: Position,
        query: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<QueryOutcome<'a>, LspError> {
        if !self.active {
            return Ok(QueryOutcome::Inactive);
        }
        if self.refresh(client, uri, position, timeout).await? {
            return Ok(QueryOutcome::Refreshed(self.refilter(query, limit)));
        }
        Ok(QueryOutcome::Local(self.refilter(query, limit)))
    }

    /// Re-filters and re-ranks the held items against `query` locally —
    /// no server round trip — returning at most `limit` matches, best
    /// first.
    ///
    /// Scoring is the `kestrel-search` fuzzy matcher over each item's
    /// [`filter_text`]: score descending, preselected items winning
    /// ties, then server order. With an empty query every item matches
    /// with score 0, so the result is server order with preselected
    /// items first. Matched character indices are computed only for
    /// the returned items, which keeps 5,000-item lists inside the
    /// 2 ms budget.
    pub fn refilter(&self, query: &str, limit: usize) -> Vec<CompletionMatch<'_>> {
        if limit == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(usize, u32)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                fuzzy_score(query, filter_text(item)).map(|score| (index, score))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                let a_pre = self.items[a.0].preselect == Some(true);
                let b_pre = self.items[b.0].preselect == Some(true);
                b_pre.cmp(&a_pre).then_with(|| a.0.cmp(&b.0))
            })
        });
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(index, score)| {
                let item = &self.items[index];
                CompletionMatch {
                    item,
                    index,
                    score: i32::try_from(score).unwrap_or(i32::MAX),
                    matched_indices: fuzzy_match(query, filter_text(item))
                        .map(|m| m.indices)
                        .unwrap_or_default(),
                }
            })
            .collect()
    }

    /// Resolves one item through `completionItem/resolve`. When the
    /// server did not advertise a resolve provider this is a no-op
    /// returning a clone of the item — no round trip is spent on a
    /// server that cannot answer. A `null` response likewise returns
    /// the item unchanged.
    pub async fn resolve(
        &self,
        client: &LspClient,
        item: &CompletionItem,
        timeout: Duration,
    ) -> Result<CompletionItem, LspError> {
        if !self.policy.resolve_provider {
            return Ok(item.clone());
        }
        let value =
            serde_json::to_value(item).map_err(|e| LspError::Serialization(e.to_string()))?;
        let result = client
            .request("completionItem/resolve", value, timeout)
            .await?;
        if result.is_null() {
            return Ok(item.clone());
        }
        serde_json::from_value(result)
            .map_err(|e| LspError::Deserialization(format!("completionItem/resolve: {e}")))
    }

    /// Resolves the item at `index` (in server order) and stores the
    /// resolved item back into the session, returning it. Errors with
    /// [`LspError::InvalidState`] when `index` is out of range.
    pub async fn resolve_index(
        &mut self,
        client: &LspClient,
        index: usize,
        timeout: Duration,
    ) -> Result<&CompletionItem, LspError> {
        let Some(item) = self.items.get(index).cloned() else {
            return Err(LspError::InvalidState(format!(
                "completion index {index} out of range ({} items held)",
                self.items.len()
            )));
        };
        let resolved = self.resolve(client, &item, timeout).await?;
        self.items[index] = resolved;
        Ok(&self.items[index])
    }
}

#[cfg(test)]
mod tests {
    use super::snippet::{expand_snippet, Snippet, TabStop};
    use super::*;
    use crate::transport::LspTransport;
    use crate::{default_client_capabilities, initialize_params, NullHandler};
    use serde_json::Value;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::io::{duplex, split, ReadHalf, WriteHalf};

    fn item(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.to_string(),
            ..Default::default()
        }
    }

    fn tabstops(expanded: &ExpandedSnippet) -> Vec<(u32, usize, usize)> {
        expanded
            .tabstops
            .iter()
            .map(|t| (t.index, t.start, t.end))
            .collect()
    }

    // -- Snippet: structure ------------------------------------------------

    #[test]
    fn snippet_plain_text_and_escapes() {
        let e = expand_snippet("hello");
        assert_eq!(e.text, "hello");
        assert_eq!(tabstops(&e), vec![(0, 5, 5)]);

        let e = expand_snippet(r"cost \$5 \\ done \}");
        assert_eq!(e.text, "cost $5 \\ done }");
        // A backslash before a non-special char stays literal.
        assert_eq!(expand_snippet(r"a\nb").text, r"a\nb");
        // A lone trailing $ is literal.
        assert_eq!(expand_snippet("a$").text, "a$");
        assert_eq!(expand_snippet("$ ").text, "$ ");
    }

    #[test]
    fn snippet_tabstops_in_tab_order() {
        let e = expand_snippet("fn ${1:name}(${2}) -> $3 { $0 }");
        assert_eq!(e.text, "fn name() ->  {  }");
        assert_eq!(
            tabstops(&e),
            vec![(1, 3, 7), (2, 8, 8), (3, 13, 13), (0, 16, 16)]
        );
        // $0 last even when it appears first in the text.
        let e = expand_snippet("$0 ${1:x}");
        assert_eq!(tabstops(&e), vec![(1, 1, 2), (0, 0, 0)]);
        // Implicit $0 appended at the end when absent.
        let e = expand_snippet("${1:x}${2:y}");
        assert_eq!(tabstops(&e), vec![(1, 0, 1), (2, 1, 2), (0, 2, 2)]);
    }

    #[test]
    fn snippet_placeholders_nest() {
        let e = expand_snippet("${1:foo ${2:bar} baz}");
        assert_eq!(e.text, "foo bar baz");
        assert_eq!(tabstops(&e), vec![(1, 0, 11), (2, 4, 7), (0, 11, 11)]);
        // Empty placeholder.
        let e = expand_snippet("a${1:}b");
        assert_eq!(tabstops(&e), vec![(1, 1, 1), (0, 2, 2)]);
        // Placeholder inside a placeholder's text, choice nested.
        let e = expand_snippet("${1:pick ${2|one,two|}}");
        assert_eq!(e.text, "pick one");
        let choice = e.tabstops.iter().find(|t| t.index == 2).unwrap();
        assert_eq!(choice_strs(choice), Some(vec!["one", "two"]));
    }

    #[test]
    fn snippet_choices_first_wins_and_escapes() {
        let e = expand_snippet("${1|one,two,three|}");
        assert_eq!(e.text, "one");
        let stop = &e.tabstops[0];
        assert_eq!(choice_strs(stop), Some(vec!["one", "two", "three"]));
        assert_eq!((stop.start, stop.end), (0, 3));

        let e = expand_snippet(r"${1|a\,b,c\|d,e\\f|}");
        assert_eq!(e.text, "a,b");
        assert_eq!(
            choice_strs(&e.tabstops[0]),
            Some(vec!["a,b", "c|d", r"e\f"])
        );
        // Empty choices are kept.
        let e = expand_snippet("${1|,x|}");
        assert_eq!(choice_strs(&e.tabstops[0]), Some(vec!["", "x"]));
        assert_eq!(e.text, "");
    }

    #[test]
    fn snippet_mirrored_tabstops_link() {
        let e = expand_snippet("${1:foo} + $1 + ${1}");
        assert_eq!(e.text, "foo + foo + foo");
        assert_eq!(
            tabstops(&e),
            vec![(1, 0, 3), (1, 6, 9), (1, 12, 15), (0, 15, 15)]
        );
        // A bare tabstop before the defining placeholder stays empty
        // offsets-wise but the placeholder still defines the text.
        let e = expand_snippet("$1=${1:x}");
        assert_eq!(e.text, "=x");
        assert_eq!(tabstops(&e), vec![(1, 0, 0), (1, 1, 2), (0, 2, 2)]);
    }

    #[test]
    fn snippet_variables_resolve_and_default() {
        let vars = |name: &str| match name {
            "TM_SELECTED_TEXT" => Some("sel".to_string()),
            _ => None,
        };
        let parsed =
            Snippet::parse("a $TM_SELECTED_TEXT b ${TM_SELECTED_TEXT} ${MISSING:def} $MISSING");
        let e = parsed.expand(&vars);
        assert_eq!(e.text, "a sel b sel def ");
        // Variable defaults may contain tabstops.
        let e = Snippet::parse("${MISSING:${1:x}}").expand(&vars);
        assert_eq!(e.text, "x");
        assert_eq!(tabstops(&e), vec![(1, 0, 1), (0, 1, 1)]);
    }

    #[test]
    fn snippet_malformed_degrades_to_literal_without_panicking() {
        for input in [
            "${",
            "${1",
            "${1:",
            "${1|a,b",
            "${1|a,b}",
            "${}",
            "${|}",
            "${x",
            "${1x}",
            "${99999999999999999999999}",
            "${1/.*/replacement/}",
            "${TM_SELECTED_TEXT/.*/",
            "$9x${",
            "}${$\\",
        ] {
            let e = expand_snippet(input);
            for stop in &e.tabstops {
                assert!(
                    stop.start <= stop.end && stop.end <= e.text.len(),
                    "{input:?}"
                );
                assert!(e.text.is_char_boundary(stop.start), "{input:?}");
                assert!(e.text.is_char_boundary(stop.end), "{input:?}");
            }
        }
        // Unterminated placeholder: the `$` is literal and the rest is
        // re-read as ordinary content.
        assert_eq!(expand_snippet("${1:abc").text, "${1:abc");
        // Transforms are consumed and ignored (tabstop expands bare).
        assert_eq!(expand_snippet("${1/.*/x/}").text, "");
        assert_eq!(
            tabstops(&expand_snippet("${1/.*/x/}")),
            vec![(1, 0, 0), (0, 0, 0)]
        );
    }

    #[test]
    fn snippet_deep_nesting_is_capped() {
        // 200 nested placeholders: the parser caps descent at MAX_DEPTH
        // and treats the rest literally instead of overflowing.
        let mut input = String::new();
        for _ in 0..200 {
            input.push_str("${1:");
        }
        input.push('x');
        for _ in 0..200 {
            input.push('}');
        }
        let e = expand_snippet(&input);
        assert!(e.text.contains('x'));
        for stop in &e.tabstops {
            assert!(stop.end <= e.text.len());
        }
        // And a shallow nesting well under the cap parses fully.
        let e = expand_snippet("${1:${2:${3:deep}}}");
        assert_eq!(e.text, "deep");
        assert_eq!(tabstops(&e)[..3], [(1, 0, 4), (2, 0, 4), (3, 0, 4)]);
    }

    #[test]
    fn snippet_nested_unclosed_placeholders_terminate_quickly() {
        // Issue #241: deeply nested unclosed placeholders made
        // `parse_dollar` restore-and-reparse multiplicatively, so a
        // few hundred bytes of server-controlled text hung the
        // parser. Parsing must stay linear-time; past the work
        // budget the constructs degrade to literal text.
        let mut input = String::new();
        for _ in 0..200 {
            input.push_str("${1:");
        }
        let start = std::time::Instant::now();
        let e = expand_snippet(&input);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "nested unclosed placeholders took {:?}",
            start.elapsed()
        );
        // Every construct is unclosed, so the expansion is the input
        // verbatim (plus nothing parsed as a tabstop).
        assert_eq!(e.text, input);
        assert_eq!(tabstops(&e), vec![(0, input.len(), input.len())]);

        // Variable defaults take the same descent path.
        let mut input = String::new();
        for _ in 0..200 {
            input.push_str("${FOO:");
        }
        let start = std::time::Instant::now();
        let e = expand_snippet(&input);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "nested unclosed variable defaults took {:?}",
            start.elapsed()
        );
        assert_eq!(e.text, input);

        // Unclosed nesting in front of a long literal tail: the
        // tail must not be rescanned per nesting level either.
        let mut input = String::new();
        for _ in 0..100 {
            input.push_str("${1:");
        }
        input.push_str(&"x".repeat(10_000));
        let start = std::time::Instant::now();
        let e = expand_snippet(&input);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "nested unclosed placeholders with a long tail took {:?}",
            start.elapsed()
        );
        assert_eq!(e.text, input);

        // Unterminated choices and transforms scan to EOF on every
        // retry; they take the same budget path.
        for fragment in ["${1|", "${1/.*/x/"] {
            let mut input = String::new();
            for _ in 0..200 {
                input.push_str(fragment);
            }
            let start = std::time::Instant::now();
            let e = expand_snippet(&input);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "repeated {fragment:?} took {:?}",
                start.elapsed()
            );
            assert_eq!(e.text, input);
        }

        // Scale: thousands of unclosed opens stay linear.
        let mut input = String::new();
        for _ in 0..5_000 {
            input.push_str("${1:");
        }
        let start = std::time::Instant::now();
        let e = expand_snippet(&input);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "5,000 nested unclosed placeholders took {:?}",
            start.elapsed()
        );
        assert_eq!(e.text, input);
    }

    #[test]
    fn snippet_unicode_ranges_are_byte_offsets() {
        let e = expand_snippet("héllo ${1:wörld} 🎉");
        assert_eq!(e.text, "héllo wörld 🎉");
        let stop = e.tabstops.iter().find(|t| t.index == 1).unwrap();
        assert_eq!(&e.text[stop.start..stop.end], "wörld");
    }

    mod proptest_invariants {
        use super::*;
        use tear_pbt::prelude::*;

        fn snippetish() -> Gen<String> {
            gens::string_of(
                gens::constant_from(vec![
                    '$', '{', '}', ':', ',', '|', '\\', '1', 'a', '_', '/', 'é',
                ]),
                0..=48,
            )
        }

        /// Expansion is total: never panics, tabstops are in-bounds
        /// char-boundary byte ranges in tab order (1..n then 0),
        /// and an implicit/explicit $0 always exists exactly once
        /// as the last stop for index 0 purposes.
        #[test]
        fn expansion_invariants() {
            property(snippetish(), |_cx, input: String| {
                let e = expand_snippet(&input);
                for stop in &e.tabstops {
                    prop_assert!(stop.start <= stop.end);
                    prop_assert!(stop.end <= e.text.len());
                    prop_assert!(e.text.is_char_boundary(stop.start));
                    prop_assert!(e.text.is_char_boundary(stop.end));
                    if let Some(choices) = &stop.choices {
                        prop_assert!(!choices.is_empty());
                    }
                }
                // Tab order: non-zero indices ascending, then 0.
                let keys: Vec<(bool, u32)> =
                    e.tabstops.iter().map(|t| (t.index == 0, t.index)).collect();
                let mut sorted = keys.clone();
                sorted.sort();
                prop_assert_eq!(keys, sorted);
                // Exactly one effective final stop when listed; the
                // parser appends one if the snippet lacks $0.
                prop_assert!(e.tabstops.iter().any(|t| t.index == 0));
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        /// Re-filter invariants: every hit fuzzy-matches the query,
        /// hits are score-descending with server-order tie-breaks,
        /// and indices are unique.
        #[test]
        fn refilter_invariants() {
            property(
                gens::tuple((gens::vec(snippetish(), 0..=12), snippetish())),
                |_cx, (labels, query): (Vec<String>, String)| {
                    let items: Vec<CompletionItem> = labels
                        .iter()
                        .map(|label| CompletionItem {
                            label: label.clone(),
                            ..Default::default()
                        })
                        .collect();
                    let session =
                        CompletionSession::from_items(TriggerPolicy::default(), items, false);
                    let hits = session.refilter(&query, 100);
                    let mut seen = std::collections::HashSet::new();
                    for hit in &hits {
                        prop_assert!(seen.insert(hit.index));
                        // The stored score is fuzzy_score's non-negative
                        // clamp of the matcher's score.
                        prop_assert_eq!(
                            Some(hit.score),
                            kestrel_search::fuzzy_score(&query, filter_text(hit.item))
                                .map(|s| i32::try_from(s).unwrap_or(i32::MAX))
                        );
                        prop_assert_eq!(
                            hit.matched_indices.len(),
                            query.chars().count().min(
                                // Empty query yields no indices; otherwise one
                                // index per query char.
                                if query.is_empty() {
                                    0
                                } else {
                                    query.chars().count()
                                }
                            )
                        );
                    }
                    for pair in hits.windows(2) {
                        let (a, b) = (&pair[0], &pair[1]);
                        prop_assert!(
                            a.score > b.score || (a.score == b.score && a.index < b.index),
                            "order violated: {:?} before {:?}",
                            (a.score, a.index),
                            (b.score, b.index)
                        );
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }

    // -- Trigger policy ------------------------------------------------------

    #[test]
    fn trigger_policy_from_options_and_characters() {
        let options = CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(vec![".".to_string(), "::".to_string(), "#".to_string()]),
            ..Default::default()
        };
        let policy = TriggerPolicy::from_options(&options);
        assert!(policy.resolve_provider());
        assert!(policy.is_trigger_character("."));
        assert!(policy.is_trigger_character("::"));
        assert!(!policy.is_trigger_character("a"));
        assert!(!policy.is_trigger_character(""));
        assert_eq!(
            policy.trigger_for_character("."),
            Some(CompletionTrigger::TriggerCharacter(".".to_string()))
        );
        assert_eq!(policy.trigger_for_character("x"), None);

        let caps = ServerCapabilities {
            completion_provider: Some(options.clone()),
            ..Default::default()
        };
        assert_eq!(
            TriggerPolicy::from_capabilities(&caps)
                .unwrap()
                .trigger_characters(),
            [".", "::", "#"].as_slice()
        );
        assert_eq!(
            TriggerPolicy::from_capabilities(&ServerCapabilities::default()),
            None
        );
        // The provider trait (the #41 registry seam) agrees.
        assert_eq!(
            TriggerPolicy::from_provider(&caps),
            TriggerPolicy::from_capabilities(&caps)
        );
    }

    #[test]
    fn trigger_kinds_map_to_lsp_context() {
        for (trigger, kind, ch) in [
            (
                CompletionTrigger::Manual,
                CompletionTriggerKind::INVOKED,
                None,
            ),
            (
                CompletionTrigger::TriggerCharacter(".".to_string()),
                CompletionTriggerKind::TRIGGER_CHARACTER,
                Some("."),
            ),
            (
                CompletionTrigger::IncompleteRefresh,
                CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
                None,
            ),
        ] {
            assert_eq!(trigger.kind(), kind);
            assert_eq!(trigger.trigger_character(), ch);
            let ctx = trigger.to_context();
            assert_eq!(ctx.trigger_kind, kind);
            assert_eq!(ctx.trigger_character.as_deref(), ch);
        }
    }

    // -- Session: local behaviour --------------------------------------------

    #[test]
    fn refilter_ranks_by_score_then_server_order() {
        let mut session = CompletionSession::from_items(
            TriggerPolicy::default(),
            vec![
                item("mother"),
                item("main_function"),
                item("domain"),
                item("xyz"),
            ],
            false,
        );
        let hits = session.refilter("mai", 100);
        let labels: Vec<&str> = hits.iter().map(|h| h.item.label.as_str()).collect();
        assert_eq!(labels[0], "main_function");
        assert!(!labels.contains(&"xyz"));
        // Matched indices point at the query characters.
        assert_eq!(hits[0].matched_indices, vec![0, 1, 2]);
        assert_eq!(hits[0].index, 1);

        // Empty query: server order preserved, all score 0.
        let hits = session.refilter("", 100);
        assert!(hits
            .iter()
            .all(|h| h.score == 0 && h.matched_indices.is_empty()));
        let order: Vec<usize> = hits.iter().map(|h| h.index).collect();
        assert_eq!(order, vec![0, 1, 2, 3]);

        // Limit is honoured.
        assert_eq!(session.refilter("", 2).len(), 2);
        assert!(session.refilter("", 0).is_empty());
        session.dismiss();
        assert!(!session.is_active() && session.is_empty());
    }

    #[test]
    fn refilter_uses_filter_text_and_preselect() {
        let mut preselected = item("zzz_label");
        preselected.preselect = Some(true);
        let mut filtered = item("display_label");
        filtered.filter_text = Some("main".to_string());
        let session = CompletionSession::from_items(
            TriggerPolicy::default(),
            vec![item("mother"), preselected, filtered],
            false,
        );
        // filter_text drives matching: "main" hits the third item even
        // though its label does not contain the query as a subsequence
        // prefix-wise ("display_label" has no 'm','a','i','n' in order).
        let hits = session.refilter("mai", 100);
        assert_eq!(hits[0].item.label, "display_label");
        // Empty query: the preselected item floats first.
        let hits = session.refilter("", 100);
        assert_eq!(hits[0].item.label, "zzz_label");
    }

    #[test]
    fn apply_response_drops_stale_generations() {
        let mut session = CompletionSession::new(TriggerPolicy::default());
        let g1 = session.begin_request();
        let g2 = session.begin_request();
        assert!(g2 > g1);
        // The older response arrives late: dropped.
        assert!(!session.apply_response(g1, Some(CompletionResponse::Array(vec![item("old")]))));
        assert!(session.is_empty());
        // The current one applies; a List carries isIncomplete.
        assert!(session.apply_response(
            g2,
            Some(CompletionResponse::List(lsp_types::CompletionList {
                is_incomplete: true,
                items: vec![item("new")],
            }))
        ));
        assert!(session.is_active() && session.is_incomplete());
        assert_eq!(session.items()[0].label, "new");
        // Null deactivates.
        let g3 = session.begin_request();
        assert!(session.apply_response(g3, None));
        assert!(!session.is_active());
        // Dismiss invalidates whatever is in flight.
        let g4 = session.begin_request();
        session.dismiss();
        assert!(!session.apply_response(g4, Some(CompletionResponse::Array(vec![item("x")]))));
    }

    #[test]
    fn expand_item_precedence_and_formats() {
        // label fallback, plain.
        let plain = item("hello");
        let ins = expand_item(&plain);
        assert_eq!(ins.text, "hello");
        assert!(ins.tabstops.is_empty());
        // insert_text wins over label.
        let mut edited = item("hello");
        edited.insert_text = Some("hi".to_string());
        assert_eq!(expand_item(&edited).text, "hi");
        // text_edit wins over insert_text; snippet format applies.
        edited.insert_text_format = Some(InsertTextFormat::SNIPPET);
        edited.text_edit = Some(
            lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
                new_text: "fn ${1:f}()$0".to_string(),
            }
            .into(),
        );
        let ins = expand_item(&edited);
        assert_eq!(ins.text, "fn f()");
        assert_eq!(tabstops_from(&ins.tabstops), vec![(1, 3, 4), (0, 6, 6)]);
        // InsertReplaceEdit form.
        let mut replaced_item = item("hello");
        replaced_item.text_edit = Some(
            lsp_types::InsertReplaceEdit {
                new_text: "replaced".to_string(),
                insert: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 2,
                    },
                },
                replace: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 5,
                    },
                },
            }
            .into(),
        );
        assert_eq!(expand_item(&replaced_item).text, "replaced");
    }

    fn choice_strs(stop: &TabStop) -> Option<Vec<&str>> {
        stop.choices
            .as_ref()
            .map(|choices| choices.iter().map(String::as_str).collect())
    }

    fn tabstops_from(stops: &[TabStop]) -> Vec<(u32, usize, usize)> {
        stops.iter().map(|t| (t.index, t.start, t.end)).collect()
    }

    // -- Fake-server behaviour tests ------------------------------------------

    type ServerTransport =
        LspTransport<ReadHalf<tokio::io::DuplexStream>, WriteHalf<tokio::io::DuplexStream>>;

    fn pair() -> (LspClient, ServerTransport) {
        let (client_side, server_side) = duplex(64 * 1024);
        let (cr, cw) = split(client_side);
        let (sr, sw) = split(server_side);
        let client = LspClient::new(cr, cw, Arc::new(NullHandler));
        (client, LspTransport::new(sr, sw))
    }

    async fn next(server: &mut ServerTransport) -> Value {
        tokio::time::timeout(Duration::from_secs(5), server.recv())
            .await
            .expect("timed out waiting for client message")
            .unwrap()
            .expect("client closed stream")
    }

    async fn server_initialize(server: &mut ServerTransport, capabilities: Value) {
        let req = next(server).await;
        assert_eq!(req["method"], "initialize", "server got: {req}");
        server
            .send(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "capabilities": capabilities },
            }))
            .await
            .unwrap();
        let initialized = next(server).await;
        assert_eq!(initialized["method"], "initialized");
    }

    async fn initialized_client(
        capabilities: Value,
    ) -> (LspClient, tokio::task::JoinHandle<ServerTransport>) {
        let (client, mut server) = pair();
        let task = tokio::spawn(async move {
            server_initialize(&mut server, capabilities).await;
            server
        });
        client
            .initialize(
                initialize_params(None, default_client_capabilities()),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        (client, task)
    }

    fn completion_caps(resolve: bool) -> Value {
        serde_json::json!({
            "positionEncoding": "utf-16",
            "textDocumentSync": 2,
            "completionProvider": {
                "resolveProvider": resolve,
                "triggerCharacters": [".", ":"],
            },
        })
    }

    fn pos(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    #[tokio::test]
    async fn manual_trigger_then_local_refilter_without_round_trips() {
        let (client, server_task) = initialized_client(completion_caps(true)).await;
        let mut server = server_task.await.unwrap();
        let seen = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let seen2 = seen.clone();
        let server_task = tokio::spawn(async move {
            let req = next(&mut server).await;
            seen2.lock().unwrap().push(req.clone());
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": [
                        { "label": "mother" },
                        { "label": "main_function" },
                        { "label": "domain" },
                    ],
                }))
                .await
                .unwrap();
            server
        });

        let negotiated = client.negotiated().await.unwrap();
        let policy = TriggerPolicy::from_provider(&negotiated).unwrap();
        assert!(policy.is_trigger_character("."));
        assert!(policy.resolve_provider());

        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/main.rs",
                pos(0, 0),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(session.is_active());
        assert!(!session.is_incomplete());
        assert_eq!(session.len(), 3);

        // The request carried the manual-trigger context.
        let (count, method, trigger_kind, has_char, uri) = {
            let reqs = seen.lock().unwrap();
            (
                reqs.len(),
                reqs[0]["method"].clone(),
                reqs[0]["params"]["context"]["triggerKind"].clone(),
                reqs[0]["params"]["context"]
                    .get("triggerCharacter")
                    .is_some(),
                reqs[0]["params"]["textDocument"]["uri"].clone(),
            )
        };
        assert_eq!(count, 1);
        assert_eq!(method, "textDocument/completion");
        assert_eq!(trigger_kind, 1);
        assert!(!has_char);
        assert_eq!(uri, "file:///ws/main.rs");

        // Typing more only re-filters locally… and a complete list
        // means handle_query_change never re-asks either.
        for query in ["ma", "mai", "main"] {
            match session
                .handle_query_change(
                    &client,
                    "file:///ws/main.rs",
                    pos(0, 0),
                    query,
                    100,
                    Duration::from_secs(5),
                )
                .await
                .unwrap()
            {
                QueryOutcome::Local(hits) => {
                    assert_eq!(hits[0].item.label, "main_function", "query {query}");
                }
                other => panic!("query {query}: expected Local, got {other:?}"),
            }
        }
        // Wait (bounded) for the one request to be recorded, then assert
        // that local typing did not issue another round-trip.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "completion request was never recorded"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "local typing must not round-trip"
        );
        let _ = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn trigger_character_request_carries_kind_2() {
        let (client, server_task) = initialized_client(completion_caps(false)).await;
        let mut server = server_task.await.unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Value>();
        tokio::spawn(async move {
            let req = next(&mut server).await;
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "isIncomplete": false, "items": [{ "label": "field" }] },
                }))
                .await
                .unwrap();
            let _ = done_tx.send(req);
        });

        let policy = TriggerPolicy::from_provider(&client.negotiated().await.unwrap()).unwrap();
        let trigger = policy.trigger_for_character(".").unwrap();
        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(3, 7),
                trigger,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(session.items()[0].label, "field");
        let req = tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req["params"]["context"]["triggerKind"], 2);
        assert_eq!(req["params"]["context"]["triggerCharacter"], ".");
        assert_eq!(
            req["params"]["position"],
            serde_json::json!({"line": 3, "character": 7})
        );
    }

    #[tokio::test]
    async fn incomplete_list_reasks_with_kind_3_on_next_keystroke() {
        let (client, server_task) = initialized_client(completion_caps(true)).await;
        let mut server = server_task.await.unwrap();
        let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let requests2 = requests.clone();
        let server_task = tokio::spawn(async move {
            // First answer: incomplete list.
            let first = next(&mut server).await;
            requests2
                .lock()
                .unwrap()
                .push(first["params"]["context"].clone());
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": first["id"],
                    "result": {
                        "isIncomplete": true,
                        "items": [{ "label": "alpha" }, { "label": "alpine" }],
                    },
                }))
                .await
                .unwrap();
            // Refresh answer: complete list.
            let second = next(&mut server).await;
            requests2
                .lock()
                .unwrap()
                .push(second["params"]["context"].clone());
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": second["id"],
                    "result": {
                        "isIncomplete": false,
                        "items": [{ "label": "alpine" }, { "label": "alpha" }, { "label": "alps" }],
                    },
                }))
                .await
                .unwrap();
            server
        });

        let policy = TriggerPolicy::from_provider(&client.negotiated().await.unwrap()).unwrap();
        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(0, 3),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(session.is_incomplete());

        match session
            .handle_query_change(
                &client,
                "file:///ws/a.rs",
                pos(0, 4),
                "alp",
                100,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        {
            QueryOutcome::Refreshed(hits) => {
                assert_eq!(hits.len(), 3);
            }
            other => panic!("expected Refreshed, got {other:?}"),
        }
        assert!(!session.is_incomplete());
        let (count, refresh_kind) = {
            let contexts = requests.lock().unwrap();
            (contexts.len(), contexts[1]["triggerKind"].clone())
        };
        assert_eq!(count, 2);
        assert_eq!(refresh_kind, 3);

        // The refreshed list is complete: further typing stays local.
        match session
            .handle_query_change(
                &client,
                "file:///ws/a.rs",
                pos(0, 5),
                "alpi",
                100,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        {
            QueryOutcome::Local(hits) => assert_eq!(hits[0].item.label, "alpine"),
            other => panic!("expected Local, got {other:?}"),
        }
        // Wait (bounded) for both requests to be recorded, then assert
        // that further local typing issued no extra round-trip.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if requests.lock().unwrap().len() >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "refresh completion request was never recorded"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(requests.lock().unwrap().len(), 2);
        let _ = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_on_selection_fetches_documentation() {
        let (client, server_task) = initialized_client(completion_caps(true)).await;
        let mut server = server_task.await.unwrap();
        let server_task = tokio::spawn(async move {
            let init = next(&mut server).await;
            assert_eq!(init["method"], "textDocument/completion");
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": init["id"],
                    "result": [{ "label": "println", "data": { "index": 0 } }],
                }))
                .await
                .unwrap();
            let resolve_req = next(&mut server).await;
            assert_eq!(resolve_req["method"], "completionItem/resolve");
            assert_eq!(resolve_req["params"]["label"], "println");
            assert_eq!(
                resolve_req["params"]["data"],
                serde_json::json!({"index": 0})
            );
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": resolve_req["id"],
                    "result": {
                        "label": "println",
                        "documentation": { "kind": "markdown", "value": "Prints to stdout." },
                    },
                }))
                .await
                .unwrap();
            server
        });

        let policy = TriggerPolicy::from_provider(&client.negotiated().await.unwrap()).unwrap();
        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(0, 0),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(session.items()[0].documentation.is_none());

        let resolved = session
            .resolve_index(&client, 0, Duration::from_secs(5))
            .await
            .unwrap()
            .clone();
        match &resolved.documentation {
            Some(lsp_types::Documentation::MarkupContent(content)) => {
                assert_eq!(content.value, "Prints to stdout.");
            }
            other => panic!("expected resolved documentation, got {other:?}"),
        }
        // Stored back into the session.
        assert!(session.items()[0].documentation.is_some());
        // Out-of-range is a clean error, not a panic.
        assert!(matches!(
            session
                .resolve_index(&client, 9, Duration::from_secs(1))
                .await,
            Err(LspError::InvalidState(_))
        ));
        let _ = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_is_skipped_without_resolve_provider() {
        let (client, server_task) = initialized_client(completion_caps(false)).await;
        let mut server = server_task.await.unwrap();
        let saw_resolve = Arc::new(StdMutex::new(false));
        let saw_resolve2 = saw_resolve.clone();
        let server_task = tokio::spawn(async move {
            let req = next(&mut server).await;
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": [{ "label": "thing" }],
                }))
                .await
                .unwrap();
            // Anything else arriving here would be the unwanted resolve.
            if let Ok(Ok(Some(msg))) =
                tokio::time::timeout(Duration::from_millis(300), server.recv()).await
            {
                if msg["method"] == "completionItem/resolve" {
                    *saw_resolve2.lock().unwrap() = true;
                }
            }
            server
        });

        let policy = TriggerPolicy::from_provider(&client.negotiated().await.unwrap()).unwrap();
        assert!(!policy.resolve_provider());
        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(0, 0),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let resolved = session
            .resolve_index(&client, 0, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(resolved.label, "thing");
        let _ = server_task.await.unwrap();
        assert!(
            !*saw_resolve.lock().unwrap(),
            "must not call resolve without a provider"
        );
    }

    #[tokio::test]
    async fn null_and_error_responses() {
        let (client, server_task) = initialized_client(completion_caps(true)).await;
        let mut server = server_task.await.unwrap();
        let server_task = tokio::spawn(async move {
            let first = next(&mut server).await;
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0", "id": first["id"], "result": null,
                }))
                .await
                .unwrap();
            let second = next(&mut server).await;
            server
                .send(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": second["id"],
                    "error": { "code": -32603, "message": "no completions today" },
                }))
                .await
                .unwrap();
            server
        });

        let policy = TriggerPolicy::from_provider(&client.negotiated().await.unwrap()).unwrap();
        let mut session = CompletionSession::new(policy);
        session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(0, 0),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(!session.is_active(), "null result deactivates the session");
        match session
            .handle_query_change(
                &client,
                "file:///ws/a.rs",
                pos(0, 1),
                "x",
                100,
                Duration::from_secs(1),
            )
            .await
            .unwrap()
        {
            QueryOutcome::Inactive => {}
            other => panic!("expected Inactive, got {other:?}"),
        }

        let err = session
            .request(
                &client,
                "file:///ws/a.rs",
                pos(0, 0),
                CompletionTrigger::Manual,
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::Rpc { code: -32603, .. }), "{err:?}");
        assert!(!session.is_active());
        let _ = server_task.await.unwrap();
    }
}
