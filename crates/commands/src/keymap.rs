//! Context-aware keymap: multi-stroke sequences, context predicates,
//! layered bindings and keystroke dispatch.
//!
//! ## Model
//!
//! A [`Binding`] maps a [`KeySequence`] (one keystroke such as `cmd-shift-p`,
//! or a chord such as `cmd-k cmd-s`) to a
//! [`CommandId`](crate::CommandId), optionally guarded by a [`Predicate`]
//! over the active [`Context`] names. Bindings live in a [`Layer`]:
//! defaults shipped with Kestrel, overridden by the user's keymap.
//!
//! When several bindings match a sequence in a given context the winner is
//! chosen deterministically, highest first:
//!
//! 1. **Layer** — `User` beats `Default`.
//! 2. **Specificity** — a predicate mentioning more context names beats a
//!    more general one (`editor && vim-normal` beats `editor` beats
//!    unconditional).
//! 3. **Registration order** — the most recently bound binding wins.
//!
//! ## Dispatch
//!
//! [`Dispatcher`] is the per-keystroke state machine. Feed it keystrokes
//! with [`Dispatcher::dispatch`] (or `dispatch_at` with an explicit clock);
//! it returns [`DispatchOutcome::Bound`] when a command fires,
//! [`DispatchOutcome::Pending`] while a chord is in progress, and
//! [`DispatchOutcome::Unbound`] when nothing matches. If a stroke is both
//! an exact binding and the prefix of a longer chord, the dispatcher waits
//! for the chord timeout: a following stroke completes the chord, expiry
//! (observed via [`Dispatcher::poll`]) fires the exact binding as a
//! fallback. The deadline slides forward on every stroke.
//!
//! ```
//! use kestrel_commands::{
//!     Binding, Context, Dispatcher, KeySequence, Keymap, Layer,
//! };
//!
//! let mut keymap = Keymap::new();
//! keymap.bind(
//!     Binding::new(KeySequence::parse("cmd-k cmd-s").unwrap(), "editor.openKeybindings")
//!         .in_layer(Layer::Default),
//! );
//! let ctx = Context::with("editor");
//! let mut dispatcher = Dispatcher::new(&keymap);
//! assert_eq!(
//!     dispatcher.dispatch_at(
//!         &kestrel_commands::Keystroke::parse("cmd-k").unwrap(),
//!         &ctx,
//!         std::time::Instant::now(),
//!     ),
//!     kestrel_commands::DispatchOutcome::Pending
//! );
//! ```

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::registry::{CommandId, CommandRegistry};
use crate::Keystroke;

/// Conventional name for the context that is active while a text editor
/// surface has focus.
pub const CTX_EDITOR: &str = "editor";
/// Conventional name for the context active in the file finder.
pub const CTX_FINDER: &str = "finder";
/// Conventional name for the context active in a terminal surface.
pub const CTX_TERMINAL: &str = "terminal";
/// Conventional name for the context active in Vim normal mode.
pub const CTX_VIM_NORMAL: &str = "vim-normal";
/// Conventional name for the context active in Vim insert mode.
pub const CTX_VIM_INSERT: &str = "vim-insert";
/// Conventional name for the context active in Vim characterwise
/// visual mode.
pub const CTX_VIM_VISUAL: &str = "vim-visual";
/// Conventional name for the context active in Vim linewise visual
/// mode.
pub const CTX_VIM_VISUAL_LINE: &str = "vim-visual-line";
/// Conventional name for the context active in Vim blockwise visual
/// mode.
pub const CTX_VIM_VISUAL_BLOCK: &str = "vim-visual-block";
/// Conventional name for the context active in Vim replace mode.
pub const CTX_VIM_REPLACE: &str = "vim-replace";

/// The shipped default keymap, embedded from
/// `assets/keymaps/default.json` so the bindings the tests exercise
/// are byte-for-byte the bindings that ship. Mac conventions for
/// iPad hardware keyboards; see [`Keymap::with_defaults`].
pub const DEFAULT_KEYMAP_JSON: &str = include_str!("../assets/keymaps/default.json");

/// The shipped Vim-layer keymap, embedded from
/// `assets/keymaps/vim.json`: only the mode-exit keys (`escape`,
/// `ctrl-[`) bound under the `vim-*` contexts — plain Vim keys
/// (motions, operators, counts) belong to the `kestrel-vim` engine,
/// not to keymap bindings (see [`Keymap::with_defaults_and_vim`]).
pub const VIM_KEYMAP_JSON: &str = include_str!("../assets/keymaps/vim.json");

/// How long a partially-typed chord stays pending before it expires.
/// The deadline slides forward on every stroke.
pub const DEFAULT_CHORD_TIMEOUT: Duration = Duration::from_millis(1000);

/// Maximum number of keystrokes in a sequence. Chords longer than this
/// are rejected at parse time.
pub const MAX_SEQUENCE_LEN: usize = 8;

/// Why key-sequence parsing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceParseError(pub String);

impl fmt::Display for SequenceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid key sequence: {}", self.0)
    }
}

impl std::error::Error for SequenceParseError {}

/// A non-empty sequence of keystrokes: a single shortcut (`cmd-shift-p`)
/// or a chord (`cmd-k cmd-s`). Invariants (non-empty, length bounded by
/// [`MAX_SEQUENCE_LEN`]) are enforced by the constructors.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeySequence(Vec<Keystroke>);

impl KeySequence {
    /// Parses a space-separated sequence such as `"cmd-k cmd-s"`.
    /// Runs of whitespace (including tabs) between strokes are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`SequenceParseError`] for an empty sequence, a malformed
    /// keystroke, or more than [`MAX_SEQUENCE_LEN`] strokes.
    pub fn parse(s: &str) -> Result<Self, SequenceParseError> {
        let mut strokes = Vec::new();
        for token in s.split_whitespace() {
            let stroke = Keystroke::parse(token)
                .map_err(|e| SequenceParseError(format!("{token:?}: {e}")))?;
            strokes.push(stroke);
        }
        Self::new(strokes)
    }

    /// Creates a sequence from keystrokes.
    ///
    /// # Errors
    ///
    /// Returns [`SequenceParseError`] if the sequence is empty or longer
    /// than [`MAX_SEQUENCE_LEN`].
    pub fn new(strokes: Vec<Keystroke>) -> Result<Self, SequenceParseError> {
        if strokes.is_empty() {
            return Err(SequenceParseError("sequence is empty".into()));
        }
        if strokes.len() > MAX_SEQUENCE_LEN {
            return Err(SequenceParseError(format!(
                "sequence has {} strokes, maximum is {MAX_SEQUENCE_LEN}",
                strokes.len()
            )));
        }
        Ok(Self(strokes))
    }

    /// A single-stroke sequence.
    pub fn single(stroke: Keystroke) -> Self {
        Self(vec![stroke])
    }

    /// The keystrokes in order.
    pub fn as_slice(&self) -> &[Keystroke] {
        &self.0
    }

    /// Iterates over the keystrokes in order.
    pub fn iter(&self) -> impl Iterator<Item = &Keystroke> {
        self.0.iter()
    }

    /// Number of keystrokes. Always ≥ 1 by construction.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Always `false` — sequences are non-empty by construction. Provided
    /// so callers can treat sequences like ordinary collections.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The first keystroke.
    pub fn first(&self) -> Option<&Keystroke> {
        self.0.first()
    }

    /// The last keystroke.
    pub fn last(&self) -> Option<&Keystroke> {
        self.0.last()
    }

    /// Whether `other` starts with this sequence (equal counts).
    pub fn is_prefix_of(&self, other: &KeySequence) -> bool {
        other.0.starts_with(&self.0)
    }

    /// Whether `other` starts with this sequence and is strictly longer,
    /// i.e. this sequence is a pending prefix of a longer chord.
    pub fn is_proper_prefix_of(&self, other: &KeySequence) -> bool {
        self.len() < other.len() && self.is_prefix_of(other)
    }
}

impl fmt::Display for KeySequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, stroke) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{stroke}")?;
        }
        Ok(())
    }
}

impl From<Keystroke> for KeySequence {
    fn from(stroke: Keystroke) -> Self {
        Self::single(stroke)
    }
}

/// The set of context names active at dispatch time, e.g. `editor` and
/// `vim-normal` together while Vim normal mode is on in an editor.
///
/// Contexts are plain strings: core, Vim mode and the shell all contribute
/// names, and predicates ([`Predicate`]) test membership. Names are
/// case-sensitive; see the `CTX_*` constants for the conventional ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    active: HashSet<String>,
}

impl Context {
    /// An empty context (no names active).
    pub fn new() -> Self {
        Self::default()
    }

