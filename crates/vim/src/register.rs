//! Vim registers: unnamed, numbered, named, small-delete and system
//! clipboard registers, with `clipboard=unnamedplus` semantics.
//!
//! Behaviour follows Vim 9.1 (`change.txt`, "Registers") as probed
//! against a real Vim binary; the tests below are those fixtures.
//! The model in brief:
//!
//! * The unnamed register (`""`) is filled by every yank/delete/change
//!   regardless of an explicit register (except the black hole `_`):
//!   it always holds the most recently written text. With
//!   `unnamedplus` it instead mirrors the system clipboard register
//!   (`+`) for implicit reads and writes, matching Will's
//!   `clipboard=unnamedplus,ideaput` config from issue #96.
//! * `"0` holds the most recent yank that did not name a register
//!   (an explicit `"ayw` leaves `"0` alone).
//! * `"1`–`"9` hold large deletions/changes, newest first; each new
//!   large delete shifts the stack. Deletes with the movements `%`,
//!   `{` and `}` always land in `"1` even within one line (and also in
//!   `"-` when they do), as do all multi-line deletes. Named-register
//!   targets still shift the numbered stack for large deletes.
//! * `"-` holds small deletes (within one line, no explicit register).
//! * `"a`–`"z` replace, `"A`–`"Z` append to the lowercase register;
//!   reading an uppercase name reads the lowercase register.
//! * `"_` is the black hole: writes are discarded everywhere.
//! * `"+`/`"*` are the system clipboard/selection registers. This
//!   engine is platform-neutral: the shell owns the real pasteboard
//!   and mirrors it through [`Registers::sync_clipboard`] /
//!   [`Registers::clipboard`]. `ideaput` from Will's config is an
//!   IDEA-only flag and is accepted and ignored by the shell.
//! * `"%` returns the current file name set with
//!   [`Registers::set_current_file`]; `"#`, `":`, `".`, `"/` and `"=`
//!   are not populated by this crate (issue #52/#96 territory) and
//!   read as empty.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::register::{RegisterKind, RegisterValue, Registers};
//!
//! let mut regs = Registers::new(true); // clipboard=unnamedplus
//! regs.yank(RegisterValue::charwise("hello "), None);
//! assert_eq!(regs.read(None).unwrap().text, "hello ");
//! assert_eq!(regs.clipboard().unwrap().text, "hello ");
//! regs.delete(RegisterValue::linewise("one\n"), None, false, false);
//! assert_eq!(regs.read(Some('1')).unwrap().text, "one\n");
//! ```

/// How a register's text is pasted back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterKind {
    /// Inserted inline at/after the cursor (`p` after, `P` before).
    Charwise,
    /// Whole lines; `p` pastes below the current line, `P` above.
    Linewise,
    /// A rectangle from visual-block mode (issue #52); stored and put
    /// as its line fragments joined by `\n` until then.
    Blockwise,
}

/// One register's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterValue {
    /// The stored text. Linewise values end with `'\n'`.
    pub text: String,
    /// How the text pastes back.
    pub kind: RegisterKind,
}

impl RegisterValue {
    /// Characterwise register value.
    pub fn charwise(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: RegisterKind::Charwise,
        }
    }

    /// Linewise register value; a trailing `'\n'` is added if missing.
    pub fn linewise(text: impl Into<String>) -> Self {
        let mut text = text.into();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        Self {
            text,
            kind: RegisterKind::Linewise,
        }
    }

    /// Blockwise register value.
    pub fn blockwise(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: RegisterKind::Blockwise,
        }
    }

    /// Whether the register holds no text.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// The Vim register file. See the module docs for the write rules.
///
/// All text crosses as owned strings; the shell mirrors the system
/// clipboard through [`sync_clipboard`](Registers::sync_clipboard)
/// and [`clipboard`](Registers::clipboard).
#[derive(Debug, Clone)]
pub struct Registers {
    unnamedplus: bool,
    unnamed: Option<RegisterValue>,
    yank0: Option<RegisterValue>,
    numbered: [Option<RegisterValue>; 9],
    small_delete: Option<RegisterValue>,
    named: [Option<RegisterValue>; 26],
    plus: Option<RegisterValue>,
    star: Option<RegisterValue>,
    clipboard: Option<RegisterValue>,
    current_file: Option<String>,
}

