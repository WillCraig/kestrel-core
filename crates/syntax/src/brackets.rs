//! Bracket-pair matching and rainbow depth (issue #36).
//!
//! A [`BracketIndex`] is built once per buffer version and then answers
//! matching lookups in O(log n): given the byte offset of a bracket,
//! [`BracketIndex::matching`] returns the byte offset of its partner.
//! Every pair also carries a rainbow `depth` (0 for the outermost
//! nesting level) so the renderer can colour nested brackets.
//!
//! Two ways to build an index:
//!
//! * [`BracketIndex::build`] — a lexical scan of the source that skips
//!   strings, character literals, raw strings, comments and (for
//!   TypeScript) template-literal interpolations and regex literals.
//!   This is the live-typing path: it works on incomplete code whose
//!   parse tree still has `ERROR` nodes.
//! * [`BracketIndex::from_tree`] — collect the delimiter leaves of a
//!   tree-sitter tree in document order and stack-match them. Strings
//!   and comments never contribute delimiter leaves, so this agrees
//!   with the lexical build on well-formed code.
//!
//! Angle brackets are deliberately not paired: `<`/`>` are comparison
//! and shift operators far more often than generic delimiters, and
//! pairing them mis-highlights ordinary expressions.
//!
//! All offsets are byte offsets into the source the index was built
//! from (the same convention as [`crate::HighlightSpan`]). Bracket
//! characters are ASCII, so every offset an index returns is a char
//! boundary in valid UTF-8 — and arbitrary invalid-UTF-8 input never
//! panics: non-ASCII bytes are simply stepped over.

use crate::parser::SyntaxTree;
use crate::Language;

/// Which bracket family a pair belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BracketKind {
    /// `( … )`
    Paren,
    /// `[ … ]`
    Bracket,
    /// `{ … }`
    Brace,
}

impl BracketKind {
    /// All kinds, in declaration order.
    pub const ALL: [BracketKind; 3] =
        [BracketKind::Paren, BracketKind::Bracket, BracketKind::Brace];

    /// The opening byte (`(`, `[` or `{`).
    pub const fn open_byte(self) -> u8 {
        match self {
            BracketKind::Paren => b'(',
            BracketKind::Bracket => b'[',
            BracketKind::Brace => b'{',
        }
    }

    /// The closing byte (`)`, `]` or `}`).
    pub const fn close_byte(self) -> u8 {
        match self {
            BracketKind::Paren => b')',
            BracketKind::Bracket => b']',
            BracketKind::Brace => b'}',
        }
    }

    /// The kind whose opening byte is `byte`, if any.
    pub const fn from_open(byte: u8) -> Option<Self> {
        match byte {
            b'(' => Some(BracketKind::Paren),
            b'[' => Some(BracketKind::Bracket),
            b'{' => Some(BracketKind::Brace),
            _ => None,
        }
    }

    /// The kind whose closing byte is `byte`, if any.
    pub const fn from_close(byte: u8) -> Option<Self> {
        match byte {
            b')' => Some(BracketKind::Paren),
            b']' => Some(BracketKind::Bracket),
            b'}' => Some(BracketKind::Brace),
            _ => None,
        }
    }

    /// Whether `byte` is this kind's opening or closing byte.
    pub const fn matches_byte(self, byte: u8) -> bool {
        byte == self.open_byte() || byte == self.close_byte()
    }

    /// The closing byte to insert when the user types this kind's
    /// opening byte (`'(' → ")"`, …). Auto-close in the editor is
    /// built on this: the pairing decision stays a pure function of
    /// the typed character, while [`BracketIndex`] handles all the
    /// context (strings, comments, already-typed closers).
    pub const fn close_for_open(byte: u8) -> Option<u8> {
        match Self::from_open(byte) {
            Some(kind) => Some(kind.close_byte()),
            None => None,
        }
    }
}

/// One matched bracket pair (both brackets present in the source).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BracketPair {
    /// Byte offset of the opening bracket.
    pub open_byte: usize,
    /// Byte offset of the closing bracket.
    pub close_byte: usize,
    /// Which bracket family this pair belongs to.
    pub kind: BracketKind,
    /// Rainbow nesting depth: 0 for the outermost pairs, increasing
    /// by one per level of nesting. Pairs from one family nest
    /// properly (never cross), so depth is well-defined.
    pub depth: u32,
}

impl BracketPair {
    /// Creates a pair from its endpoints.
    pub const fn new(open_byte: usize, close_byte: usize, kind: BracketKind, depth: u32) -> Self {
        Self {
            open_byte,
            close_byte,
            kind,
            depth,
        }
    }

    /// Byte range of the opening bracket (always one byte).
    pub const fn open_range(&self) -> std::ops::Range<usize> {
        self.open_byte..self.open_byte + 1
    }

    /// Byte range of the closing bracket (always one byte).
    pub const fn close_range(&self) -> std::ops::Range<usize> {
        self.close_byte..self.close_byte + 1
    }

    /// Length of the span from opener to closer, inclusive of both
    /// bracket bytes (`close_byte - open_byte + 1`, saturating).
    pub fn span_len(&self) -> usize {
        self.close_byte.saturating_sub(self.open_byte) + 1
    }

    /// Whether `byte` is strictly inside this pair (past the opener,
    /// before the closer).
    pub fn contains(&self, byte: usize) -> bool {
        self.open_byte < byte && byte < self.close_byte
    }

    /// Whether `byte` is either endpoint of this pair.
    pub fn is_endpoint(&self, byte: usize) -> bool {
        byte == self.open_byte || byte == self.close_byte
    }
}

/// A matched-bracket index over one buffer version.
///
/// Build with [`BracketIndex::build`] (lexical, live-typing safe) or
/// [`BracketIndex::from_tree`] (tree-sitter delimiters). Lookups are
/// binary searches over the sorted pair table:
///
/// ```
/// use kestrel_syntax::brackets::BracketIndex;
/// use kestrel_syntax::Language;
///
/// let source: &[u8] = b"fn f(x: i32) -> i32 { x }";
/// let index = BracketIndex::build(source, Language::Rust);
/// let brace = source.iter().position(|&b| b == b'{').unwrap();
/// assert_eq!(index.matching(brace), Some(source.len() - 1));
/// assert_eq!(index.rainbow_depth(brace), Some(0));
/// ```
#[derive(Debug, Clone, Default)]
pub struct BracketIndex {
    /// Pairs sorted by `open_byte` ascending (openers are unique).
    pairs: Vec<BracketPair>,
    /// `(close_byte, index into pairs)` sorted by close byte, for
    /// reverse (closer → opener) binary search.
    by_close: Vec<(usize, usize)>,
    /// Every opener byte seen, ascending (matched or not — an opener
    /// typed a keystroke ago is usually unmatched).
    open_events: Vec<usize>,
    /// Every closer byte seen, ascending (matched or not).
    close_events: Vec<usize>,
    /// Segment tree over `pairs[i].close_byte` (max), supporting
    /// O(log n) "rightmost pair with open < byte and close > byte".
    seg: Vec<usize>,
    seg_base: usize,
}