    /// A context with a single active name.
    pub fn with(name: impl Into<String>) -> Self {
        let mut ctx = Self::new();
        ctx.insert(name);
        ctx
    }

    /// A context from an iterator of names.
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut ctx = Self::new();
        for name in names {
            ctx.insert(name);
        }
        ctx
    }

    /// Activates a name. Returns `true` if it was not already active.
    pub fn insert(&mut self, name: impl Into<String>) -> bool {
        self.active.insert(name.into())
    }

    /// Deactivates a name. Returns `true` if it was active.
    pub fn remove(&mut self, name: &str) -> bool {
        self.active.remove(name)
    }

    /// Whether a name is active.
    pub fn contains(&self, name: &str) -> bool {
        self.active.contains(name)
    }

    /// Iterates over the active names.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.active.iter().map(String::as_str)
    }

    /// Number of active names.
    pub fn len(&self) -> usize {
        self.active.len()
    }

    /// Whether no names are active.
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
}

impl<'a> FromIterator<&'a str> for Context {
    fn from_iter<T: IntoIterator<Item = &'a str>>(iter: T) -> Self {
        Self::from_names(iter)
    }
}

/// Why context-predicate parsing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredicateParseError(pub String);

impl fmt::Display for PredicateParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid context predicate: {}", self.0)
    }
}

impl std::error::Error for PredicateParseError {}

/// A boolean expression over context names guarding a binding.
///
/// Grammar (loosest binding first): `||`, then `&&`, then prefix `!`,
/// then parentheses or a bare context name:
///
/// ```text
/// editor && !terminal
/// vim-normal || (finder && terminal)
/// ```
///
/// The literal names `true` and `false` parse to [`Predicate::Always`]
/// and [`Predicate::Never`]. Context names are `[A-Za-z_][A-Za-z0-9_-]*`
/// (dots are also allowed after the first character).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Predicate {
    /// Matches every context.
    Always,
    /// Matches no context.
    Never,
    /// Matches when the named context is active.
    Context(String),
    /// Logical negation.
    Not(Box<Predicate>),
    /// Logical conjunction.
    And(Box<Predicate>, Box<Predicate>),
    /// Logical disjunction.
    Or(Box<Predicate>, Box<Predicate>),
}

impl Predicate {
    /// Parses a predicate expression; see the type docs for the grammar.
    ///
    /// # Errors
    ///
    /// Returns [`PredicateParseError`] on empty input, unbalanced
    /// parentheses, missing operands/operators, or trailing garbage.
    pub fn parse(s: &str) -> Result<Self, PredicateParseError> {
        let mut parser = PredicateParser {
            chars: s.chars().collect(),
            pos: 0,
            src: s,
        };
        let predicate = parser.parse_or()?;
        parser.skip_ws();
        if parser.pos != parser.chars.len() {
            return Err(parser.error("unexpected trailing input"));
        }
        Ok(predicate)
    }

    /// Whether this predicate matches every context.
    pub fn is_always(&self) -> bool {
        matches!(self, Self::Always)
    }

    /// Evaluates the predicate against a context.
    pub fn evaluate(&self, ctx: &Context) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Context(name) => ctx.contains(name),
            Self::Not(inner) => !inner.evaluate(ctx),
            Self::And(a, b) => a.evaluate(ctx) && b.evaluate(ctx),
            Self::Or(a, b) => a.evaluate(ctx) || b.evaluate(ctx),
        }
    }

    /// Number of context names mentioned. Used as the specificity
    /// tie-breaker in dispatch: more names = more specific = wins.
    pub fn specificity(&self) -> usize {
        match self {
            Self::Always | Self::Never => 0,
            Self::Context(_) => 1,
            Self::Not(inner) => inner.specificity(),
            Self::And(a, b) | Self::Or(a, b) => a.specificity() + b.specificity(),
        }
    }

    /// Conservative overlap test used for conflict reporting: returns
    /// `false` only for obviously disjoint predicates (`Never`, or a
    /// negation against the exact expression it negates). Everything else
    /// is assumed to be satisfiable simultaneously, so conflicts may be
    /// over-reported rather than missed.
    pub fn overlaps(&self, other: &Predicate) -> bool {
        match (self, other) {
            (Self::Never, _) | (_, Self::Never) => false,
            (Self::Not(inner), other) | (other, Self::Not(inner)) => inner.as_ref() != other,
            _ => true,
        }
    }
}

impl fmt::Display for Predicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Always => f.write_str("true"),
            Self::Never => f.write_str("false"),
            Self::Context(name) => f.write_str(name),
            Self::Not(inner) => match inner.as_ref() {
                Self::And(..) | Self::Or(..) => write!(f, "!({inner})"),
                _ => write!(f, "!{inner}"),
            },
            Self::And(a, b) => {
                write_and_operand(f, a)?;
                f.write_str(" && ")?;
                write_and_operand(f, b)
            }
            Self::Or(a, b) => write!(f, "{a} || {b}"),
        }
    }
}

fn write_and_operand(f: &mut fmt::Formatter<'_>, p: &Predicate) -> fmt::Result {
    if matches!(p, Predicate::Or(..)) {
        write!(f, "({p})")
    } else {
        write!(f, "{p}")
    }
}

struct PredicateParser<'a> {
    chars: Vec<char>,
    pos: usize,
    src: &'a str,
}

impl PredicateParser<'_> {
    fn error(&self, what: &str) -> PredicateParseError {
        PredicateParseError(format!(
            "{what} at column {} in {:?}",
            self.pos + 1,
            self.src
        ))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, literal: &str) -> bool {
        let lit: Vec<char> = literal.chars().collect();
        if self.chars.len() - self.pos >= lit.len()
            && self.chars[self.pos..self.pos + lit.len()] == lit[..]
        {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_or(&mut self) -> Result<Predicate, PredicateParseError> {
        let mut left = self.parse_and()?;
        loop {
            self.skip_ws();
            if self.eat("||") {
                let right = self.parse_and()?;
                left = Predicate::Or(Box::new(left), Box::new(right));
            } else if self.peek() == Some('|') {
                return Err(self.error("expected '||'"));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_and(&mut self) -> Result<Predicate, PredicateParseError> {
        let mut left = self.parse_unary()?;
        loop {
            self.skip_ws();
            if self.eat("&&") {
                let right = self.parse_unary()?;
                left = Predicate::And(Box::new(left), Box::new(right));
            } else if self.peek() == Some('&') {
                return Err(self.error("expected '&&'"));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_unary(&mut self) -> Result<Predicate, PredicateParseError> {
        self.skip_ws();
        if self.peek() == Some('!') {
            self.pos += 1;
            Ok(Predicate::Not(Box::new(self.parse_unary()?)))
        } else {
            self.parse_primary()
        }
    }

    fn parse_primary(&mut self) -> Result<Predicate, PredicateParseError> {
        self.skip_ws();
        match self.peek() {
            Some('(') => {
                self.pos += 1;
                let inner = self.parse_or()?;
                self.skip_ws();
                if self.peek() != Some(')') {
                    return Err(self.error("expected ')'"));
                }
                self.pos += 1;
                Ok(inner)
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => Ok(self.parse_ident()),
            _ => Err(self.error("expected a context name, '!', or '('")),
        }
    }

    fn parse_ident(&mut self) -> Predicate {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            self.pos += 1;
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        match name.as_str() {
            "true" => Predicate::Always,
            "false" => Predicate::Never,
            _ => Predicate::Context(name),
        }
    }
}

/// Why layer parsing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerParseError(pub String);

impl fmt::Display for LayerParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid keymap layer: {} (expected \"default\" or \"user\")",
            self.0
        )
    }
}

impl std::error::Error for LayerParseError {}

/// Which keymap a binding comes from. User bindings override defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// Shipped with Kestrel (or a default keymap file).
    #[default]
    Default,
    /// The user's own keymap; wins over [`Layer::Default`] at equal
    /// specificity.
    User,
}

impl FromStr for Layer {
    type Err = LayerParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "user" => Ok(Self::User),
            _ => Err(LayerParseError(format!("{s:?}"))),
        }
    }
}

/// One key binding: a sequence fires a command when its predicate
/// matches the active context.
///
/// Construct with [`Binding::new`] and refine with
/// [`Binding::when`] / [`Binding::in_layer`]:
///
/// ```
/// use kestrel_commands::{Binding, KeySequence, Layer};
///
/// let binding = Binding::new(KeySequence::parse("cmd-z").unwrap(), "editor.undo")
///     .when("editor")
///     .unwrap()
///     .in_layer(Layer::User);
/// assert_eq!(binding.command().as_str(), "editor.undo");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    sequence: KeySequence,
    command: CommandId,
    predicate: Predicate,
    layer: Layer,
    order: usize,
}

impl Binding {
    /// A default-layer, unconditional binding.
    pub fn new(sequence: KeySequence, command: impl Into<CommandId>) -> Self {
        Self {
            sequence,
            command: command.into(),
            predicate: Predicate::Always,
            layer: Layer::Default,
            order: 0,
        }
    }

    /// Guards the binding with a context predicate parsed from `when`
    /// (see [`Predicate::parse`] for the grammar).
    ///
    /// # Errors
    ///
    /// Returns [`PredicateParseError`] if `when` does not parse.
    pub fn when(mut self, when: &str) -> Result<Self, PredicateParseError> {
        self.predicate = Predicate::parse(when)?;
        Ok(self)
    }

    /// Sets the predicate directly.
    #[must_use]
    pub fn with_predicate(mut self, predicate: Predicate) -> Self {
        self.predicate = predicate;
        self
    }

    /// Puts the binding in a layer (see [`Layer`]).
    #[must_use]
    pub fn in_layer(mut self, layer: Layer) -> Self {
        self.layer = layer;
        self
    }

    /// The bound key sequence.
    pub fn sequence(&self) -> &KeySequence {
        &self.sequence
    }

    /// The command fired by this binding.
    pub fn command(&self) -> &CommandId {
        &self.command
    }

    /// The guarding predicate.
    pub fn predicate(&self) -> &Predicate {
        &self.predicate
    }

    /// The layer this binding belongs to.
    pub fn layer(&self) -> Layer {
        self.layer
    }

    /// Registration order within its keymap (later wins ties). Assigned
    /// by [`Keymap::bind`]; `0` on a freshly constructed binding.
    pub fn order(&self) -> usize {
        self.order
    }

    fn precedence_key(&self) -> (Layer, usize, usize) {
        (self.layer, self.predicate.specificity(), self.order)
    }

    fn same_binding(&self, other: &Binding) -> bool {
        self.sequence == other.sequence
            && self.command == other.command
            && self.predicate == other.predicate
            && self.layer == other.layer
    }
}

/// A same-layer clash found while inserting a binding: two different
/// commands bound to overlapping contexts for the same sequence. The
/// later binding wins at dispatch; the conflict is reported so keymap
/// authors can spot the ambiguity. User-over-default overrides are the
/// expected way to rebind and are *not* conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The contested key sequence.
    pub sequence: KeySequence,
    /// The command that was already bound.
    pub existing_command: CommandId,
    /// The command that was being inserted.
    pub incoming_command: CommandId,
    /// Layer of the existing binding.
    pub existing_layer: Layer,
    /// Layer of the incoming binding.
    pub incoming_layer: Layer,
}

/// Outcome of a JSON keymap load.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadReport {
    /// Bindings actually inserted (exact duplicates are not counted).
    pub added: usize,
    /// Bindings removed by negative (`-command`) entries.
    pub removed: usize,
    /// Same-layer clashes detected while loading; see [`Conflict`].
    pub conflicts: Vec<Conflict>,
}

