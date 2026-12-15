//! Vim registers: unnamed/named/numbered/small/system registers and `put`.
//!
//! Semantics follow Vim's `register.txt` as probed against Vim 9.1:
//!
//! * A yank stores into register `0` and the unnamed register — but only
//!   when no explicit register was named (`"ayw` stores into `a` and the
//!   unnamed register, leaving `0` untouched; `"+yw` is the exception and
//!   also sets `0`, matching Vim).
//! * A delete/change with no explicit register stores into the unnamed
//!   register plus register `1`–`9` (shifted, `1` newest) when the deleted
//!   text is linewise or spans lines ("large"), or into the small-delete
//!   register `-` when it is a charwise deletion within one line.
//! * An explicit named register (`"a`) additionally sets the unnamed
//!   register; an uppercase register (`"A`) appends to the lowercase one.
//! * The black-hole register (`"_`) discards everything.
//! * With `clipboard=unnamedplus`, the unnamed register *is* the system
//!   clipboard: every store also writes through to the [`Clipboard`]
//!   (the iPad pasteboard, supplied by the shell), and reading the
//!   unnamed register prefers the clipboard so external copies are seen.
//!   Registers `+` and `*` always address the clipboard directly.
//!
//! Internal representation: linewise content is stored as lines joined by
//! `'\n'` *without* a trailing newline; blockwise content is rows joined
//! by `'\n'` with an explicit [`RegisterKind::Blockwise`] width in chars.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::register::{Action, RegisterContent, RegisterName, Registers};
//!
//! let mut regs = Registers::new();
//! regs.store(RegisterName::Unnamed, RegisterContent::charwise("hello "), Action::Yank, false);
//! assert_eq!(regs.get(RegisterName::Yank0).unwrap().text, "hello ");
//! regs.store(RegisterName::Unnamed, RegisterContent::linewise("second line"), Action::Delete, true);
//! assert_eq!(regs.get(RegisterName::Numbered(1)).unwrap().kind,
//!            kestrel_vim::register::RegisterKind::Linewise);
//! ```

/// How register content is pasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterKind {
    /// Inserted inline at the cursor (`p` after the cursor character).
    Charwise,
    /// Whole lines, inserted below/above the cursor line.
    Linewise,
    /// A rectangle; each row is inserted at the cursor column on
    /// successive lines. `width` is the block width in chars.
    Blockwise {
        /// Block width in chars (the longest row, as yanked).
        width: usize,
    },
}

/// The text and paste shape stored in a register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterContent {
    /// The stored text (see module docs for linewise/blockwise layout).
    pub text: String,
    /// How the content pastes.
    pub kind: RegisterKind,
}

impl RegisterContent {
    /// Charwise content.
    pub fn charwise(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: RegisterKind::Charwise,
        }
    }

    /// Linewise content from whole lines (without trailing newlines).
    pub fn linewise(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: RegisterKind::Linewise,
        }
    }

    /// Blockwise content from rows (without trailing newlines), with the
    /// given width in chars.
    pub fn blockwise(rows: &[String], width: usize) -> Self {
        Self {
            text: rows.join("\n"),
            kind: RegisterKind::Blockwise { width },
        }
    }

    /// The individual lines/rows of linewise or blockwise content.
    pub fn rows(&self) -> Vec<&str> {
        if self.text.is_empty() && self.kind != RegisterKind::Charwise {
            return vec![self.text.as_str()];
        }
        self.text.split('\n').collect()
    }

    /// Whether this content is a "large" delete result (linewise or
    /// spanning lines), which routes unnamed deletes into `1`–`9`.
    pub fn is_large(&self) -> bool {
        self.kind != RegisterKind::Charwise || self.text.contains('\n')
    }
}