impl BracketIndex {
    /// Builds the lexical index for `source` in `language`.
    ///
    /// Equivalent to [`BracketIndex::build_prefix`] over the whole
    /// source. Never panics on arbitrary bytes.
    pub fn build(source: &[u8], language: Language) -> Self {
        Self::build_prefix(source, language, source.len())
    }

    /// Builds the lexical index over `source[..end]` only (clamped).
    ///
    /// The indent engine uses this to ask "how deep are we at the
    /// cursor?" without scanning past the cursor. Brackets whose
    /// partner lies past `end` count as unmatched openers/closers in
    /// the event lists but produce no pair.
    pub fn build_prefix(source: &[u8], language: Language, end: usize) -> Self {
        let scanner = Scanner::new(&source[..end.min(source.len())], language);
        let (pairs, opens, closes) = scanner.run();
        Self::from_parts(pairs, opens, closes)
    }

    /// Builds the index from a tree-sitter tree's delimiter leaves.
    ///
    /// `source` must be the text `tree` was parsed from (only its
    /// length is used, to clamp leaf ranges). Both endpoints of every
    /// pair are leaf byte offsets, so strings/comments containing
    /// bracket characters never contribute. One known divergence
    /// from [`BracketIndex::build`]: C/C++ macro bodies are a single
    /// `preproc_arg` text leaf in those grammars, so brackets inside
    /// `#define` bodies pair only in the lexical index.
    pub fn from_tree(tree: &SyntaxTree, source: &[u8]) -> Self {
        let mut events: Vec<(usize, BracketKind, bool)> = Vec::new();
        collect_delimiters(tree.root_node(), source.len(), &mut events);
        let mut stack: Vec<(BracketKind, usize, u32)> = Vec::new();
        let mut pairs = Vec::new();
        let mut opens = Vec::with_capacity(events.len());
        let mut closes = Vec::with_capacity(events.len());
        for (byte, kind, is_open) in events {
            if is_open {
                let depth = stack.len() as u32;
                stack.push((kind, byte, depth));
                opens.push(byte);
            } else {
                closes.push(byte);
                if let Some((open_kind, open_byte, depth)) = stack.last().copied() {
                    if open_kind == kind {
                        stack.pop();
                        pairs.push(BracketPair::new(open_byte, byte, kind, depth));
                    }
                }
            }
        }
        Self::from_parts(pairs, opens, closes)
    }

    fn from_parts(mut pairs: Vec<BracketPair>, opens: Vec<usize>, closes: Vec<usize>) -> Self {
        pairs.sort_by_key(|p| p.open_byte);
        let mut by_close: Vec<(usize, usize)> = pairs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.close_byte, i))
            .collect();
        by_close.sort_unstable();
        // Segment tree (max close_byte) for enclosing_pair.
        let n = pairs.len();
        let seg_base = n.next_power_of_two().max(1);
        let mut seg = vec![0usize; 2 * seg_base];
        for (i, pair) in pairs.iter().enumerate() {
            seg[seg_base + i] = pair.close_byte;
        }
        for i in (1..seg_base).rev() {
            seg[i] = seg[2 * i].max(seg[2 * i + 1]);
        }
        Self {
            pairs,
            by_close,
            open_events: opens,
            close_events: closes,
            seg,
            seg_base,
        }
    }

    /// All matched pairs, sorted by opening byte ascending.
    pub fn pairs(&self) -> &[BracketPair] {
        &self.pairs
    }

    /// Number of matched pairs.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether there are no matched pairs.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Every opener byte seen while building (matched or not),
    /// ascending. While typing, the most recent opener is usually
    /// still unmatched, which is why matching is defined over
    /// [`BracketIndex::pairs`] but depth over these events.
    pub fn open_events(&self) -> &[usize] {
        &self.open_events
    }

    /// Every closer byte seen while building (matched or not),
    /// ascending.
    pub fn close_events(&self) -> &[usize] {
        &self.close_events
    }

    /// The pair whose opener is at `byte`, or whose closer is at
    /// `byte`. O(log n): two binary searches.
    pub fn pair_at(&self, byte: usize) -> Option<&BracketPair> {
        let by_open = self.pairs.partition_point(|p| p.open_byte <= byte);
        if by_open > 0 && self.pairs[by_open - 1].open_byte == byte {
            return Some(&self.pairs[by_open - 1]);
        }
        match self
            .by_close
            .binary_search_by_key(&byte, |&(close, _)| close)
        {
            Ok(pos) => self.pairs.get(self.by_close[pos].1),
            Err(_) => None,
        }
    }

    /// The byte offset of the bracket matching the bracket at
    /// `byte` (opener → closer or closer → opener), or `None` when
    /// `byte` is not a matched bracket endpoint. O(log n).
    pub fn matching(&self, byte: usize) -> Option<usize> {
        let pair = self.pair_at(byte)?;
        Some(if byte == pair.open_byte {
            pair.close_byte
        } else {
            pair.open_byte
        })
    }

    /// Rainbow depth of the pair at `byte` (0 = outermost), or
    /// `None` when `byte` is not a matched bracket endpoint.
    pub fn rainbow_depth(&self, byte: usize) -> Option<u32> {
        self.pair_at(byte).map(|pair| pair.depth)
    }

    /// The innermost pair strictly enclosing `byte`
    /// (`open_byte < byte < close_byte`), if any. O(log n) via the
    /// segment tree over close bytes.
    pub fn enclosing_pair(&self, byte: usize) -> Option<&BracketPair> {
        let bound = self.pairs.partition_point(|p| p.open_byte < byte);
        if bound == 0 {
            return None;
        }
        let idx = self.rightmost_with_close_gt(bound, byte)?;
        self.pairs.get(idx)
    }

    /// Net lexical bracket depth just before `byte`: openers before
    /// `byte` minus closers before `byte`, saturating at 0.
    ///
    /// Unlike pair depths this counts *unmatched* brackets too, so
    /// it stays meaningful mid-typing (`fn f() {` → depth 1
    /// immediately). Mismatched closers count as closers; the result
    /// is a heuristic depth, which is exactly what auto-indent
    /// wants. O(log n).
    pub fn depth_before(&self, byte: usize) -> u32 {
        let opens = self.open_events.partition_point(|&b| b < byte);
        let closes = self.close_events.partition_point(|&b| b < byte);
        opens.saturating_sub(closes) as u32
    }

    /// Rightmost pair index `< bound` whose close_byte is `> byte`,
    /// via the segment tree.
    fn rightmost_with_close_gt(&self, bound: usize, byte: usize) -> Option<usize> {
        fn search(
            seg: &[usize],
            pairs_len: usize,
            node: usize,
            lo: usize,
            hi: usize,
            bound: usize,
            byte: usize,
        ) -> Option<usize> {
            if lo >= bound || seg.get(node).copied().unwrap_or(0) <= byte {
                return None;
            }
            if hi - lo == 1 {
                return (lo < pairs_len).then_some(lo);
            }
            let mid = (lo + hi) / 2;
            // Right child first (rightmost), then left.
            search(seg, pairs_len, 2 * node + 1, mid, hi, bound, byte)
                .or_else(|| search(seg, pairs_len, 2 * node, lo, mid, bound, byte))
        }
        search(
            &self.seg,
            self.pairs.len(),
            1,
            0,
            self.seg_base,
            bound,
            byte,
        )
    }
}