impl LoadReport {
    /// Whether the load was clash-free.
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

/// Why a JSON keymap load failed. Loads are atomic: on error the keymap
/// is unchanged.
#[derive(Debug)]
pub enum LoadError {
    /// The input was not well-formed keymap JSON.
    Json(serde_json::Error),
    /// Binding `index` had an unparsable `keys` sequence.
    InvalidSequence {
        /// Position of the offending entry in the bindings array.
        index: usize,
        /// Human-readable detail.
        message: String,
    },
    /// Binding `index` had an unparsable `when` predicate.
    InvalidPredicate {
        /// Position of the offending entry in the bindings array.
        index: usize,
        /// Human-readable detail.
        message: String,
    },
    /// Binding `index` named an unknown `layer`.
    InvalidLayer {
        /// Position of the offending entry in the bindings array.
        index: usize,
        /// Human-readable detail.
        message: String,
    },
    /// Binding `index` had an empty (or bare `-`) `command`.
    InvalidCommand {
        /// Position of the offending entry in the bindings array.
        index: usize,
        /// Human-readable detail.
        message: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "invalid keymap JSON: {e}"),
            Self::InvalidSequence { index, message } => {
                write!(f, "binding {index}: invalid keys: {message}")
            }
            Self::InvalidPredicate { index, message } => {
                write!(f, "binding {index}: invalid when: {message}")
            }
            Self::InvalidLayer { index, message } => {
                write!(f, "binding {index}: invalid layer: {message}")
            }
            Self::InvalidCommand { index, message } => {
                write!(f, "binding {index}: invalid command: {message}")
            }
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum KeymapJsonFile {
    Object { bindings: Vec<BindingJson> },
    List(Vec<BindingJson>),
}

#[derive(Debug, Deserialize)]
struct BindingJson {
    keys: String,
    command: String,
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    layer: Option<String>,
}

enum LoadAction {
    Bind(Binding),
    Unbind {
        sequence: KeySequence,
        command: CommandId,
        /// Restrict removal to bindings with this predicate, if given.
        predicate: Option<Predicate>,
        layer: Layer,
    },
}

/// A set of bindings with layered, context-aware resolution.
///
/// `Keymap` is pure data (no pending-stroke state): create a
/// [`Dispatcher`] to feed keystrokes. Resolution is a hash lookup by
/// exact sequence plus the documented precedence rules; see the module
/// docs. Mutations are cold-path operations.
#[derive(Debug, Default)]
pub struct Keymap {
    by_sequence: HashMap<KeySequence, Vec<Binding>>,
    /// Every proper prefix of every registered multi-stroke sequence.
    /// Lets `has_longer_matching` answer "no" with one hash lookup in
    /// the common case. May contain stale entries after removals (safe:
    /// the authoritative context-aware scan decides), but never misses a
    /// live prefix.
    prefixes: HashSet<KeySequence>,
    next_order: usize,
}

impl Keymap {
    /// An empty keymap.
    pub fn new() -> Self {
        Self::default()
    }

    /// A keymap with Kestrel's built-in default bindings, loaded from
    /// the embedded [`DEFAULT_KEYMAP_JSON`] (Mac conventions for iPad
    /// hardware keyboards) so the shipped defaults and the tested
    /// defaults cannot drift. Covers every built-in command in
    /// [`CommandRegistry::with_defaults`] except `vim.toNormalMode`,
    /// which the Vim layer binds (see [`Keymap::with_defaults_and_vim`]).
    ///
    /// # Panics
    ///
    /// Panics only if the embedded asset fails to load, which the
    /// test suite pins impossible.
    pub fn with_defaults() -> Self {
        let mut keymap = Self::new();
        let report = keymap
            .load_json(DEFAULT_KEYMAP_JSON, Layer::Default)
            .expect("embedded default keymap is valid");
        debug_assert!(report.is_clean(), "default keymap must not conflict");
        keymap
    }

    /// The default keymap plus the Vim layer ([`VIM_KEYMAP_JSON`]),
    /// for shells with Vim mode enabled.
    ///
    /// Layering contract: the Vim layer adds only the mode-exit keys
    /// (`escape`, `ctrl-[` → `vim.toNormalMode` under the `vim-*`
    /// contexts). Plain Vim keys — motions, operators, counts — are
    /// owned by the `kestrel-vim` engine, not by keymap bindings;
    /// binding them here would freeze counts and operator-pending
    /// sequences into fixed chords. Command chords (`cmd-p`,
    /// `cmd-z`, the `cmd-k` family, …) stay bound in every mode
    /// because the shell reports `editor` alongside the active
    /// `vim-*` context. When the shell routes a keystroke through
    /// this dispatcher and gets `vim.toNormalMode`, it either feeds
    /// Escape to the Vim engine or switches modes itself — both
    /// arrive at the same state.
    ///
    /// # Panics
    ///
    /// Panics only if an embedded asset fails to load, which the
    /// test suite pins impossible.
    pub fn with_defaults_and_vim() -> Self {
        let mut keymap = Self::with_defaults();
        let report = keymap
            .load_json(VIM_KEYMAP_JSON, Layer::Default)
            .expect("embedded Vim keymap is valid");
        debug_assert!(report.is_clean(), "Vim layer must not conflict");
        keymap
    }

    /// Inserts a binding, assigning it the next registration order.
    ///
    /// Returns the conflicts created (same sequence, same layer,
    /// overlapping predicates, different command). Inserting an exact
    /// duplicate of an existing binding is a no-op and reports nothing.
    pub fn bind(&mut self, binding: Binding) -> Vec<Conflict> {
        self.insert_binding_inner(binding).1
    }