/// A register designator as typed after `"` (or implied).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterName {
    /// `"` — the unnamed register.
    Unnamed,
    /// `"a`–`"z`: a named register (lowercase).
    Named(char),
    /// `"A`–`"Z`: append to the lowercase named register.
    Append(char),
    /// `"0`: the yank register.
    Yank0,
    /// `"1`–`"9`: numbered delete registers.
    Numbered(u8),
    /// `"-`: the small-delete register (readable/writable implicitly).
    SmallDelete,
    /// `"+`: the system clipboard.
    Plus,
    /// `"*`: the system selection (mapped to the clipboard on iPad).
    Star,
    /// `"_`: the black hole.
    BlackHole,
    /// `"/`: the search register (last search pattern).
    Search,
    /// `"%`: the current file name.
    CurrentFile,
    /// `".`: text inserted in the last insert/replace session
    /// (read-only; populated by the editor state, never by `store`).
    InsertText,
}

impl RegisterName {
    /// Parses the character typed after `"`. Returns `None` for characters
    /// Vim does not accept as register names in this engine (`@`, `#`, …).
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '"' => RegisterName::Unnamed,
            'a'..='z' => RegisterName::Named(c),
            'A'..='Z' => RegisterName::Append(c.to_ascii_lowercase()),
            '0' => RegisterName::Yank0,
            '1'..='9' => RegisterName::Numbered(c as u8 - b'0'),
            '-' => RegisterName::SmallDelete,
            '+' => RegisterName::Plus,
            '*' => RegisterName::Star,
            '_' => RegisterName::BlackHole,
            '/' => RegisterName::Search,
            '%' => RegisterName::CurrentFile,
            '.' => RegisterName::InsertText,
            _ => return None,
        })
    }
}

/// What kind of operation produced register content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A yank (`y`).
    Yank,
    /// A delete (`d`, `x`).
    Delete,
    /// A change (`c`, `s`) — routes like delete for numbered/small.
    Change,
}

/// The system clipboard, supplied by the shell (iPad pasteboard).
///
/// Object-safe so the engine stays platform-neutral; the shell calls
/// `set_text`/`get_text` equivalents on `UIPasteboard`.
pub trait Clipboard {
    /// Stores content as the clipboard contents.
    fn set_text(&mut self, content: &RegisterContent);
    /// Returns the current clipboard contents, if the shell can read them.
    fn get_text(&self) -> Option<RegisterContent>;
}

/// An in-process clipboard: the fallback when the shell provides none,
/// and the test double for `clipboard=unnamedplus` behaviour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemoryClipboard {
    content: Option<RegisterContent>,
}

impl InMemoryClipboard {
    /// Creates an empty in-memory clipboard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds the clipboard contents (simulating an external copy).
    pub fn seed(&mut self, content: RegisterContent) {
        self.content = Some(content);
    }
}

impl Clipboard for InMemoryClipboard {
    fn set_text(&mut self, content: &RegisterContent) {
        self.content = Some(content.clone());
    }

    fn get_text(&self) -> Option<RegisterContent> {
        self.content.clone()
    }
}

/// All registers plus the `/` search register and `%` file name.
pub struct Registers {
    named: Vec<Option<RegisterContent>>, // index: letter - 'a'
    yank0: Option<RegisterContent>,
    numbered: Vec<Option<RegisterContent>>, // index 0 == register "1
    small: Option<RegisterContent>,
    unnamed: Option<RegisterContent>,
    insert_text: Option<RegisterContent>,
    search: String,
    filename: String,
    unnamedplus: bool,
    clipboard: Box<dyn Clipboard>,
}

impl Default for Registers {
    fn default() -> Self {
        Self::new()
    }
}

impl Registers {
    /// Creates empty registers with an in-memory clipboard and
    /// `clipboard=unnamedplus` off (Vim's default).
    pub fn new() -> Self {
        Self {
            named: vec![None; 26],
            yank0: None,
            numbered: Vec::new(),
            small: None,
            unnamed: None,
            insert_text: None,
            search: String::new(),
            filename: String::new(),
            unnamedplus: false,
            clipboard: Box::new(InMemoryClipboard::new()),
        }
    }

    /// Replaces the clipboard backend (the shell's pasteboard bridge).
    pub fn set_clipboard(&mut self, clipboard: Box<dyn Clipboard>) {
        self.clipboard = clipboard;
    }

    /// Takes the clipboard backend out, leaving an in-memory one in
    /// its place. The bridge moves the backend into a reseeded
    /// state so an installed shell-pasteboard bridge survives an
    /// external-edit reseed (#350).
    pub fn take_clipboard(&mut self) -> Box<dyn Clipboard> {
        std::mem::replace(&mut self.clipboard, Box::new(InMemoryClipboard::new()))
    }