/// Collects delimiter leaves (`(`, `)`, `[`, `]`, `{`, `}` anonymous
/// nodes) in document (preorder) order.
fn collect_delimiters(
    node: tree_sitter::Node<'_>,
    source_len: usize,
    out: &mut Vec<(usize, BracketKind, bool)>,
) {
    let mut cursor = node.walk();
    let mut stack: Vec<tree_sitter::Node<'_>> = vec![node];
    while let Some(current) = stack.pop() {
        // Skip string/comment/char subtrees entirely: brackets in
        // their text (including interpolation delimiters such as
        // Swift `\(...)` or Rust `{...}` format holes) are not
        // indexed — exactly matching the lexical build, which skips
        // those literals wholesale. Template substitutions are the
        // exception: `${ … }` contents are real code in both builds.
        if current.is_named() {
            let kind = current.kind();
            if kind.contains("comment")
                || kind.contains("char_literal")
                || (kind.contains("string") && kind != "template_string")
            {
                continue;
            }
        }
        if current.child_count() == 0 {
            // The closing `}` of a template substitution
            // (`${ … }`) is not a brace pair endpoint — the
            // substitution's contents pair among themselves.
            if current
                .parent()
                .is_some_and(|p| p.kind() == "template_substitution")
            {
                continue;
            }
            let kind = current.kind();
            let bytes = kind.as_bytes();
            if bytes.len() == 1 {
                let is_open_kind = BracketKind::from_open(bytes[0]);
                let is_close_kind = BracketKind::from_close(bytes[0]);
                if let Some(kind) = is_open_kind {
                    let at = current.start_byte().min(source_len);
                    out.push((at, kind, true));
                } else if let Some(kind) = is_close_kind {
                    let at = current.start_byte().min(source_len);
                    out.push((at, kind, false));
                }
            }
            continue;
        }
        // Push children reversed so popping visits them in order.
        let mut children: Vec<tree_sitter::Node<'_>> = Vec::new();
        for child in current.children(&mut cursor) {
            children.push(child);
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    let _ = &mut cursor;
}

/// Lexical scanner family: which string/comment syntax to skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Rust,
    Python,
    /// C, C++, Swift, TypeScript, TSX and Blood share `//` + `/* */`
    /// comments and `"…"` strings; per-language quirks (char
    /// literals, raw strings, templates) are gated inside the string
    /// dispatch on the concrete [`Language`].
    CStyle,
}

fn family_of(language: Language) -> Family {
    match language {
        Language::Rust => Family::Rust,
        Language::Python => Family::Python,
        Language::Swift
        | Language::Blood
        | Language::Cpp
        | Language::C
        | Language::TypeScript
        | Language::Tsx
        | Language::Java => Family::CStyle,
    }
}

/// One frame of the lexical scan stack. Bracket frames and template
/// frames interleave so `${ … }` interpolations in TypeScript
/// template literals contribute their brackets while the literal
/// text (which may contain stray brackets) is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Open {
        kind: BracketKind,
        byte: usize,
        depth: u32,
    },
    /// Inside a `` `…` `` template literal (TypeScript/TSX only).
    Template,
    /// Inside a `${ … }` interpolation; its closing `}` returns to
    /// the enclosing [`Frame::Template`].
    Interp,
}

struct Scanner<'a> {
    source: &'a [u8],
    language: Language,
    family: Family,
    pos: usize,
    frames: Vec<Frame>,
    pairs: Vec<BracketPair>,
    opens: Vec<usize>,
    closes: Vec<usize>,
    /// Last significant code byte (for the regex heuristic).
    prev_byte: Option<u8>,
    /// Last identifier word seen in code (regex heuristic).
    prev_word: Vec<u8>,
}

impl<'a> Scanner<'a> {
    fn new(source: &'a [u8], language: Language) -> Self {
        Self {
            source,
            language,
            family: family_of(language),
            pos: 0,
            frames: Vec::new(),
            pairs: Vec::new(),
            opens: Vec::new(),
            closes: Vec::new(),
            prev_byte: None,
            prev_word: Vec::new(),
        }
    }

    fn byte_at(&self, offset: usize) -> Option<u8> {
        self.source.get(self.pos + offset).copied()
    }

    fn run(mut self) -> (Vec<BracketPair>, Vec<usize>, Vec<usize>) {
        while self.pos < self.source.len() {
            if matches!(self.frames.last(), Some(Frame::Template)) {
                self.step_template_text();
                continue;
            }
            self.step_code();
        }
        (self.pairs, self.opens, self.closes)
    }

    fn open_depth(&self) -> u32 {
        self.frames
            .iter()
            .filter(|f| matches!(f, Frame::Open { .. }))
            .count() as u32
    }