    fn insert_binding_inner(&mut self, mut binding: Binding) -> (bool, Vec<Conflict>) {
        let inserted = {
            let existing = self
                .by_sequence
                .entry(binding.sequence.clone())
                .or_default();
            if existing.iter().any(|b| b.same_binding(&binding)) {
                return (false, Vec::new());
            }
            let mut conflicts = Vec::new();
            for e in existing.iter() {
                if e.layer == binding.layer
                    && e.command != binding.command
                    && e.predicate.overlaps(&binding.predicate)
                {
                    conflicts.push(Conflict {
                        sequence: binding.sequence.clone(),
                        existing_command: e.command.clone(),
                        incoming_command: binding.command.clone(),
                        existing_layer: e.layer,
                        incoming_layer: binding.layer,
                    });
                }
            }
            binding.order = self.next_order;
            self.next_order += 1;
            let sequence = binding.sequence.clone();
            existing.push(binding);
            (sequence, conflicts)
        };
        let (sequence, conflicts) = inserted;
        for i in 1..sequence.len() {
            if let Ok(prefix) = KeySequence::new(sequence.as_slice()[..i].to_vec()) {
                self.prefixes.insert(prefix);
            }
        }
        (true, conflicts)
    }

    /// Removes bindings for `sequence` + `command` in `layer`.
    /// Returns whether anything was removed.
    pub fn unbind(&mut self, sequence: &KeySequence, command: &CommandId, layer: Layer) -> bool {
        self.remove_bindings(sequence, command, layer, None) > 0
    }

    fn remove_bindings(
        &mut self,
        sequence: &KeySequence,
        command: &CommandId,
        layer: Layer,
        predicate: Option<&Predicate>,
    ) -> usize {
        let Some(list) = self.by_sequence.get_mut(sequence) else {
            return 0;
        };
        let before = list.len();
        list.retain(|b| {
            !(b.command == *command
                && b.layer == layer
                && predicate.is_none_or(|p| &b.predicate == p))
        });
        let removed = before - list.len();
        if list.is_empty() {
            self.by_sequence.remove(sequence);
        }
        removed
    }

    /// Drops all bindings.
    pub fn clear(&mut self) {
        self.by_sequence.clear();
        self.prefixes.clear();
    }

    /// All bindings, in registration order.
    pub fn bindings(&self) -> Vec<&Binding> {
        let mut all: Vec<&Binding> = self.by_sequence.values().flat_map(|v| v.iter()).collect();
        all.sort_by_key(|b| b.order);
        all
    }

    /// Bindings registered for exactly `sequence` (any layer/context).
    pub fn lookup(&self, sequence: &KeySequence) -> &[Binding] {
        self.by_sequence.get(sequence).map_or(&[], Vec::as_slice)
    }

    /// The winning binding for an exact sequence in `ctx`, if any,
    /// chosen by layer, then predicate specificity, then recency.
    pub fn resolve(&self, sequence: &KeySequence, ctx: &Context) -> Option<&Binding> {
        self.lookup(sequence)
            .iter()
            .filter(|b| b.predicate.evaluate(ctx))
            .max_by_key(|b| b.precedence_key())
    }

    /// Whether any binding strictly extends `prefix` (within
    /// [`MAX_SEQUENCE_LEN`]) and its predicate matches `ctx` — i.e.
    /// whether typing `prefix` should enter the pending state.
    pub fn has_longer_matching(&self, prefix: &KeySequence, ctx: &Context) -> bool {
        if !self.prefixes.contains(prefix) {
            return false;
        }
        self.by_sequence.iter().any(|(seq, list)| {
            prefix.is_proper_prefix_of(seq) && list.iter().any(|b| b.predicate.evaluate(ctx))
        })
    }

    /// Command ids bound here but absent from `registry`,
    /// de-duplicated and sorted. Useful after loading a user keymap.
    pub fn unregistered_commands(&self, registry: &CommandRegistry) -> Vec<CommandId> {
        let mut unknown = BTreeSet::new();
        for binding in self.by_sequence.values().flat_map(|v| v.iter()) {
            if !registry.contains(&binding.command) {
                unknown.insert(binding.command.clone());
            }
        }
        unknown.into_iter().collect()
    }

    /// Creates a dispatcher over this keymap.
    pub fn dispatcher(&self) -> Dispatcher<'_> {
        Dispatcher::new(self)
    }

    /// Total number of bindings.
    pub fn binding_count(&self) -> usize {
        self.by_sequence.values().map(Vec::len).sum()
    }

    /// Number of distinct key sequences.
    pub fn sequence_count(&self) -> usize {
        self.by_sequence.len()
    }

    /// Whether no bindings are registered.
    pub fn is_empty(&self) -> bool {
        self.by_sequence.is_empty()
    }

    /// Loads bindings from JSON into `layer` (each entry may override
    /// with its own `"layer"`).
    ///
    /// Format: either an object `{"bindings": [ ... ]}` or a bare array.
    /// Each entry is `{"keys": "cmd-k cmd-s", "command": "editor.find",
    /// "when": "editor"}` where `when` is optional. A `command` starting
    /// with `-` removes matching bindings instead of adding one
    /// (default-layer bindings first, then the entry's layer; if `when`
    /// is present only bindings with that exact predicate are removed).
    ///
    /// The load is **atomic**: every entry is validated before any
    /// mutation, so a [`LoadError`] leaves the keymap unchanged.
    /// Same-layer clashes are not errors; they are collected into
    /// [`LoadReport::conflicts`].
    ///
    /// # Errors
    ///
    /// Returns [`LoadError`] with the offending binding index on the
    /// first invalid entry.
    pub fn load_json(&mut self, json: &str, layer: Layer) -> Result<LoadReport, LoadError> {
        let file: KeymapJsonFile = serde_json::from_str(json).map_err(LoadError::Json)?;
        let entries = match file {
            KeymapJsonFile::Object { bindings } => bindings,
            KeymapJsonFile::List(bindings) => bindings,
        };
        // Validate everything before mutating (atomic load).
        let mut actions = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let sequence =
                KeySequence::parse(&entry.keys).map_err(|e| LoadError::InvalidSequence {
                    index,
                    message: e.to_string(),
                })?;
            let predicate = match &entry.when {
                Some(when) => Predicate::parse(when).map_err(|e| LoadError::InvalidPredicate {
                    index,
                    message: e.to_string(),
                })?,
                None => Predicate::Always,
            };
            let entry_layer = match &entry.layer {
                Some(raw) => Layer::from_str(raw).map_err(|e| LoadError::InvalidLayer {
                    index,
                    message: e.to_string(),
                })?,
                None => layer,
            };
            if let Some(removed_id) = entry.command.strip_prefix('-') {
                if removed_id.is_empty() {
                    return Err(LoadError::InvalidCommand {
                        index,
                        message: "command is a bare '-'".into(),
                    });
                }
                actions.push(LoadAction::Unbind {
                    sequence,
                    command: CommandId::new(removed_id),
                    predicate: entry.when.as_ref().map(|_| predicate),
                    layer: entry_layer,
                });
            } else {
                if entry.command.is_empty() {
                    return Err(LoadError::InvalidCommand {
                        index,
                        message: "command is empty".into(),
                    });
                }
                actions.push(LoadAction::Bind(Binding {
                    sequence,
                    command: CommandId::new(&entry.command),
                    predicate,
                    layer: entry_layer,
                    order: 0,
                }));
            }
        }
        let mut report = LoadReport::default();
        for action in actions {
            match action {
                LoadAction::Bind(binding) => {
                    let (inserted, conflicts) = self.insert_binding_inner(binding);
                    if inserted {
                        report.added += 1;
                    }
                    report.conflicts.extend(conflicts);
                }
                LoadAction::Unbind {
                    sequence,
                    command,
                    predicate,
                    layer: entry_layer,
                } => {
                    let removed = self.remove_bindings(
                        &sequence,
                        &command,
                        Layer::Default,
                        predicate.as_ref(),
                    );
                    let removed = if removed > 0 {
                        removed
                    } else {
                        self.remove_bindings(&sequence, &command, entry_layer, predicate.as_ref())
                    };
                    report.removed += removed;
                }
            }
        }
        Ok(report)
    }

    /// Loads user-layer bindings from JSON; see [`Keymap::load_json`].
    ///
    /// # Errors
    ///
    /// Returns [`LoadError`] with the offending binding index on the
    /// first invalid entry.
    pub fn load_user_json(&mut self, json: &str) -> Result<LoadReport, LoadError> {
        self.load_json(json, Layer::User)
    }
}