    /// Sets `clipboard=unnamedplus`: the unnamed register mirrors the
    /// system clipboard in both directions.
    pub fn set_unnamedplus(&mut self, on: bool) {
        self.unnamedplus = on;
    }

    /// Whether `clipboard=unnamedplus` is in effect.
    pub fn unnamedplus(&self) -> bool {
        self.unnamedplus
    }

    /// Mutable access to the clipboard backend (e.g. to seed it after an
    /// external copy). Downcasting is the shell's concern.
    pub fn clipboard_mut(&mut self) -> &mut dyn Clipboard {
        &mut *self.clipboard
    }

    /// Sets the `%` (current file) register content.
    pub fn set_filename(&mut self, name: impl Into<String>) {
        self.filename = name.into();
    }

    /// The `/` search register text (also maintained by the search layer).
    pub fn search_text(&self) -> &str {
        &self.search
    }

    /// Sets the `/` search register text.
    pub fn set_search_text(&mut self, pattern: impl Into<String>) {
        self.search = pattern.into();
    }

    /// Sets the `.` insert register: the text typed in the insert
    /// session that just ended (Vim semantics, probed: a counted
    /// insert stores the segment once, an empty insert clears it,
    /// and Replace mode stores the overwriting text). Empty clears.
    pub fn set_insert_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.insert_text = if text.is_empty() {
            None
        } else {
            Some(RegisterContent::charwise(text))
        };
    }

    fn mirror_unnamed(&mut self, content: &RegisterContent) {
        self.unnamed = Some(content.clone());
        if self.unnamedplus {
            self.clipboard.set_text(content);
        }
    }

    fn append_content(old: RegisterContent, new: RegisterContent) -> RegisterContent {
        if old.kind == RegisterKind::Charwise && new.kind == RegisterKind::Charwise {
            RegisterContent::charwise(format!("{}{}", old.text, new.text))
        } else {
            // Mixing shapes degrades to linewise, as in Vim: the parts
            // become successive lines.
            let mut text = old.text.clone();
            if !text.is_empty() || !old.text.is_empty() {
                text.push('\n');
            }
            text.push_str(&new.text);
            RegisterContent::linewise(text)
        }
    }

    /// Stores `content` produced by `action` into `name`, applying the
    /// routing rules from the module docs. `large` marks linewise or
    /// multi-line deletes/changes (ignored for yanks).
    pub fn store(
        &mut self,
        name: RegisterName,
        content: RegisterContent,
        action: Action,
        large: bool,
    ) {
        match name {
            RegisterName::BlackHole
            | RegisterName::Search
            | RegisterName::CurrentFile
            | RegisterName::InsertText => {}
            RegisterName::Plus | RegisterName::Star => {
                self.clipboard.set_text(&content);
                self.unnamed = Some(content.clone());
                if action == Action::Yank {
                    self.yank0 = Some(content);
                }
            }
            RegisterName::Named(c) => {
                if let Some(i) = letter_index(c) {
                    self.named[i] = Some(content.clone());
                }
                self.mirror_unnamed(&content);
            }
            RegisterName::Append(c) => {
                if let Some(i) = letter_index(c) {
                    let merged = match self.named[i].take() {
                        Some(old) => Self::append_content(old, content),
                        None => content,
                    };
                    self.named[i] = Some(merged.clone());
                    self.mirror_unnamed(&merged);
                }
            }
            RegisterName::Yank0 => {
                self.yank0 = Some(content.clone());
                self.mirror_unnamed(&content);
            }
            RegisterName::Numbered(n) => {
                let idx = (n.clamp(1, 9) - 1) as usize;
                while self.numbered.len() < 9 {
                    self.numbered.push(None);
                }
                self.numbered[idx] = Some(content.clone());
                self.mirror_unnamed(&content);
            }
            RegisterName::SmallDelete => {
                self.small = Some(content.clone());
                self.mirror_unnamed(&content);
            }
            RegisterName::Unnamed => {
                self.mirror_unnamed(&content.clone());
                match action {
                    Action::Yank => self.yank0 = Some(content),
                    Action::Delete | Action::Change => {
                        if large {
                            self.shift_numbered(content);
                        } else {
                            self.small = Some(content);
                        }
                    }
                }
            }
        }
    }

    fn shift_numbered(&mut self, content: RegisterContent) {
        while self.numbered.len() < 9 {
            self.numbered.push(None);
        }
        for i in (1..9).rev() {
            self.numbered[i] = self.numbered[i - 1].take();
        }
        self.numbered[0] = Some(content);
    }

    /// Reads a register. The unnamed register prefers the clipboard when
    /// `unnamedplus` is on, so text copied elsewhere in the system pastes
    /// with `p`. Missing registers return `None`.
    pub fn get(&self, name: RegisterName) -> Option<RegisterContent> {
        match name {
            RegisterName::Unnamed => {
                if self.unnamedplus {
                    self.clipboard.get_text().or_else(|| self.unnamed.clone())
                } else {
                    self.unnamed.clone()
                }
            }
            RegisterName::Named(c) => letter_index(c).and_then(|i| self.named[i].clone()),
            RegisterName::Append(c) => letter_index(c).and_then(|i| self.named[i].clone()),
            RegisterName::Yank0 => self.yank0.clone(),
            RegisterName::Numbered(n) => self
                .numbered
                .get((n.clamp(1, 9) - 1) as usize)
                .and_then(|c| c.clone()),
            RegisterName::SmallDelete => self.small.clone(),
            RegisterName::Plus | RegisterName::Star => self.clipboard.get_text().or_else(|| {
                if self.unnamedplus {
                    self.unnamed.clone()
                } else {
                    None
                }
            }),
            RegisterName::BlackHole => None,
            RegisterName::Search => Some(RegisterContent::charwise(self.search.clone())),
            RegisterName::CurrentFile => Some(RegisterContent::charwise(self.filename.clone())),
            RegisterName::InsertText => self.insert_text.clone(),
        }
    }
}