impl Default for Registers {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Registers {
    /// Creates an empty register file. `unnamedplus` follows Vim's
    /// `clipboard=unnamedplus`: the unnamed register is the system
    /// clipboard register `+`.
    pub fn new(unnamedplus: bool) -> Self {
        Self {
            unnamedplus,
            unnamed: None,
            yank0: None,
            numbered: Default::default(),
            small_delete: None,
            named: Default::default(),
            plus: None,
            star: None,
            clipboard: None,
            current_file: None,
        }
    }

    /// Whether `clipboard=unnamedplus` linking is active.
    pub fn unnamedplus(&self) -> bool {
        self.unnamedplus
    }

    /// Toggles `unnamedplus` linking (Vim's `:set clipboard±=`).
    /// Enabling it points the unnamed register at `+`/the clipboard.
    pub fn set_unnamedplus(&mut self, unnamedplus: bool) {
        self.unnamedplus = unnamedplus;
        if unnamedplus {
            if let Some(v) = self.clipboard.clone().or_else(|| self.plus.clone()) {
                self.unnamed = Some(v);
            }
        }
    }

    /// Records a yank of `value` into `register` (the name typed
    /// after `"`, or `None` for the implicit register).
    pub fn yank(&mut self, value: RegisterValue, register: Option<char>) {
        self.write(value, register, WriteKind::Yank, false, false);
    }

    /// Records a delete/change of `value`.
    ///
    /// `small` marks a within-line delete (goes to `"-`, no numbered
    /// shift); `force_numbered` marks the `%`/`{`/`}` motions, which
    /// always use `"1` and additionally `"-` when within one line.
    pub fn delete(
        &mut self,
        value: RegisterValue,
        register: Option<char>,
        small: bool,
        force_numbered: bool,
    ) {
        self.write(value, register, WriteKind::Delete, small, force_numbered);
    }

    /// Reads a register by name (`None`/`'"'` is the unnamed register).
    ///
    /// Uppercase named registers read their lowercase slot, as in
    /// Vim. The black hole and unpopulated special registers
    /// (`#`, `:`, `.`, `/`, `=`) read as `None`.
    pub fn read(&self, register: Option<char>) -> Option<&RegisterValue> {
        match register {
            None | Some('"') => self.unnamed_effective(),
            Some('_') => None,
            Some('+') => self.plus_effective(),
            Some('*') => self
                .star
                .as_ref()
                .or_else(|| self.plus_effective().filter(|_| self.unnamedplus)),
            Some('0') => self.yank0.as_ref(),
            Some(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                self.numbered[idx].as_ref()
            }
            Some('-') => self.small_delete.as_ref(),
            Some(c @ 'a'..='z') => self.named[(c as usize) - ('a' as usize)].as_ref(),
            Some(c @ 'A'..='Z') => self.named[(c as usize) - ('A' as usize)].as_ref(),
            // "%" is served by `read_current_file` (it borrows a
            // plain String slot, not a RegisterValue).
            Some('%') => None,
            Some(_) => None,
        }
    }

    /// The current-file register `"%` content, if set.
    pub fn read_current_file(&self) -> Option<&str> {
        self.current_file.as_deref()
    }

    /// Sets the `"%` register (the shell's current buffer name).
    pub fn set_current_file(&mut self, name: impl Into<String>) {
        self.current_file = Some(name.into());
    }

    /// The OS clipboard contents as last mirrored by the shell or by
    /// an engine write under `unnamedplus`/explicit `"+`.
    pub fn clipboard(&self) -> Option<&RegisterValue> {
        self.clipboard.as_ref().or(self.plus.as_ref())
    }

    /// Mirrors new OS clipboard contents in (shell pasteboard
    /// changed, or at startup). The `+` register follows the
    /// clipboard; under `unnamedplus` the unnamed register does too.
    pub fn sync_clipboard(&mut self, value: RegisterValue) {
        self.clipboard = Some(value.clone());
        self.plus = Some(value.clone());
        if self.unnamedplus {
            self.unnamed = Some(value);
        }
    }

    fn unnamed_effective(&self) -> Option<&RegisterValue> {
        if self.unnamedplus {
            self.clipboard()
        } else {
            self.unnamed.as_ref()
        }
    }