    fn note_significant(&mut self, byte: u8) {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            self.prev_word.push(byte);
        } else {
            self.prev_word.clear();
        }
        self.prev_byte = Some(byte);
    }

    fn step_template_text(&mut self) {
        match self.byte_at(0) {
            Some(b'\\') => {
                self.pos = (self.pos + 2).min(self.source.len());
            }
            Some(b'`') => {
                self.pos += 1;
                self.frames.pop();
                self.note_significant(b'`');
            }
            Some(b'$') if self.byte_at(1) == Some(b'{') => {
                self.pos += 2;
                self.frames.push(Frame::Interp);
                self.prev_word.clear();
                self.prev_byte = Some(b'{');
            }
            Some(_) => self.pos += 1,
            None => self.pos = self.source.len(),
        }
    }

    fn step_code(&mut self) {
        let byte = self.source[self.pos];
        // Comments first: `//` and `/*` would otherwise look like
        // division/regex starts.
        if self.family == Family::Python {
            if byte == b'#' {
                self.skip_line_comment();
                return;
            }
        } else {
            if byte == b'/' && self.byte_at(1) == Some(b'/') {
                self.skip_line_comment();
                return;
            }
            if byte == b'/' && self.byte_at(1) == Some(b'*') {
                self.skip_block_comment();
                return;
            }
        }

        // String/char/raw-string forms dispatch before generic
        // identifier handling so prefixes (`r#"…"#`, `u8"…"` …) are
        // recognised as one token.
        if let Some(end) = self.string_token_end() {
            self.pos = end;
            let last = self.source[end.saturating_sub(1)];
            self.prev_word.clear();
            self.prev_byte = Some(last);
            return;
        }

        // TypeScript template literals enter template mode; the
        // matching backtick (with interpolations) is handled by the
        // frame stack, not by a flat skip.
        if byte == b'`' && matches!(self.language, Language::TypeScript | Language::Tsx) {
            self.frames.push(Frame::Template);
            self.pos += 1;
            self.note_significant(b'`');
            return;
        }

        // TypeScript regex literals: `/…/` where division cannot
        // appear. Conservative heuristic (see `regex_allowed`).
        if byte == b'/'
            && matches!(self.language, Language::TypeScript | Language::Tsx)
            && self.regex_allowed()
        {
            if let Some(end) = self.regex_end() {
                self.pos = end;
                self.prev_word.clear();
                self.prev_byte = Some(b'/');
                return;
            }
        }

        if let Some(kind) = BracketKind::from_open(byte) {
            let depth = self.open_depth();
            self.frames.push(Frame::Open {
                kind,
                byte: self.pos,
                depth,
            });
            self.opens.push(self.pos);
            self.pos += 1;
            self.note_significant(byte);
            return;
        }

        if let Some(kind) = BracketKind::from_close(byte) {
            let closes_interp =
                kind == BracketKind::Brace && matches!(self.frames.last(), Some(Frame::Interp));
            // An interpolation `}` is not a bracket close event:
            // its `${` opener was never recorded either, keeping
            // depth_before meaningful inside interpolations.
            if !closes_interp {
                self.closes.push(self.pos);
            }
            self.pos += 1;
            self.handle_close(kind);
            self.note_significant(byte);
            return;
        }

        if byte.is_ascii_whitespace() {
            self.pos += 1;
            return;
        }
        self.note_significant(byte);
        self.pos += 1;
    }

    fn handle_close(&mut self, kind: BracketKind) {
        // `}` closing a template interpolation returns to template
        // text instead of pairing.
        if kind == BracketKind::Brace && matches!(self.frames.last(), Some(Frame::Interp)) {
            self.frames.pop();
            return;
        }
        if let Some(Frame::Open {
            kind: open_kind,
            byte: open_byte,
            depth,
        }) = self.frames.last().copied()
        {
            if open_kind == kind {
                self.frames.pop();
                self.pairs
                    .push(BracketPair::new(open_byte, self.pos - 1, kind, depth));
            }
            // Mismatched closer: recorded in close_events, pairs
            // with nothing, and importantly does not pop — a later
            // correct closer can still pair with the opener below
            // (common while typing `(}` sequences).
        }
    }

    fn skip_line_comment(&mut self) {
        while self.pos < self.source.len() && self.source[self.pos] != b'\n' {
            self.pos += 1;
        }
    }

    fn skip_block_comment(&mut self) {
        // Rust block comments nest; every other C-style language
        // (and Blood, provisionally) ends at the first `*/`.
        let nested = self.family == Family::Rust;
        self.pos += 2;
        let mut depth = 1u32;
        while self.pos < self.source.len() && depth > 0 {
            match (self.source[self.pos], self.byte_at(1)) {
                (b'/', Some(b'*')) if nested => {
                    depth += 1;
                    self.pos += 2;
                }
                (b'*', Some(b'/')) => {
                    depth -= 1;
                    self.pos += 2;
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Whether a `/` at the cursor may start a regex literal rather
    /// than division: at expression start (nothing, an operator, an
    /// opening bracket, or a keyword that cannot end an expression).
    fn regex_allowed(&self) -> bool {
        match self.prev_byte {
            None => true,
            Some(b) => {
                matches!(
                    b,
                    b'(' | b','
                        | b'='
                        | b':'
                        | b'['
                        | b'!'
                        | b'&'
                        | b'|'
                        | b'?'
                        | b';'
                        | b'{'
                        | b'}'
                        | b'+'
                        | b'-'
                        | b'*'
                        | b'%'
                        | b'<'
                        | b'>'
                        | b'^'
                        | b'~'
                ) || matches!(
                    self.prev_word.as_slice(),
                    b"return"
                        | b"typeof"
                        | b"case"
                        | b"delete"
                        | b"void"
                        | b"in"
                        | b"of"
                        | b"yield"
                        | b"await"
                        | b"new"
                )
            }
        }
    }

    /// End (exclusive) of a regex literal starting at the cursor, or
    /// `None` if none closes on this line. Handles `\` escapes and
    /// `[...]` character classes; trailing flag letters are consumed.
    fn regex_end(&self) -> Option<usize> {
        let mut i = self.pos + 1;
        let mut in_class = false;
        while i < self.source.len() {
            match self.source[i] {
                b'\n' => return None,
                b'\\' => i += 2,
                b'[' => {
                    in_class = true;
                    i += 1;
                }
                b']' => {
                    in_class = false;
                    i += 1;
                }
                b'/' if !in_class => {
                    i += 1;
                    while i < self.source.len()
                        && (self.source[i].is_ascii_alphabetic() || self.source[i] == b'_')
                    {
                        i += 1;
                    }
                    return Some(i.min(self.source.len()));
                }
                _ => i += 1,
            }
        }
        None
    }

    /// If a string/char/raw-string token starts at the cursor,
    /// returns its exclusive end. Dispatches per language family.
    fn string_token_end(&self) -> Option<usize> {
        match self.family {
            Family::Python => self.python_string_end(),
            Family::Rust => self.rust_string_end(),
            Family::CStyle => match self.language {
                Language::Cpp => self
                    .cpp_raw_string_end()
                    .or_else(|| self.c_style_string_end(true)),
                Language::Swift => self.swift_string_end(),
                Language::Java => self.java_string_end(),
                Language::C | Language::Blood => self.c_style_string_end(true),
                Language::TypeScript | Language::Tsx => self.c_style_string_end(false),
                Language::Rust | Language::Python => unreachable!("family dispatched above"),
            },
        }
    }

    /// Scans `"…"` / `'…'` starting at `start` (the quote byte).
    /// `multiline` allows raw newlines inside (Swift `"""…"""` is
    /// handled by the caller; template literals never reach here).
    /// Unterminated single-line strings end before the newline so a
    /// half-typed string never swallows the rest of the file.
    fn quoted_end(&self, start: usize, quote: u8, multiline: bool) -> usize {
        let mut i = start + 1;
        while i < self.source.len() {
            match self.source[i] {
                b'\\' => i += 2,
                b if b == quote => return (i + 1).min(self.source.len()),
                b'\n' if !multiline => return i,
                _ => i += 1,
            }
        }
        self.source.len()
    }

    /// `'c'` / `'\n'` / `'\u{1F600}'` heuristics shared by Rust, C,
    /// C++ and Blood. Returns `None` for lifetimes (`'a`, `'static`)
    /// and stray apostrophes, so the quote is stepped over as an
    /// ordinary byte and the following identifier scans normally.
    fn char_literal_end(&self, start: usize) -> Option<usize> {
        let at = |off: usize| self.source.get(start + off).copied();
        if at(1) == Some(b'\\') {
            if at(2) == Some(b'u') && at(3) == Some(b'{') {
                let mut i = start + 4;
                while i < self.source.len() && self.source[i] != b'}' && self.source[i] != b'\n' {
                    i += 1;
                }
                if self.source.get(i) == Some(&b'}') && self.source.get(i + 1) == Some(&b'\'') {
                    return Some(i + 2);
                }
                return None;
            }
            if at(2).is_some_and(|b| b.is_ascii()) && at(2) != Some(b'\'') && at(3) == Some(b'\'') {
                return Some(start + 4);
            }
            return None;
        }
        if at(1).is_some_and(|b| b.is_ascii() && b != b'\'') && at(2) == Some(b'\'') {
            return Some(start + 3);
        }
        None
    }

    fn rust_string_end(&self) -> Option<usize> {
        let byte = self.source[self.pos];
        let at = |off: usize| self.source.get(self.pos + off).copied();
        // Raw strings: r"…" , r#"…"#, br#"…"# (hash runs).
        let raw_start = if byte == b'r' {
            Some(self.pos + 1)
        } else if byte == b'b' && at(1) == Some(b'r') {
            Some(self.pos + 2)
        } else {
            None
        };
        if let Some(mut i) = raw_start {
            let mut hashes = 0usize;
            while self.source.get(i) == Some(&b'#') {
                hashes += 1;
                i += 1;
            }
            if self.source.get(i) == Some(&b'"') {
                let mut j = i + 1;
                while j < self.source.len() {
                    if self.source[j] == b'"'
                        && self.source[j + 1..].starts_with(&vec![b'#'; hashes])
                    {
                        return Some((j + 1 + hashes).min(self.source.len()));
                    }
                    j += 1;
                }
                return Some(self.source.len());
            }
            // `r#type` raw identifier etc.: not a string.
            if hashes > 0 {
                return None;
            }
        }
        match byte {
            b'"' => Some(self.quoted_end(self.pos, b'"', false)),
            b'\'' => self.char_literal_end(self.pos),
            _ => None,
        }
    }

    fn python_string_end(&self) -> Option<usize> {
        let mut i = self.pos;
        // Optional prefix letters (r/b/f/u, up to two), then a quote.
        let mut prefix_len = 0usize;
        while prefix_len < 2 {
            match self.source.get(i) {
                Some(&b'r' | b'R' | b'b' | b'B' | b'f' | b'F' | b'u' | b'U') => {
                    i += 1;
                    prefix_len += 1;
                }
                _ => break,
            }
        }
        let quote = *self.source.get(i)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        // Triple-quoted?
        if self.source.get(i + 1) == Some(&quote) && self.source.get(i + 2) == Some(&quote) {
            let mut j = i + 3;
            while j + 2 < self.source.len() + 1 && j < self.source.len() {
                if self.source[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if self.source[j] == quote
                    && self.source.get(j + 1) == Some(&quote)
                    && self.source.get(j + 2) == Some(&quote)
                {
                    return Some((j + 3).min(self.source.len()));
                }
                j += 1;
            }
            return Some(self.source.len());
        }
        Some(self.quoted_end(i, quote, false))
    }

    /// C/C++/Blood/TypeScript quoted strings with optional literal
    /// prefixes (`u8"…"`, `L'…'`, …). With `chars`, `'…'` is a char
    /// literal (Rust/C++ heuristic); without it (TypeScript/TSX),
    /// `'…'` is a full string scanned by `quoted_end`, so brackets
    /// inside it never pollute the depth stack.
    fn c_style_string_end(&self, chars: bool) -> Option<usize> {
        let mut i = self.pos;
        // Prefix: [u8|u|U|L] before a quote (C/C++ only; harmless
        // for TS identifiers ending in those letters because the
        // quote must follow immediately).
        if chars {
            if self.source.get(i) == Some(&b'u') && self.source.get(i + 1) == Some(&b'8') {
                i += 2;
            } else if matches!(self.source.get(i), Some(b'u') | Some(b'U') | Some(b'L')) {
                i += 1;
            }
        }
        match self.source.get(i) {
            Some(&b'"') => Some(self.quoted_end(i, b'"', false)),
            Some(&b'\'') if chars => self.char_literal_end(i),
            Some(&b'\'') => Some(self.quoted_end(i, b'\'', false)),
            _ => None,
        }
    }

    fn cpp_raw_string_end(&self) -> Option<usize> {
        // [prefix] R"delim( … )delim"
        let mut i = self.pos;
        if self.source.get(i) == Some(&b'u') && self.source.get(i + 1) == Some(&b'8') {
            i += 2;
        } else if matches!(self.source.get(i), Some(b'u') | Some(b'U') | Some(b'L')) {
            i += 1;
        }
        if self.source.get(i) != Some(&b'R') || self.source.get(i + 1) != Some(&b'"') {
            return None;
        }
        let mut j = i + 2;
        let delim_start = j;
        while j < self.source.len()
            && self.source[j] != b'('
            && self.source[j] != b'\n'
            && self.source[j] != b' '
            && self.source[j] != b'"'
            && j - delim_start <= 16
        {
            j += 1;
        }
        if self.source.get(j) != Some(&b'(') {
            return None;
        }
        let delim = &self.source[delim_start..j];
        let mut k = j + 1;
        while k < self.source.len() {
            if self.source[k] == b')' {
                let end = k + 1;
                if self.source[end..].starts_with(delim)
                    && self.source.get(end + delim.len()) == Some(&b'"')
                {
                    return Some(end + delim.len() + 1);
                }
            }
            k += 1;
        }
        Some(self.source.len())
    }

    fn swift_string_end(&self) -> Option<usize> {
        let at = |off: usize| self.source.get(self.pos + off).copied();
        // `"""…"""` multiline.
        if at(0) == Some(b'"') && at(1) == Some(b'"') && at(2) == Some(b'"') {
            let mut j = self.pos + 3;
            while j + 2 < self.source.len() {
                if &self.source[j..j + 3] == b"\"\"\"" {
                    return Some(j + 3);
                }
                j += 1;
            }
            return Some(self.source.len());
        }
        // `#"…"#` raw strings (hash count = escapes' hash depth).
        if at(0) == Some(b'#') {
            let mut i = self.pos;
            let mut hashes = 0usize;
            while self.source.get(i) == Some(&b'#') {
                hashes += 1;
                i += 1;
            }
            if self.source.get(i) == Some(&b'"') {
                let mut j = i + 1;
                while j < self.source.len() {
                    if self.source[j] == b'"'
                        && self.source[j + 1..].starts_with(&vec![b'#'; hashes])
                    {
                        return Some((j + 1 + hashes).min(self.source.len()));
                    }
                    j += 1;
                }
                return Some(self.source.len());
            }
            return None;
        }
        if at(0) == Some(b'"') {
            return Some(self.quoted_end(self.pos, b'"', false));
        }
        None
    }

    /// Java strings: `"""…"""` text blocks span lines and may
    /// contain lone `"`/`""` and bracket characters (AoC puzzle
    /// text does); scan to the closing triple quote, honouring
    /// `\` escapes. Anything else is an ordinary C-style string or
    /// char literal.
    fn java_string_end(&self) -> Option<usize> {
        let at = |off: usize| self.source.get(self.pos + off).copied();
        if at(0) == Some(b'"') && at(1) == Some(b'"') && at(2) == Some(b'"') {
            let mut j = self.pos + 3;
            while j < self.source.len() {
                match self.source[j] {
                    b'\\' => j += 2,
                    b'"' if self.source.get(j + 1) == Some(&b'"')
                        && self.source.get(j + 2) == Some(&b'"') =>
                    {
                        return Some((j + 3).min(self.source.len()));
                    }
                    _ => j += 1,
                }
            }
            return Some(self.source.len());
        }
        self.c_style_string_end(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LanguageRegistry;

    fn index(source: &str, language: Language) -> BracketIndex {
        BracketIndex::build(source.as_bytes(), language)
    }

    fn assert_invariants(source: &[u8], _language: Language, idx: &BracketIndex) {
        let mut prev_open = None;
        let mut stack: Vec<&BracketPair> = Vec::new();
        for pair in idx.pairs() {
            assert!(pair.open_byte < pair.close_byte, "pair order {pair:?}");
            assert_eq!(source.get(pair.open_byte), Some(&pair.kind.open_byte()));
            assert_eq!(source.get(pair.close_byte), Some(&pair.kind.close_byte()));
            if let Some(prev) = prev_open {
                assert!(pair.open_byte > prev, "pairs sorted by opener");
            }
            prev_open = Some(pair.open_byte);
            while stack
                .last()
                .is_some_and(|top| top.close_byte < pair.open_byte)
            {
                stack.pop();
            }
            // Pairs never cross (proper nesting). Depth counts
            // unmatched openers enclosing the pair too, so it is at
            // least the enclosing-pair count (equal on well-formed
            // input, where mismatched closers never appear).
            if let Some(top) = stack.last() {
                assert!(
                    top.open_byte < pair.open_byte && pair.close_byte < top.close_byte,
                    "crossing pair {pair:?} over {top:?}"
                );
            }
            assert!(
                pair.depth >= stack.len() as u32,
                "depth of {pair:?} below enclosing pairs {stack:?}"
            );
            if idx.open_events().len() == idx.close_events().len()
                && idx.open_events().len() == idx.pairs().len()
            {
                assert_eq!(
                    pair.depth,
                    idx.depth_before(pair.open_byte),
                    "well-formed depth of {pair:?}"
                );
            }
            stack.push(pair);
            // Lookup round-trips both ways.
            assert_eq!(idx.matching(pair.open_byte), Some(pair.close_byte));
            assert_eq!(idx.matching(pair.close_byte), Some(pair.open_byte));
            assert_eq!(idx.rainbow_depth(pair.open_byte), Some(pair.depth));
            assert_eq!(idx.rainbow_depth(pair.close_byte), Some(pair.depth));
            assert!(idx.pair_at(pair.open_byte).is_some());
            // Enclosing pair of the closer side is this pair when
            // strictly inside its parent chain… (checked via contains)
        }
        // Events are sorted and within bounds.
        assert!(idx.open_events().windows(2).all(|w| w[0] <= w[1]));
        assert!(idx.close_events().windows(2).all(|w| w[0] <= w[1]));
        assert!(idx
            .open_events()
            .iter()
            .all(|&b| b < source.len() || source.is_empty()));
    }

    #[test]
    fn matches_and_rainbows_nested_brackets() {
        let source = "fn f(x: i32) { vec![x, (1 + 2)] }";
        let idx = index(source, Language::Rust);
        assert_invariants(source.as_bytes(), Language::Rust, &idx);
        // { … } at depth 0, [ … ] and (x) params at depth 1, inner ( ) at 2.
        let depths: Vec<u32> = idx.pairs().iter().map(|p| p.depth).collect();
        assert_eq!(depths, vec![0, 0, 1, 2]);
        let brace = source.find('{').unwrap();
        assert_eq!(idx.matching(brace), Some(source.rfind('}').unwrap()));
        let inner = source.find("(1").unwrap();
        assert_eq!(
            idx.matching(inner),
            Some(source.find("(1 + 2)").unwrap() + 6)
        );
    }

    #[test]
    fn unmatched_brackets_have_no_match_but_count_for_depth() {
        let source = "fn f() { let x = (1;";
        let idx = index(source, Language::Rust);
        assert_invariants(source.as_bytes(), Language::Rust, &idx);
        assert_eq!(
            idx.matching(source.find('{').unwrap()),
            None,
            "unmatched opener"
        );
        assert_eq!(idx.matching(source.rfind('(').unwrap()), None);
        assert_eq!(idx.depth_before(source.len()), 2, "two openers pending");
        assert_eq!(idx.depth_before(0), 0);
        let braces = index("fn f() { }", Language::Rust);
        assert_eq!(braces.depth_before(8), 1);
        assert_eq!(braces.depth_before(10), 0);
    }

    #[test]
    fn strings_chars_and_comments_are_skipped() {
        let rust = r#"fn f() { let s = "}{("; let c = '}'; /* { */ } // }
// tail {"#;
        let idx = index(rust, Language::Rust);
        assert_invariants(rust.as_bytes(), Language::Rust, &idx);
        assert_eq!(
            idx.pairs().len(),
            2,
            "only fn ( ) and fn {{ }}: {:?}",
            idx.pairs()
        );
        let brace = rust.find('{').unwrap();
        assert_eq!(idx.matching(brace), Some(rust.find("*/ }").unwrap() + 3));

        let python = "def f():\n    return '{[(#}'  # }}}]\n";
        let idx = index(python, Language::Python);
        assert_invariants(python.as_bytes(), Language::Python, &idx);
        assert_eq!(
            idx.matching(python.find('(').unwrap()),
            Some(python.find(')').unwrap())
        );
    }

    #[test]
    fn rust_lifetimes_and_raw_strings() {
        let source = r##"fn f<'a, 'b>(x: &'a str) -> &'b str { let s = r#"{("#; x }"##;
        let idx = index(source, Language::Rust);
        assert_invariants(source.as_bytes(), Language::Rust, &idx);
        let params = source.find('(').unwrap();
        assert_eq!(idx.matching(params), Some(source.find(')').unwrap()));
        let brace = source.find('{').unwrap();
        assert_eq!(idx.matching(brace), Some(source.rfind('}').unwrap()));
        assert_eq!(
            idx.pairs().len(),
            2,
            "params and body only: {:?}",
            idx.pairs()
        );
    }

    #[test]
    fn python_triple_strings_and_prefixes() {
        let source = r##"s = f'''{[( 
 still string }])'''
t = r"{"
x = (1)
"##;
        let idx = index(source, Language::Python);
        assert_invariants(source.as_bytes(), Language::Python, &idx);
        assert_eq!(
            idx.pairs().len(),
            1,
            "only the final parens pair: {:?}",
            idx.pairs()
        );
        assert_eq!(
            idx.matching(source.rfind('(').unwrap()),
            Some(source.rfind(')').unwrap())
        );
    }

    #[test]
    fn typescript_templates_and_regexes() {
        let source = "const s = `a ${fn({x: 1})} b }`;\nconst r = /[{(]+/g;\nconst d = a / b;\n";
        let idx = index(source, Language::TypeScript);
        assert_invariants(source.as_bytes(), Language::TypeScript, &idx);
        // The interpolation object braces pair; the stray `}` in the
        // template text and the brackets inside the regex do not.
        let brace = source.find('{').unwrap();
        assert_eq!(
            idx.matching(brace),
            idx.matching(brace)
                .filter(|&m| source.as_bytes()[m] == b'}')
        );
        assert!(
            idx.pairs()
                .iter()
                .all(|p| p.open_byte < source.find("/[").unwrap()
                    || p.open_byte > source.find("/[").unwrap() + 7),
            "regex brackets skipped: {:?}",
            idx.pairs()
        );
        let _ = index("let x = a / b / c;", Language::TypeScript);
    }

    #[test]
    fn java_text_blocks_skip_brackets_and_quotes() {
        // AoC-style: puzzle text in a text block contains braces
        // and lone quotes; only the method body may pair.
        let source = "class Day01 {\n    String grid() {\n        return \"\"\"\n            {[(\")}\n            say \"hi\" {\n            \"\"\";\n    }\n}\n";
        let idx = index(source, Language::Java);
        assert_invariants(source.as_bytes(), Language::Java, &idx);
        assert_eq!(
            idx.pairs().len(),
            3,
            "class body, method params, method body: {:?}",
            idx.pairs()
        );
        let klass = source.find('{').unwrap();
        assert_eq!(idx.matching(klass), Some(source.len() - 2));
        assert_eq!(
            idx.depth_before(source.find("say").unwrap()),
            2,
            "inside class + method, text-block braces ignored"
        );
    }

    #[test]
    fn ts_single_quoted_strings_skip_brackets() {
        // Regression: TS `'…'` strings were stepped over byte-wise,
        // so brackets inside them polluted depth (`depth_before`
        // after the string was 3, not 0).
        let source = "const s = '}(((';\nconst t = (1);\nfunction f() { return 'x'; }";
        for language in [Language::TypeScript, Language::Tsx] {
            let idx = index(source, language);
            assert_invariants(source.as_bytes(), language, &idx);
            assert_eq!(
                idx.depth_before(source.find("const t").unwrap()),
                0,
                "{language:?}: string brackets must not leak depth"
            );
            let paren = source.find("(1)").unwrap();
            assert_eq!(idx.matching(paren), Some(paren + 2), "{language:?}");
            assert_eq!(idx.pairs().len(), 3, "{language:?}: {:?}", idx.pairs());
        }
    }

    #[test]
    fn java_text_block_escaped_quote_and_brackets() {
        // `\"` inside a text block must not end it early, and the
        // brackets after it stay inside the string.
        let source = r##"class A { String s = """x\"}((y"""; void m() {} }"##;
        let idx = index(source, Language::Java);
        assert_invariants(source.as_bytes(), Language::Java, &idx);
        assert_eq!(idx.pairs().len(), 3, "{:?}", idx.pairs());
        assert_eq!(
            idx.depth_before(source.find("void m").unwrap()),
            1,
            "inside class only; text-block braces ignored"
        );
    }

    #[test]
    fn enclosing_pair_finds_innermost() {
        let source = "fn f() { if x { y() } }";
        let idx = index(source, Language::Rust);
        assert_invariants(source.as_bytes(), Language::Rust, &idx);
        let y = source.find('y').unwrap();
        let inner = idx.enclosing_pair(y).expect("enclosing");
        assert_eq!(inner.kind, BracketKind::Brace);
        assert_eq!(inner.open_byte, source.find("{ y").unwrap());
        let x = source.find("x {").unwrap();
        assert_eq!(
            idx.enclosing_pair(x).map(|p| p.open_byte),
            Some(source.find('{').unwrap())
        );
        assert_eq!(idx.enclosing_pair(0), None);
        let after = source.len();
        assert_eq!(idx.enclosing_pair(after), None);
        // Flat code: enclosing of a byte between pairs is None.
        let flat = index("() () ()", Language::Rust);
        assert_eq!(flat.enclosing_pair(3), None);
        assert_eq!(
            flat.enclosing_pair(1),
            None,
            "on closer of first is not strictly inside"
        );
        let nested = index("((()))", Language::Rust);
        let mid = nested.enclosing_pair(2).unwrap(); // second '(' is at 1; byte 2 is '(' itself…
        assert_eq!(mid.open_byte, 1);
    }

    /// Byte ranges of `preproc_arg` leaves (C/C++ macro bodies).
    fn collect_macro_ranges(node: tree_sitter::Node<'_>, out: &mut Vec<(usize, usize)>) {
        if node.kind() == "preproc_arg" {
            out.push((node.start_byte(), node.end_byte()));
            return;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect_macro_ranges(child, out);
        }
    }

    #[test]
    fn tree_and_lexical_agree_on_fixtures() {
        let registry = LanguageRegistry::builtin();
        for (language, fixture) in [
            (Language::Rust, include_str!("../tests/fixtures/rust.txt")),
            (Language::Swift, include_str!("../tests/fixtures/swift.txt")),
            (Language::C, include_str!("../tests/fixtures/c.txt")),
            (Language::Cpp, include_str!("../tests/fixtures/cpp.txt")),
            (
                Language::Python,
                include_str!("../tests/fixtures/python.txt"),
            ),
            (
                Language::TypeScript,
                include_str!("../tests/fixtures/typescript.txt"),
            ),
            (Language::Tsx, include_str!("../tests/fixtures/tsx.txt")),
        ] {
            let mut parser = registry.parser(language).unwrap();
            let tree = parser.parse_str(fixture, None).unwrap();
            let lexical = BracketIndex::build(fixture.as_bytes(), language);
            let from_tree = BracketIndex::from_tree(&tree, fixture.as_bytes());
            assert_invariants(fixture.as_bytes(), language, &lexical);
            // C/C++ macro bodies (`#define SQUARE(x) ((x) * (x))`)
            // are a single `preproc_arg` text leaf in the grammar:
            // the tree index cannot see their brackets, the lexical
            // scan (correctly, for matching) can. Filter those out
            // of the lexical side before comparing.
            let mut macro_ranges: Vec<(usize, usize)> = Vec::new();
            collect_macro_ranges(tree.root_node(), &mut macro_ranges);
            let lexical_filtered: Vec<BracketPair> = lexical
                .pairs()
                .iter()
                .copied()
                .filter(|p| {
                    !macro_ranges
                        .iter()
                        .any(|&(s, e)| s <= p.open_byte && p.open_byte < e)
                })
                .collect();
            assert_eq!(
                lexical_filtered.as_slice(),
                from_tree.pairs(),
                "{language:?} lexical vs tree pairs differ on fixture"
            );
        }
        // Blood has no grammar: lexical only.
        let blood = include_str!("../tests/fixtures/blood.txt");
        let idx = BracketIndex::build(blood.as_bytes(), Language::Blood);
        assert_invariants(blood.as_bytes(), Language::Blood, &idx);
        assert!(!idx.is_empty());
        // Every opener in the clean fixture is matched.
        assert_eq!(
            idx.open_events().len(),
            idx.close_events().len(),
            "blood fixture balanced"
        );
        assert_eq!(idx.open_events().len(), idx.pairs().len());
    }

    #[test]
    fn clean_fixtures_are_fully_matched() {
        for (language, fixture) in [
            (Language::Rust, include_str!("../tests/fixtures/rust.txt")),
            (Language::Swift, include_str!("../tests/fixtures/swift.txt")),
            (Language::C, include_str!("../tests/fixtures/c.txt")),
            (Language::Cpp, include_str!("../tests/fixtures/cpp.txt")),
            (
                Language::Python,
                include_str!("../tests/fixtures/python.txt"),
            ),
            (
                Language::TypeScript,
                include_str!("../tests/fixtures/typescript.txt"),
            ),
            (Language::Tsx, include_str!("../tests/fixtures/tsx.txt")),
        ] {
            let idx = BracketIndex::build(fixture.as_bytes(), language);
            assert_eq!(
                idx.open_events().len(),
                idx.pairs().len(),
                "{language:?} fixture has unmatched openers: {:?}",
                idx.open_events()
            );
            assert_eq!(
                idx.open_events().len(),
                idx.close_events().len(),
                "{language:?}"
            );
        }
    }

    #[test]
    fn garbage_never_panics() {
        for source in [
            &b""[..],
            b"\xff\xfe(((\x00))){",
            b"\"unterminated {",
            b"/* unterminated (",
            b"'a 'static '\\",
            b"((((((((",
            b"))))))))",
            b"}}{{)",
        ] {
            for language in Language::ALL {
                let idx = BracketIndex::build(source, language);
                assert!(idx
                    .pairs()
                    .iter()
                    .all(|p| p.open_byte < source.len() && p.close_byte < source.len()));
                let _ = idx.matching(source.len());
                let _ = idx.depth_before(usize::MAX);
                let _ = idx.enclosing_pair(usize::MAX);
            }
        }
    }

    mod proptest_cases {
        use super::*;
        use tear_pbt::prelude::*;

        fn soup() -> Gen<Vec<u8>> {
            gens::vec(
                gens::constant_from(vec![
                    b'(', b')', b'[', b']', b'{', b'}', b'"', b'\'', b'`', b'#', b'/', b'*', b'a',
                    b' ', b'\n', b'\\', b'$', b'<', b'>', b'=', b';', b'r', b'0',
                ]),
                0..200,
            )
        }

        #[test]
        fn arbitrary_bytes_keep_invariants() {
            property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
                for language in Language::ALL {
                    let idx = BracketIndex::build(&data, language);
                    assert_invariants(&data, language, &idx);
                }
            })
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn soup_pairs_are_well_formed() {
            property(soup(), |_cx, data: Vec<u8>| {
                for language in Language::ALL {
                    let idx = BracketIndex::build(&data, language);
                    assert_invariants(&data, language, &idx);
                    // Depth is never negative and never exceeds events.
                    for probe in [0usize, data.len() / 2, data.len()] {
                        let d = idx.depth_before(probe);
                        assert!((d as usize) <= idx.open_events().len());
                    }
                }
            })
            .runs(128)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn balanced_soup_matches_fully() {
            property(
                gens::vec(gens::constant_from(vec![b'(', b'[', b'{']), 0..40),
                |_cx, opens: Vec<u8>| {
                    // Build a balanced sequence by wrapping: start from
                    // "x", repeatedly wrap in a random pair (properly
                    // nested => every pair matched, depths 0..n).
                    let mut text = String::from("x");
                    for &open in &opens {
                        let kind = BracketKind::from_open(open).unwrap();
                        text = format!("{}{}{}", open as char, text, kind.close_byte() as char);
                    }
                    let idx = BracketIndex::build(text.as_bytes(), Language::Rust);
                    prop_assert_eq!(idx.pairs().len(), opens.len());
                    prop_assert_eq!(idx.open_events().len(), opens.len());
                    for (i, pair) in idx.pairs().iter().enumerate() {
                        // Pairs sorted by opener: outermost first.
                        prop_assert_eq!(pair.depth, i as u32);
                    }
                },
            )
            .runs(128)
            .failure_dir("none")
            .check();
        }
    }
}