fn letter_index(c: char) -> Option<usize> {
    let lower = c.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        Some(lower as usize - 'a' as usize)
    } else {
        None
    }
}

/// Applies a `p` (`after == true`) or `P` put of `content` at `cursor`
/// (a char offset) in `text`, repeated `count` times, returning the new
/// text and cursor. See the module docs and [`RegisterKind`] for the
/// per-kind placement; the cursor lands on the last pasted character for
/// charwise puts, on the first non-blank of the first pasted line for
/// linewise puts, and stays put for blockwise puts.
pub fn apply_put(
    text: &str,
    cursor: usize,
    content: &RegisterContent,
    after: bool,
    count: usize,
) -> (String, usize) {
    use crate::text::*;
    if content.text.is_empty() && content.kind != RegisterKind::Linewise {
        return (text.to_string(), cursor);
    }
    // Byte-spliced on the string (#339) instead of decoding the whole
    // document to `Vec<char>` per put; all offsets stay char-based
    // at the API boundary and convert via `byte_of_char`.
    let count = count.max(1);
    match content.kind {
        RegisterKind::Charwise => {
            let repeated: String = content.text.repeat(count.min(1_000_000));
            let len = char_len(text);
            let insert_at = if after {
                if len == 0 {
                    0
                } else {
                    cursor.min(len.saturating_sub(1)) + 1
                }
            } else {
                cursor.min(len)
            };
            let insert_chars = char_len(&repeated);
            let end = insert_at + insert_chars;
            let at = byte_of_char(text, insert_at);
            let mut out = text.to_string();
            out.insert_str(at, &repeated);
            let new_cursor = if insert_chars == 0 { cursor } else { end - 1 };
            (out, new_cursor)
        }
        RegisterKind::Linewise => {
            let (cur_ls, cur_le) = line_range_by_index_char(text, line_of_char(text, cursor));
            let mut block = String::new();
            for _ in 0..count.min(100_000) {
                for row in content.rows() {
                    block.push_str(row);
                    block.push('\n');
                }
            }
            if block.is_empty() {
                // One empty line.
                block.push('\n');
            }
            let len = char_len(text);
            let insert_at = if after {
                cur_le
                    + if char_at(text, cur_le) == Some('\n') {
                        1
                    } else {
                        0
                    }
            } else {
                cur_ls
            };
            // When inserting after the final line that has no newline,
            // terminate it first.
            let eof_append = after
                && insert_at == len
                && !text.is_empty()
                && char_at(text, len - 1) != Some('\n');
            let mut insertion = String::new();
            if eof_append {
                insertion.push('\n');
            }
            insertion.push_str(&block);
            if eof_append && insertion.ends_with('\n') {
                // Pasting after the final line without a break: the
                // block's trailing newline would leave a phantom
                // empty line at EOF (Vim pastes whole lines).
                insertion.pop();
            }
            let at = byte_of_char(text, insert_at);
            let mut out = text.to_string();
            out.insert_str(at, &insertion);
            // Cursor: first non-blank of the first inserted line.
            let start = if after { cur_le + 1 } else { cur_ls };
            let start = start.min(char_len(&out));
            let line = line_range_by_index_char(&out, line_of_char(&out, start));
            let new_cursor = first_nonblank_char(&out, line);
            (out, new_cursor)
        }
        RegisterKind::Blockwise { .. } => put_blockwise_str(text, cursor, content, count),
    }
}