/// What a [`Dispatcher`] did with a keystroke (or a poll).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// A binding matched; fire this command now.
    Bound(CommandId),
    /// The strokes so far are a proper prefix of a longer chord; the
    /// dispatcher is waiting for the next stroke (or the timeout).
    Pending,
    /// Nothing matched; any pending chord was discarded. The arriving
    /// stroke is consumed (it is not reprocessed as a fresh sequence).
    Unbound,
    /// A pending chord expired. Carries the fallback command fired on
    /// expiry, if the exact strokes were also bound (`None` if not).
    TimedOut(Option<CommandId>),
    /// [`Dispatcher::poll`] found nothing pending to resolve.
    Idle,
}

/// The keystroke state machine: chords, pending state and timeouts.
///
/// One dispatcher per input surface (editor, finder, terminal, ...),
/// borrowing a [`Keymap`] immutably. Not `Sync`-sharing by design: input
/// arrives on the foreground thread. Feed it with
/// [`Dispatcher::dispatch`] using the real clock, or `dispatch_at` /
/// `poll_at` with explicit instants (tests, event timestamps, benches).
///
/// Rare edge: a stroke that arrives *after* the deadline but before any
/// [`poll`](Dispatcher::poll) first fires the expired chord's fallback
/// binding; that call returns the fallback, and the arriving stroke's
/// own outcome is returned by the next call (no input is lost).
pub struct Dispatcher<'k> {
    keymap: &'k Keymap,
    timeout: Duration,
    pending: Vec<Keystroke>,
    fallback: Option<CommandId>,
    deadline: Option<Instant>,
    deferred: Option<DispatchOutcome>,
    queued: Option<Keystroke>,
}

impl<'k> Dispatcher<'k> {
    /// A dispatcher with [`DEFAULT_CHORD_TIMEOUT`].
    pub fn new(keymap: &'k Keymap) -> Self {
        Self::with_timeout(keymap, DEFAULT_CHORD_TIMEOUT)
    }

    /// A dispatcher with a custom chord timeout.
    pub fn with_timeout(keymap: &'k Keymap, timeout: Duration) -> Self {
        Self {
            keymap,
            timeout,
            pending: Vec::new(),
            fallback: None,
            deadline: None,
            deferred: None,
            queued: None,
        }
    }

    /// The chord timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The in-progress chord strokes (empty when idle).
    pub fn pending(&self) -> &[Keystroke] {
        &self.pending
    }

    /// Whether a chord is in progress.
    pub fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// When the pending chord expires, if one is in progress.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Discards any pending chord and deferred outcome (e.g. on focus
    /// change). Queued strokes are dropped too.
    pub fn reset(&mut self) {
        self.clear_pending();
        self.deferred = None;
        self.queued = None;
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.fallback = None;
        self.deadline = None;
    }

    fn expire(&mut self) -> Option<CommandId> {
        let fired = self.fallback.take();
        self.clear_pending();
        fired
    }

    /// Feeds a keystroke using the real clock.
    pub fn dispatch(&mut self, stroke: &Keystroke, ctx: &Context) -> DispatchOutcome {
        self.dispatch_at(stroke, ctx, Instant::now())
    }

    /// Feeds a keystroke as of `now`.
    pub fn dispatch_at(
        &mut self,
        stroke: &Keystroke,
        ctx: &Context,
        now: Instant,
    ) -> DispatchOutcome {
        if let Some(outcome) = self.deferred.take() {
            // An earlier stroke's outcome was deferred behind an expiry
            // fallback; deliver it now and queue this stroke behind it.
            self.queued = Some(stroke.clone());
            return outcome;
        }
        if let Some(queued) = self.queued.take() {
            self.queued = Some(stroke.clone());
            return self.process(&queued, ctx, now);
        }
        if self.is_pending() && self.deadline.is_some_and(|d| now >= d) {
            let fired = self.expire();
            let outcome = self.process(stroke, ctx, now);
            if let Some(command) = fired {
                if outcome == DispatchOutcome::Unbound {
                    return DispatchOutcome::Bound(command);
                }
                self.deferred = Some(outcome);
                return DispatchOutcome::Bound(command);
            }
            return outcome;
        }
        self.process(stroke, ctx, now)
    }

    /// Checks for chord expiry using the real clock. Call once per frame
    /// so timeouts fire without waiting for the next keystroke.
    pub fn poll(&mut self, ctx: &Context) -> DispatchOutcome {
        self.poll_at(ctx, Instant::now())
    }

    /// Checks for chord expiry as of `now`, returning
    /// [`DispatchOutcome::TimedOut`] (with the fallback command, if the
    /// expired strokes were also exactly bound), a deferred outcome if
    /// one is queued, or [`DispatchOutcome::Idle`].
    pub fn poll_at(&mut self, ctx: &Context, now: Instant) -> DispatchOutcome {
        if let Some(outcome) = self.deferred.take() {
            return outcome;
        }
        if let Some(queued) = self.queued.take() {
            return self.process(&queued, ctx, now);
        }
        if self.is_pending() && self.deadline.is_some_and(|d| now >= d) {
            return DispatchOutcome::TimedOut(self.expire());
        }
        DispatchOutcome::Idle
    }

    fn process(&mut self, stroke: &Keystroke, ctx: &Context, now: Instant) -> DispatchOutcome {
        let mut strokes = self.pending.clone();
        strokes.push(stroke.clone());
        let candidate = match KeySequence::new(strokes) {
            Ok(candidate) => candidate,
            Err(_) => {
                self.clear_pending();
                return DispatchOutcome::Unbound;
            }
        };
        let exact = self
            .keymap
            .resolve(&candidate, ctx)
            .map(|b| b.command.clone());
        let longer = self.keymap.has_longer_matching(&candidate, ctx);
        if longer {
            self.pending = candidate.as_slice().to_vec();
            self.fallback = exact;
            self.deadline = Some(now + self.timeout);
            return DispatchOutcome::Pending;
        }
        self.clear_pending();
        match exact {
            Some(command) => DispatchOutcome::Bound(command),
            None => DispatchOutcome::Unbound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::CommandRegistry;
    use std::time::Instant;

    fn stroke(s: &str) -> Keystroke {
        Keystroke::parse(s).unwrap()
    }

    fn seq(s: &str) -> KeySequence {
        KeySequence::parse(s).unwrap()
    }

    fn editor_ctx() -> Context {
        Context::with(CTX_EDITOR)
    }

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    // --- sequences -------------------------------------------------------

    #[test]
    fn sequence_parse_single_and_chord() {
        assert_eq!(seq("cmd-shift-p").len(), 1);
        let chord = seq("cmd-k cmd-s");
        assert_eq!(chord.len(), 2);
        assert_eq!(chord.first().unwrap(), &stroke("cmd-k"));
        assert_eq!(chord.last().unwrap(), &stroke("cmd-s"));
        assert_eq!(chord.to_string(), "cmd-k cmd-s");
        assert_eq!(seq("  cmd-k\t  cmd-s  "), chord);
    }

    #[test]
    fn sequence_parse_rejects_invalid() {
        assert!(KeySequence::parse("").is_err());
        assert!(KeySequence::parse("   ").is_err());
        assert!(KeySequence::parse("cmd-k hyper-s").is_err());
        let too_long = vec![stroke("a"); MAX_SEQUENCE_LEN + 1];
        assert!(KeySequence::new(too_long).is_err());
        assert!(seq("cmd-k").is_prefix_of(&seq("cmd-k cmd-s")));
        assert!(seq("cmd-k").is_proper_prefix_of(&seq("cmd-k cmd-s")));
        assert!(!seq("cmd-k cmd-s").is_proper_prefix_of(&seq("cmd-k cmd-s")));
    }

    // --- predicates ------------------------------------------------------

    #[test]
    fn predicate_precedence_not_and_or() {
        // && binds tighter than ||: a || (b && c)
        let p = Predicate::parse("a || b && c").unwrap();
        assert!(p.evaluate(&Context::with("a")));
        assert!(!p.evaluate(&Context::with("b")));
        assert!(p.evaluate(&Context::from_names(["b", "c"])));
        // ! binds tightest: (!a) && b
        let p = Predicate::parse("!a && b").unwrap();
        assert!(p.evaluate(&Context::with("b")));
        assert!(!p.evaluate(&Context::from_names(["a", "b"])));
        // parentheses override
        let p = Predicate::parse("(a || b) && c").unwrap();
        assert!(!p.evaluate(&Context::with("a")));
        assert!(p.evaluate(&Context::from_names(["a", "c"])));
        assert!(Predicate::parse("editor && !terminal")
            .unwrap()
            .evaluate(&Context::with("editor")));
    }

    #[test]
    fn predicate_parse_errors_and_display_roundtrip() {
        for bad in ["", "a &&", "(a", "a b", "a & b", "a | b", "&& a", "()", "!"] {
            assert!(Predicate::parse(bad).is_err(), "{bad:?} should not parse");
        }
        for good in [
            "true",
            "false",
            "editor",
            "editor && vim-normal",
            "a || (b && !c)",
            "!(a || b)",
            "!editor",
        ] {
            let p = Predicate::parse(good).unwrap();
            let reparsed = Predicate::parse(&p.to_string()).unwrap();
            assert_eq!(p, reparsed, "display roundtrip for {good:?}");
        }
        assert_eq!(Predicate::parse("true").unwrap(), Predicate::Always);
        assert_eq!(Predicate::parse("false").unwrap(), Predicate::Never);
    }

    #[test]
    fn predicate_specificity_and_overlap() {
        assert_eq!(Predicate::Always.specificity(), 0);
        assert_eq!(
            Predicate::parse("editor && vim-normal")
                .unwrap()
                .specificity(),
            2
        );
        assert!(!Predicate::Never.overlaps(&Predicate::Always));
        let not_editor = Predicate::parse("!editor").unwrap();
        let editor = Predicate::parse("editor").unwrap();
        assert!(!not_editor.overlaps(&editor));
        assert!(editor.overlaps(&Predicate::parse("terminal").unwrap()));
    }

    // --- dispatch: basics ------------------------------------------------

    #[test]
    fn dispatch_single_bound_and_unbound() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-shift-p"), "workbench.showCommands"));
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-shift-p"), &Context::new(), t0),
            DispatchOutcome::Bound(CommandId::new("workbench.showCommands"))
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-x"), &Context::new(), t0),
            DispatchOutcome::Unbound
        );
    }