    fn plus_effective(&self) -> Option<&RegisterValue> {
        if self.unnamedplus {
            self.clipboard()
        } else {
            self.plus.as_ref()
        }
    }

    fn write(
        &mut self,
        value: RegisterValue,
        register: Option<char>,
        kind: WriteKind,
        small: bool,
        force_numbered: bool,
    ) {
        // The black hole discards the text everywhere.
        if register == Some('_') {
            return;
        }
        let implicit = matches!(register, None | Some('"'));
        // Target slot first; appends fold into the lowercase slot.
        match register {
            None | Some('"') => {
                if self.unnamedplus {
                    self.plus = Some(value.clone());
                    self.clipboard = Some(value.clone());
                }
                self.unnamed = Some(value.clone());
            }
            Some('+') => {
                self.plus = Some(value.clone());
                self.clipboard = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some('*') => {
                self.star = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some(c @ 'a'..='z') => {
                let slot = &mut self.named[(c as usize) - ('a' as usize)];
                *slot = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some(c @ 'A'..='Z') => {
                let idx = (c as usize) - ('A' as usize);
                let merged = append_values(self.named[idx].take(), value.clone());
                self.named[idx] = Some(merged.clone());
                self.unnamed = Some(merged);
            }
            Some('0') => {
                self.yank0 = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                self.numbered[idx] = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some('-') => {
                self.small_delete = Some(value.clone());
                self.unnamed = Some(value.clone());
            }
            Some(_) => {
                // Unknown/read-only names (`%`, `=`, …): the unnamed
                // pointer still follows the last written text.
                self.unnamed = Some(value.clone());
            }
        }
        match kind {
            WriteKind::Yank => {
                // "0 only tracks yanks that named no register
                // (the clipboard/explicit-"0 forms count as unnamed).
                if implicit || matches!(register, Some('+' | '*' | '0')) {
                    self.yank0 = Some(value);
                }
            }
            WriteKind::Delete => {
                if small && !force_numbered {
                    // Small delete: "-" instead of the numbered stack,
                    // and only for implicit targets.
                    if implicit {
                        self.small_delete = Some(value);
                    }
                } else {
                    // Large delete (or %, {, }): shift "1.."9, newest
                    // into "1 — even when a named register was given.
                    self.numbered.rotate_right(1);
                    self.numbered[0] = Some(value.clone());
                    if force_numbered && small && implicit {
                        self.small_delete = Some(value);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    Yank,
    Delete,
}

/// Appends `new` onto `existing` (`"A` semantics): if either side is
/// linewise the result is linewise with a `'\n'` separator; two
/// charwise values concatenate; a blockwise mismatch degrades to
/// charwise concatenation.
fn append_values(existing: Option<RegisterValue>, new: RegisterValue) -> RegisterValue {
    let Some(old) = existing else {
        return new;
    };
    if old.kind == RegisterKind::Linewise || new.kind == RegisterKind::Linewise {
        let mut text = old.text;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&new.text);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        RegisterValue {
            text,
            kind: RegisterKind::Linewise,
        }
    } else {
        RegisterValue {
            text: format!("{}{}", old.text, new.text),
            kind: RegisterKind::Charwise,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> RegisterValue {
        RegisterValue::charwise(text)
    }

    #[test]
    fn yank_sets_unnamed_and_zero() {
        let mut r = Registers::new(false);
        r.yank(v("hello "), None);
        assert_eq!(r.read(None).unwrap().text, "hello ");
        assert_eq!(r.read(Some('"')).unwrap().text, "hello ");
        assert_eq!(r.read(Some('0')).unwrap().text, "hello ");
        assert_eq!(r.read(Some('1')), None);
    }

    #[test]
    fn named_yank_skips_zero_but_sets_unnamed() {
        let mut r = Registers::new(false);
        r.yank(v("hello "), Some('a'));
        assert_eq!(r.read(Some('a')).unwrap().text, "hello ");
        assert_eq!(r.read(Some('A')).unwrap().text, "hello ");
        assert_eq!(r.read(None).unwrap().text, "hello ");
        assert_eq!(r.read(Some('0')), None);
    }

    #[test]
    fn small_delete_uses_minus_not_numbered() {
        let mut r = Registers::new(false);
        r.delete(v("hello "), None, true, false);
        assert_eq!(r.read(Some('-')).unwrap().text, "hello ");
        assert_eq!(r.read(None).unwrap().text, "hello ");
        assert_eq!(r.read(Some('1')), None);
    }

    #[test]
    fn named_small_delete_skips_minus() {
        let mut r = Registers::new(false);
        r.delete(v("hello "), Some('a'), true, false);
        assert_eq!(r.read(Some('-')), None);
        assert_eq!(r.read(Some('a')).unwrap().text, "hello ");
        assert_eq!(r.read(Some('1')), None);
    }

    #[test]
    fn large_delete_shifts_numbered_stack() {
        let mut r = Registers::new(false);
        r.delete(RegisterValue::linewise("one\n"), None, false, false);
        r.delete(RegisterValue::linewise("two\n"), None, false, false);
        r.delete(RegisterValue::linewise("three\n"), Some('a'), false, false);
        assert_eq!(r.read(Some('1')).unwrap().text, "three\n");
        assert_eq!(r.read(Some('2')).unwrap().text, "two\n");
        assert_eq!(r.read(Some('3')).unwrap().text, "one\n");
        assert_eq!(r.read(Some('a')).unwrap().text, "three\n");
        assert_eq!(r.read(Some('-')), None);
    }

    #[test]
    fn percent_motion_delete_sets_one_and_minus() {
        // d% within one line: "1 always, "-" as well (Vim docs).
        let mut r = Registers::new(false);
        r.delete(v("(aa)"), None, true, true);
        assert_eq!(r.read(Some('1')).unwrap().text, "(aa)");
        assert_eq!(r.read(Some('-')).unwrap().text, "(aa)");
    }

    #[test]
    fn black_hole_discards_everything() {
        let mut r = Registers::new(false);
        r.yank(v("keep"), None);
        r.delete(RegisterValue::linewise("gone\n"), Some('_'), false, false);
        assert_eq!(r.read(None).unwrap().text, "keep");
        assert_eq!(r.read(Some('0')).unwrap().text, "keep");
        assert_eq!(r.read(Some('1')), None);
    }

    #[test]
    fn uppercase_appends() {
        let mut r = Registers::new(false);
        r.yank(v("hello "), Some('a'));
        r.yank(v("world"), Some('A'));
        assert_eq!(r.read(Some('a')).unwrap().text, "hello world");
        assert_eq!(r.read(None).unwrap().text, "hello world");
    }

    #[test]
    fn linewise_append_inserts_separator() {
        let mut r = Registers::new(false);
        r.yank(v("one"), Some('a'));
        r.yank(RegisterValue::linewise("two"), Some('A'));
        let a = r.read(Some('a')).unwrap();
        assert_eq!(a.text, "one\ntwo\n");
        assert_eq!(a.kind, RegisterKind::Linewise);
    }

    #[test]
    fn unnamedplus_links_unnamed_to_clipboard() {
        let mut r = Registers::new(true);
        r.yank(v("hello "), None);
        assert_eq!(r.clipboard().unwrap().text, "hello ");
        assert_eq!(r.read(Some('+')).unwrap().text, "hello ");
        assert_eq!(r.read(None).unwrap().text, "hello ");
        // Shell-side clipboard change wins for implicit reads.
        r.sync_clipboard(v("outside"));
        assert_eq!(r.read(None).unwrap().text, "outside");
        assert_eq!(r.read(Some('0')).unwrap().text, "hello ");
    }

    #[test]
    fn without_unnamedplus_clipboard_is_separate() {
        let mut r = Registers::new(false);
        r.yank(v("hello "), Some('+'));
        assert_eq!(r.read(Some('+')).unwrap().text, "hello ");
        assert_eq!(r.read(None).unwrap().text, "hello ");
        r.sync_clipboard(v("outside"));
        // No unnamedplus: implicit reads stay with the unnamed slot,
        // but "+" reads follow the mirrored OS clipboard.
        assert_eq!(r.read(None).unwrap().text, "hello ");
        assert_eq!(r.read(Some('+')).unwrap().text, "outside");
        assert_eq!(r.clipboard().unwrap().text, "outside");
    }

    #[test]
    fn current_file_register() {
        let mut r = Registers::new(false);
        assert_eq!(r.read_current_file(), None);
        r.set_current_file("src/main.rs");
        assert_eq!(r.read_current_file(), Some("src/main.rs"));
        assert_eq!(r.read(Some('%')), None);
    }
}