fn put_blockwise_str(
    text: &str,
    cursor: usize,
    content: &RegisterContent,
    count: usize,
) -> (String, usize) {
    use crate::text::*;
    let col = col_of_char(text, cursor);
    let start_line = line_of_char(text, cursor);
    let mut out = text.to_string();
    for (i, row) in content.rows().iter().enumerate() {
        let li = start_line + i;
        // Lines are indexed from 0; `line_of_char(len)` is the last
        // line's index, so anything past it stops the put (as the
        // old `li >= ranges.len()` break did).
        if li > line_of_char(&out, char_len(&out)) {
            break;
        }
        let (ls, mut le) = line_range_by_index_char(&out, li);
        // Pad a short line with spaces up to the block column.
        while le - ls < col {
            let at = byte_of_char(&out, le);
            out.insert(at, ' ');
            le += 1;
        }
        let repeated = row.repeat(count.min(100_000));
        let at = byte_of_char(&out, ls + col);
        out.insert_str(at, &repeated);
    }
    let new_cursor = clamp_normal_cursor_str(&out, cursor);
    (out, new_cursor)
}

/// Replaces `range` in `chars` with `replacement`.
pub(crate) fn splice(chars: &mut Vec<char>, range: core::ops::Range<usize>, replacement: &[char]) {
    let tail: Vec<char> = chars[range.end..].to_vec();
    chars.truncate(range.start);
    chars.extend_from_slice(replacement);
    chars.extend(tail);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yank_sets_zero_and_unnamed() {
        let mut r = Registers::new();
        r.store(
            RegisterName::Unnamed,
            RegisterContent::charwise("hello "),
            Action::Yank,
            false,
        );
        assert_eq!(r.get(RegisterName::Yank0).unwrap().text, "hello ");
        assert_eq!(r.get(RegisterName::Unnamed).unwrap().text, "hello ");
    }

    #[test]
    fn small_delete_sets_minus_not_numbered() {
        let mut r = Registers::new();
        r.store(
            RegisterName::Unnamed,
            RegisterContent::charwise("second "),
            Action::Delete,
            false,
        );
        assert_eq!(r.get(RegisterName::SmallDelete).unwrap().text, "second ");
        assert!(r.get(RegisterName::Numbered(1)).is_none());
    }

    #[test]
    fn linewise_delete_shifts_numbered() {
        let mut r = Registers::new();
        r.store(
            RegisterName::Unnamed,
            RegisterContent::linewise("one"),
            Action::Delete,
            true,
        );
        r.store(
            RegisterName::Unnamed,
            RegisterContent::linewise("two"),
            Action::Delete,
            true,
        );
        assert_eq!(r.get(RegisterName::Numbered(1)).unwrap().text, "two");
        assert_eq!(r.get(RegisterName::Numbered(2)).unwrap().text, "one");
    }

    #[test]
    fn named_yank_skips_zero_but_sets_unnamed() {
        let mut r = Registers::new();
        r.store(
            RegisterName::Named('a'),
            RegisterContent::charwise("hi"),
            Action::Yank,
            false,
        );
        assert!(r.get(RegisterName::Yank0).is_none());
        assert_eq!(r.get(RegisterName::Named('a')).unwrap().text, "hi");
        assert_eq!(r.get(RegisterName::Unnamed).unwrap().text, "hi");
    }

    #[test]
    fn append_merges_named() {
        let mut r = Registers::new();
        r.store(
            RegisterName::Named('a'),
            RegisterContent::charwise("foo "),
            Action::Yank,
            false,
        );
        r.store(
            RegisterName::Append('a'),
            RegisterContent::linewise("bar"),
            Action::Yank,
            true,
        );
        let a = r.get(RegisterName::Named('a')).unwrap();
        assert_eq!(a.text, "foo \nbar");
        assert_eq!(a.kind, RegisterKind::Linewise);
    }

    #[test]
    fn blackhole_discards() {
        let mut r = Registers::new();
        r.store(
            RegisterName::BlackHole,
            RegisterContent::charwise("x"),
            Action::Delete,
            false,
        );
        assert!(r.get(RegisterName::Unnamed).is_none());
    }

    #[test]
    fn unnamedplus_mirrors_clipboard() {
        let mut r = Registers::new();
        r.set_unnamedplus(true);
        r.store(
            RegisterName::Unnamed,
            RegisterContent::charwise("copied"),
            Action::Yank,
            false,
        );
        assert_eq!(r.get(RegisterName::Plus).unwrap().text, "copied");
        // External copy becomes visible through the unnamed register.
        r.clipboard_mut()
            .set_text(&RegisterContent::charwise("external"));
        assert_eq!(r.get(RegisterName::Unnamed).unwrap().text, "external");
        assert_eq!(r.get(RegisterName::Plus).unwrap().text, "external");
    }

    #[test]
    fn put_charwise_after_cursor() {
        let (text, cur) = apply_put(
            "hello world\nfoo bar",
            10,
            &RegisterContent::charwise("hello "),
            true,
            1,
        );
        assert_eq!(text, "hello worldhello \nfoo bar");
        assert_eq!(cur, 16);
    }

    #[test]
    fn put_linewise_below_and_above() {
        let (text, cur) = apply_put("one\ntwo", 0, &RegisterContent::linewise("two"), true, 1);
        assert_eq!(text, "one\ntwo\ntwo");
        assert_eq!(cur, 4);
        let (text, cur) = apply_put("one\ntwo", 4, &RegisterContent::linewise("one"), false, 1);
        assert_eq!(text, "one\none\ntwo");
        assert_eq!(cur, 4);
    }

    #[test]
    fn put_blockwise_per_row() {
        let content = RegisterContent::blockwise(&["ab".into(), "cd".into()], 2);
        let (text, cur) = apply_put("x\n12345\n678", 0, &content, true, 1);
        assert_eq!(text, "abx\ncd12345\n678");
        assert_eq!(cur, 0);
    }

    #[test]
    fn put_count_repeats() {
        let (text, _) = apply_put("hi there", 1, &RegisterContent::charwise("hi "), true, 3);
        assert_eq!(text, "hihi hi hi  there");
    }

    #[test]
    fn insert_text_register_roundtrip_and_clear() {
        assert_eq!(RegisterName::from_char('.'), Some(RegisterName::InsertText));
        let mut regs = Registers::new();
        assert_eq!(regs.get(RegisterName::InsertText), None);
        regs.set_insert_text("hello");
        let got = regs.get(RegisterName::InsertText).unwrap();
        assert_eq!(got.text, "hello");
        assert_eq!(got.kind, RegisterKind::Charwise);
        // `store` into `.` is a no-op (read-only register, like `/`).
        regs.store(
            RegisterName::InsertText,
            RegisterContent::charwise("other"),
            Action::Delete,
            true,
        );
        assert_eq!(regs.get(RegisterName::InsertText).unwrap().text, "hello");
        // An empty insert clears the register.
        regs.set_insert_text("");
        assert_eq!(regs.get(RegisterName::InsertText), None);
    }
}