    #[test]
    fn dispatch_chord_pending_then_bound() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k cmd-s"), "editor.openKeybindings"));
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::new(), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(d.pending(), &seq("cmd-k").as_slice().to_vec()[..]);
        assert_eq!(
            d.dispatch_at(&stroke("cmd-s"), &Context::new(), at(t0, 100)),
            DispatchOutcome::Bound(CommandId::new("editor.openKeybindings"))
        );
        assert!(!d.is_pending());
    }

    #[test]
    fn dispatch_chord_wrong_second_stroke_unbound_and_clears() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k cmd-s"), "editor.openKeybindings"));
        km.bind(Binding::new(seq("cmd-p"), "finder.show"));
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::new(), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-x"), &Context::new(), t0),
            DispatchOutcome::Unbound
        );
        assert!(!d.is_pending());
        // fresh strokes work immediately after a failed chord
        assert_eq!(
            d.dispatch_at(&stroke("cmd-p"), &Context::new(), t0),
            DispatchOutcome::Bound(CommandId::new("finder.show"))
        );
    }

    #[test]
    fn dispatch_context_gates_binding() {
        let mut km = Keymap::new();
        km.bind(
            Binding::new(seq("cmd-f"), "editor.find")
                .when("editor")
                .unwrap(),
        );
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-f"), &editor_ctx(), t0),
            DispatchOutcome::Bound(CommandId::new("editor.find"))
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-f"), &Context::with("terminal"), t0),
            DispatchOutcome::Unbound
        );
    }

    // --- dispatch: precedence --------------------------------------------

    #[test]
    fn precedence_user_overrides_default() {
        let mut km = Keymap::new();
        km.bind(
            Binding::new(seq("cmd-z"), "editor.undo")
                .when("editor")
                .unwrap(),
        );
        km.bind(
            Binding::new(seq("cmd-z"), "my.undo")
                .when("editor")
                .unwrap()
                .in_layer(Layer::User),
        );
        let mut d = km.dispatcher();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-z"), &editor_ctx(), Instant::now()),
            DispatchOutcome::Bound(CommandId::new("my.undo"))
        );
    }

    #[test]
    fn precedence_specific_predicate_wins_within_layer() {
        let mut km = Keymap::new();
        km.bind(
            Binding::new(seq("cmd-k"), "generic")
                .when("editor")
                .unwrap(),
        );
        km.bind(
            Binding::new(seq("cmd-k"), "specific")
                .when("editor && vim-normal")
                .unwrap(),
        );
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &editor_ctx(), t0),
            DispatchOutcome::Bound(CommandId::new("generic"))
        );
        let vim_ctx = Context::from_names(["editor", "vim-normal"]);
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &vim_ctx, t0),
            DispatchOutcome::Bound(CommandId::new("specific"))
        );
    }

    #[test]
    fn precedence_later_registration_wins_tie_and_reports_conflict() {
        let mut km = Keymap::new();
        let first = Binding::new(seq("cmd-k"), "first").when("editor").unwrap();
        assert!(km.bind(first).is_empty());
        let second = Binding::new(seq("cmd-k"), "second").when("editor").unwrap();
        let conflicts = km.bind(second);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].existing_command, CommandId::new("first"));
        assert_eq!(conflicts[0].incoming_command, CommandId::new("second"));
        let mut d = km.dispatcher();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &editor_ctx(), Instant::now()),
            DispatchOutcome::Bound(CommandId::new("second"))
        );
    }

    #[test]
    fn duplicate_binding_is_noop() {
        let mut km = Keymap::new();
        let b = Binding::new(seq("cmd-z"), "editor.undo");
        assert!(km.bind(b.clone()).is_empty());
        assert!(km.bind(b).is_empty());
        assert_eq!(km.binding_count(), 1);
    }

    // --- dispatch: timeouts ------------------------------------------------

    fn chord_with_fallback() -> Keymap {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k"), "fallback"));
        km.bind(Binding::new(seq("cmd-k cmd-s"), "chord"));
        km
    }

    #[test]
    fn chord_timeout_fires_fallback_via_poll() {
        let km = chord_with_fallback();
        let mut d = Dispatcher::with_timeout(&km, Duration::from_millis(1000));
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::new(), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.poll_at(&Context::new(), at(t0, 999)),
            DispatchOutcome::Idle
        );
        assert_eq!(
            d.poll_at(&Context::new(), at(t0, 1000)),
            DispatchOutcome::TimedOut(Some(CommandId::new("fallback")))
        );
        assert!(!d.is_pending());
        assert_eq!(
            d.poll_at(&Context::new(), at(t0, 2000)),
            DispatchOutcome::Idle
        );
    }

    #[test]
    fn chord_timeout_without_fallback() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k cmd-s"), "chord"));
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::new(), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.poll_at(&Context::new(), at(t0, 5000)),
            DispatchOutcome::TimedOut(None)
        );
    }

    #[test]
    fn chord_deadline_slides_on_each_stroke() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k cmd-s cmd-x"), "deep"));
        let mut d = Dispatcher::with_timeout(&km, Duration::from_millis(1000));
        let t0 = Instant::now();
        let ctx = Context::new();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &ctx, t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-s"), &ctx, at(t0, 900)),
            DispatchOutcome::Pending
        );
        // 1500ms after the first stroke but only 600ms after the second:
        // the sliding deadline keeps the chord alive.
        assert_eq!(d.poll_at(&ctx, at(t0, 1500)), DispatchOutcome::Idle);
        assert_eq!(
            d.dispatch_at(&stroke("cmd-x"), &ctx, at(t0, 1700)),
            DispatchOutcome::Bound(CommandId::new("deep"))
        );
    }

    #[test]
    fn stroke_after_deadline_fires_fallback_then_processes() {
        let mut km = chord_with_fallback();
        km.bind(Binding::new(seq("cmd-p"), "finder.show"));
        let mut d = Dispatcher::with_timeout(&km, Duration::from_millis(1000));
        let t0 = Instant::now();
        let ctx = Context::new();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &ctx, t0),
            DispatchOutcome::Pending
        );
        // Stroke arrives after the deadline: fallback fires first...
        assert_eq!(
            d.dispatch_at(&stroke("cmd-p"), &ctx, at(t0, 2000)),
            DispatchOutcome::Bound(CommandId::new("fallback"))
        );
        // ...and the arriving stroke's own outcome is delivered next.
        assert_eq!(
            d.poll_at(&ctx, at(t0, 2000)),
            DispatchOutcome::Bound(CommandId::new("finder.show"))
        );
        assert_eq!(d.poll_at(&ctx, at(t0, 2000)), DispatchOutcome::Idle);
    }

    #[test]
    fn reset_clears_pending_chord() {
        let km = chord_with_fallback();
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::new(), t0),
            DispatchOutcome::Pending
        );
        d.reset();
        assert!(!d.is_pending());
        assert_eq!(
            d.poll_at(&Context::new(), at(t0, 5000)),
            DispatchOutcome::Idle
        );
    }

    #[test]
    fn context_mismatch_longer_chord_does_not_block_exact() {
        // The longer chord only exists in the terminal; in the editor the
        // exact binding must fire immediately, not after the timeout.
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-k"), "editor.k"));
        km.bind(
            Binding::new(seq("cmd-k cmd-s"), "terminal.chord")
                .when("terminal")
                .unwrap(),
        );
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &editor_ctx(), t0),
            DispatchOutcome::Bound(CommandId::new("editor.k"))
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &Context::with("terminal"), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-s"), &Context::with("terminal"), t0),
            DispatchOutcome::Bound(CommandId::new("terminal.chord"))
        );
    }

    // --- defaults ----------------------------------------------------------

    #[test]
    fn default_keymap_dispatches_and_chords() {
        let km = Keymap::with_defaults();
        let mut d = km.dispatcher();
        let t0 = Instant::now();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-shift-p"), &editor_ctx(), t0),
            DispatchOutcome::Bound(CommandId::new("workbench.showCommands"))
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-k"), &editor_ctx(), t0),
            DispatchOutcome::Pending
        );
        assert_eq!(
            d.dispatch_at(&stroke("cmd-s"), &editor_ctx(), t0),
            DispatchOutcome::Bound(CommandId::new("editor.openKeybindings"))
        );
        // every default binding targets a registered default command
        let registry = CommandRegistry::with_defaults();
        assert!(km.unregistered_commands(&registry).is_empty());
    }

    // --- JSON loading ------------------------------------------------------

    #[test]
    fn json_load_defaults_then_user_override() {
        let mut km = Keymap::new();
        let report = km
            .load_json(
                r#"{"bindings": [{"keys": "cmd-z", "command": "editor.undo", "when": "editor"}]}"#,
                Layer::Default,
            )
            .unwrap();
        assert_eq!(report.added, 1);
        assert!(report.is_clean());
        let report = km
            .load_user_json(
                r#"{"bindings": [{"keys": "cmd-z", "command": "my.undo", "when": "editor"}]}"#,
            )
            .unwrap();
        assert_eq!(report.added, 1);
        assert!(
            report.is_clean(),
            "user-over-default is an override, not a conflict"
        );
        let mut d = km.dispatcher();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-z"), &editor_ctx(), Instant::now()),
            DispatchOutcome::Bound(CommandId::new("my.undo"))
        );
    }

    #[test]
    fn json_bare_array_form() {
        let mut km = Keymap::new();
        let report = km
            .load_user_json(r#"[{"keys": "cmd-p", "command": "finder.show"}]"#)
            .unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(km.binding_count(), 1);
    }

    #[test]
    fn json_same_layer_conflict_reported() {
        let mut km = Keymap::new();
        let report = km
            .load_user_json(
                r#"{"bindings": [
                    {"keys": "cmd-k", "command": "one", "when": "editor"},
                    {"keys": "cmd-k", "command": "two", "when": "editor"}
                ]}"#,
            )
            .unwrap();
        assert_eq!(report.added, 2);
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].incoming_command, CommandId::new("two"));
        assert_eq!(report.conflicts[0].sequence, seq("cmd-k"));
        // disjoint predicates do not conflict
        let mut km = Keymap::new();
        let report = km
            .load_user_json(
                r#"{"bindings": [
                    {"keys": "cmd-k", "command": "one", "when": "editor"},
                    {"keys": "cmd-k", "command": "two", "when": "!editor"}
                ]}"#,
            )
            .unwrap();
        assert!(report.is_clean());
    }

    #[test]
    fn json_negative_command_removes_default() {
        let mut km = Keymap::new();
        km.load_json(
            r#"{"bindings": [{"keys": "cmd-z", "command": "editor.undo", "when": "editor"}]}"#,
            Layer::Default,
        )
        .unwrap();
        let report = km
            .load_user_json(r#"{"bindings": [{"keys": "cmd-z", "command": "-editor.undo"}]}"#)
            .unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(report.added, 0);
        assert!(km.is_empty());
        let mut d = km.dispatcher();
        assert_eq!(
            d.dispatch_at(&stroke("cmd-z"), &editor_ctx(), Instant::now()),
            DispatchOutcome::Unbound
        );
    }

    #[test]
    fn json_load_is_atomic_on_error() {
        let mut km = Keymap::new();
        let result = km.load_user_json(
            r#"{"bindings": [
                {"keys": "cmd-p", "command": "finder.show"},
                {"keys": "cmd-f", "command": "editor.find"},
                {"keys": "hyper-x", "command": "editor.find"}
            ]}"#,
        );
        assert!(matches!(
            result,
            Err(LoadError::InvalidSequence { index: 2, .. })
        ));
        assert_eq!(km.binding_count(), 0, "no partial load on error");
    }

    #[test]
    fn json_load_rejects_bad_predicate_layer_and_command() {
        let mut km = Keymap::new();
        assert!(matches!(
            km.load_user_json(r#"[{"keys": "cmd-p", "command": "x", "when": "editor &&"}]"#),
            Err(LoadError::InvalidPredicate { index: 0, .. })
        ));
        assert!(matches!(
            km.load_user_json(r#"[{"keys": "cmd-p", "command": "x", "layer": "system"}]"#),
            Err(LoadError::InvalidLayer { index: 0, .. })
        ));
        assert!(matches!(
            km.load_user_json(r#"[{"keys": "cmd-p", "command": ""}]"#),
            Err(LoadError::InvalidCommand { index: 0, .. })
        ));
        assert!(matches!(
            km.load_user_json(r#"[{"keys": "cmd-p", "command": "-"}]"#),
            Err(LoadError::InvalidCommand { index: 0, .. })
        ));
        assert!(matches!(
            km.load_user_json("{not json"),
            Err(LoadError::Json(_))
        ));
        assert!(km.is_empty());
    }

    #[test]
    fn unregistered_commands_are_listed_sorted() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-z"), "editor.undo"));
        km.bind(Binding::new(seq("cmd-q"), "zzz.custom"));
        km.bind(Binding::new(seq("cmd-w"), "aaa.custom"));
        km.bind(Binding::new(seq("cmd-e"), "zzz.custom"));
        let registry = CommandRegistry::with_defaults();
        let unknown = km.unregistered_commands(&registry);
        assert_eq!(
            unknown,
            vec![CommandId::new("aaa.custom"), CommandId::new("zzz.custom")]
        );
    }

    #[test]
    fn unbind_removes_binding() {
        let mut km = Keymap::new();
        km.bind(Binding::new(seq("cmd-z"), "editor.undo"));
        assert!(km.unbind(
            &seq("cmd-z"),
            &CommandId::new("editor.undo"),
            Layer::Default
        ));
        assert!(!km.unbind(
            &seq("cmd-z"),
            &CommandId::new("editor.undo"),
            Layer::Default
        ));
        assert!(km.is_empty());
    }

    #[test]
    fn keystroke_canonical_display_roundtrip() {
        assert_eq!(stroke("Shift-CMD-P").to_string(), "cmd-shift-p");
        assert_eq!(stroke("control-option-x").to_string(), "ctrl-alt-x");
        assert!(
            Keystroke::parse("cmd-cmd-p").is_err(),
            "duplicate modifiers are rejected"
        );
    }
    #[test]
    fn sequence_constructors_and_accessors() {
        let empty_err = KeySequence::new(Vec::new()).unwrap_err();
        assert_eq!(
            empty_err.to_string(),
            "invalid key sequence: sequence is empty"
        );
        assert!(std::error::Error::source(&empty_err).is_none());

        let single = KeySequence::single(stroke("cmd-p"));
        assert_eq!(single.len(), 1);
        assert!(!single.is_empty());
        assert_eq!(single.as_slice(), [stroke("cmd-p")]);
        assert_eq!(single.iter().collect::<Vec<_>>(), vec![&stroke("cmd-p")]);
        assert_eq!(KeySequence::from(stroke("cmd-p")), single);

        let chord = seq("cmd-k cmd-s");
        assert!(chord.is_prefix_of(&chord), "equal counts as a prefix");
        assert!(!chord.is_proper_prefix_of(&chord));
        assert!(!seq("cmd-s").is_prefix_of(&chord), "suffix is not a prefix");
        assert!(
            !chord.is_prefix_of(&seq("cmd-k")),
            "longer is not a prefix of shorter"
        );
        assert!(!chord.is_proper_prefix_of(&seq("cmd-k")));
    }

    #[test]
    fn context_insert_remove_and_collection() {
        let mut ctx = Context::new();
        assert!(ctx.is_empty());
        assert!(ctx.insert("editor"));
        assert!(
            !ctx.insert("editor"),
            "second insert reports already active"
        );
        assert_eq!(ctx.len(), 1);
        assert!(ctx.contains("editor"));
        assert!(!ctx.contains("finder"));
        assert!(ctx.remove("editor"));
        assert!(!ctx.remove("editor"), "second remove reports not active");
        assert!(ctx.is_empty());

        let deduped = Context::from_names(["editor", "editor", "vim-normal"]);
        assert_eq!(deduped.len(), 2);
        let collected: Context = ["editor", "finder"].into_iter().collect();
        assert_eq!(collected.len(), 2);
        assert!(collected.contains("finder"));
        let names: Vec<&str> = collected.iter().collect();
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn predicate_always_never_specificity_and_overlap_edges() {
        assert!(Predicate::Always.is_always());
        assert!(!Predicate::Never.is_always());
        assert!(!Predicate::Context("editor".into()).is_always());
        let ctx = Context::with("editor");
        assert!(Predicate::Always.evaluate(&ctx));
        assert!(!Predicate::Never.evaluate(&ctx));
        assert!(!Predicate::Never.evaluate(&Context::new()));

        assert_eq!(Predicate::Always.specificity(), 0);
        assert_eq!(Predicate::Never.specificity(), 0);
        assert_eq!(
            Predicate::Not(Box::new(Predicate::Context("editor".into()))).specificity(),
            1,
            "negation passes specificity through"
        );

        let editor = Predicate::Context("editor".into());
        let finder = Predicate::Context("finder".into());
        assert!(!Predicate::Never.overlaps(&editor));
        assert!(!editor.overlaps(&Predicate::Never));
        assert!(!Predicate::Always.overlaps(&Predicate::Never));
        assert!(Predicate::Always.overlaps(&editor));
        assert!(
            editor.overlaps(&finder),
            "distinct names assumed satisfiable"
        );
        let not_editor = Predicate::Not(Box::new(editor.clone()));
        assert!(!not_editor.overlaps(&editor));
        assert!(!editor.overlaps(&not_editor));
        assert!(not_editor.overlaps(&finder));
    }

    #[test]
    fn layer_from_str_trim_case_and_errors() {
        use std::str::FromStr as _;
        assert_eq!(Layer::from_str("default").unwrap(), Layer::Default);
        assert_eq!(Layer::from_str(" USER ").unwrap(), Layer::User);
        assert_eq!(Layer::default(), Layer::Default);
        assert!(Layer::Default < Layer::User);
        let err = Layer::from_str("project").unwrap_err();
        assert!(
            err.to_string()
                .contains("(expected \"default\" or \"user\")"),
            "{err}"
        );
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn binding_getters_and_when_error() {
        let binding = Binding::new(seq("cmd-z"), "editor.undo");
        assert_eq!(binding.sequence(), &seq("cmd-z"));
        assert_eq!(binding.command().as_str(), "editor.undo");
        assert_eq!(binding.predicate(), &Predicate::Always);
        assert_eq!(binding.layer(), Layer::Default);
        assert_eq!(binding.order(), 0, "fresh bindings have order 0");

        let refined = binding
            .with_predicate(Predicate::Context("editor".into()))
            .in_layer(Layer::User);
        assert_eq!(refined.predicate(), &Predicate::Context("editor".into()));
        assert_eq!(refined.layer(), Layer::User);

        assert!(Binding::new(seq("cmd-z"), "editor.undo")
            .when("editor &&")
            .is_err());
        let guarded = Binding::new(seq("cmd-z"), "editor.undo")
            .when("editor")
            .unwrap();
        assert_eq!(guarded.predicate().to_string(), "editor");
    }

    #[test]
    fn load_report_is_clean_reflects_conflicts() {
        assert!(LoadReport::default().is_clean());
        let dirty = LoadReport {
            added: 1,
            removed: 0,
            conflicts: vec![Conflict {
                sequence: seq("cmd-z"),
                existing_command: CommandId::new("editor.undo"),
                incoming_command: CommandId::new("editor.redo"),
                existing_layer: Layer::Default,
                incoming_layer: Layer::Default,
            }],
        };
        assert!(!dirty.is_clean());
    }

    #[test]
    fn keymap_clear_resets_counts_and_bindings() {
        let mut km = Keymap::new();
        assert!(km.is_empty());
        km.bind(Binding::new(seq("cmd-z"), "editor.undo"));
        km.bind(Binding::new(seq("cmd-k cmd-s"), "workbench.showSettings"));
        assert_eq!(km.binding_count(), 2);
        assert_eq!(km.sequence_count(), 2);
        assert!(!km.is_empty());
        km.clear();
        assert!(km.is_empty());
        assert_eq!(km.binding_count(), 0);
        assert_eq!(km.sequence_count(), 0);
        assert!(km.lookup(&seq("cmd-z")).is_empty());
        assert!(km.bindings().is_empty());
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn any_string() -> Gen<String> {
        gens::string().max_len(128)
    }

    fn no_newline_text() -> Gen<String> {
        any_string().filter(|s| !s.contains('\n'))
    }

    fn keystroke_strategy() -> Gen<Keystroke> {
        let keys = gens::constant_from(vec![
            "a", "b", "k", "s", "p", "f5", "enter", "escape", "space", "[",
        ]);
        gens::tuple((gens::bool(), gens::bool(), gens::bool(), gens::bool(), keys)).map(
            |(cmd, ctrl, alt, shift, key)| Keystroke {
                modifiers: crate::Modifiers {
                    cmd,
                    ctrl,
                    alt,
                    shift,
                },
                key: key.to_string(),
            },
        )
    }

    /// Display -> parse is the identity on canonical keystrokes.
    #[test]
    fn keystroke_display_parse_roundtrip() {
        property(keystroke_strategy(), |_cx, k: Keystroke| {
            let parsed = Keystroke::parse(&k.to_string()).unwrap();
            prop_assert_eq!(parsed, k);
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Arbitrary text never panics the sequence parser, and anything
    /// that parses round-trips through Display.
    #[test]
    fn sequence_parse_never_panics_and_roundtrips() {
        property(no_newline_text(), |_cx, s: String| {
            if let Ok(seq) = KeySequence::parse(&s) {
                let reparsed = KeySequence::parse(&seq.to_string()).unwrap();
                prop_assert_eq!(&reparsed, &seq);
                prop_assert!(!seq.is_empty());
                prop_assert!(seq.len() <= MAX_SEQUENCE_LEN);
            }
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Arbitrary text never panics the predicate parser; parsed
    /// predicates round-trip through Display and evaluate stably.
    #[test]
    fn predicate_parse_never_panics_and_roundtrips() {
        property(any_string(), |_cx, s: String| {
            if let Ok(p) = Predicate::parse(&s) {
                let reparsed = Predicate::parse(&p.to_string()).unwrap();
                prop_assert_eq!(&reparsed, &p);
                let ctx = Context::from_names(["editor", "a", "b"]);
                prop_assert_eq!(p.evaluate(&ctx), p.evaluate(&ctx));
            }
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Arbitrary JSON-ish text never panics the loader, and the
    /// added/removed accounting stays consistent with the keymap.
    #[test]
    fn json_load_never_panics() {
        property(any_string(), |_cx, s: String| {
            let mut km = Keymap::new();
            if let Ok(report) = km.load_user_json(&s) {
                prop_assert_eq!(km.binding_count() + report.removed, report.added);
            } else {
                prop_assert_eq!(km.binding_count(), 0, "failed loads are atomic");
            }
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Random stroke streams keep the dispatcher invariant: the
    /// pending strokes are always a proper prefix of some binding.
    #[test]
    fn dispatcher_pending_is_always_a_prefix() {
        property(
            gens::vec(keystroke_strategy(), 0..40),
            |_cx, strokes: Vec<Keystroke>| {
                let mut km = Keymap::new();
                km.bind(Binding::new(
                    KeySequence::parse("cmd-k cmd-s").unwrap(),
                    "chord.one",
                ));
                km.bind(Binding::new(
                    KeySequence::parse("cmd-k cmd-s cmd-p").unwrap(),
                    "chord.two",
                ));
                km.bind(Binding::new(
                    KeySequence::parse("cmd-shift-p").unwrap(),
                    "palette",
                ));
                let sequences: Vec<KeySequence> =
                    km.bindings().iter().map(|b| b.sequence().clone()).collect();
                let ctx = Context::new();
                let mut d = km.dispatcher();
                let t0 = Instant::now();
                for (i, stroke) in strokes.iter().enumerate() {
                    let _ = d.dispatch_at(stroke, &ctx, t0 + Duration::from_millis(i as u64));
                    if !d.pending().is_empty() {
                        let pending = KeySequence::new(d.pending().to_vec()).unwrap();
                        prop_assert!(
                            sequences.iter().any(|s| pending.is_proper_prefix_of(s)),
                            "pending {:?} is not a prefix of any binding",
                            pending
                        );
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
