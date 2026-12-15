//! Vim mode: modes, motions, operators, registers and dot-repeat.
//!
//! Layering (each module is independently testable over `&str` + char
//! offsets, like [`motion`]):
//!
//! * [`motion`] — motions as pure functions (issue #22).
//! * [`register`] — registers, clipboard routing, `put`.
//! * [`operator`] — operators over motions/text objects.
//! * [`visual`] — visual selections; blockwise selections are the
//!   per-line ranges the editor maps onto multi-cursor selections.
//! * [`search`] — `/`/`?` patterns with Vim-regex translation, `n`/`N`,
//!   `*`/`#`, highlight/incsearch state.
//! * [`ex`] — `:` command parsing/execution (`:w`, `:q`, `:s///`, …).
//! * [`state`] — [`state::VimState`], the key-sequence replay engine
//!   tying the layers together (counts, dot-repeat, macros).
//! * [`config`] — the `.ideavimrc` subset loader (issue #96):
//!   options, mappings, `g:` globals, autocmd timeout switching.
//! * [`options`] — the `:set` option record.
//! * [`keymap_vim`] — mapping table, key notation and the
//!   IntelliJ `<Action>` → Kestrel command translation.
//! * [`plugins`] — built-in commentary/surround text transforms.
//! * [`whichkey`] — the pending-key hint model for the shell popup.

//! * [`commentary`] — vim-commentary `gcc`/`gc{motion}`/visual `gc`
//!   line toggling over a `commentstring` (#98).
//! * [`surround`] — vim-surround `ys`/`ds`/`cs`/visual `S` edits and
//!   pair finding (#98).
//! * [`bridge`] — translates [`state::VimState`] changes onto a
//!   `kestrel-editor` editor as single undo transactions (#205).

pub mod bridge;
pub mod commentary;
pub mod config;
pub mod easymotion;
pub mod ex;
pub mod keymap_vim;
pub mod motion;
pub mod operator;
pub mod options;
pub mod plugins;
pub mod register;
pub mod search;
pub mod sneak;
pub mod state;
pub mod surround;
pub mod text;
pub mod visual;
pub mod whichkey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
    /// Select mode (`gh`): like Visual, but typing replaces the
    /// selection instead of running a command.
    Select,
    /// Linewise Select mode (`gH`).
    SelectLine,
    /// Blockwise Select mode (VisualBlock toggled with `<C-G>`).
    SelectBlock,
    Replace,
}

impl Mode {
    /// All variants, in stable-code order.
    pub const ALL: [Self; 9] = [
        Self::Normal,
        Self::Insert,
        Self::Visual,
        Self::VisualLine,
        Self::VisualBlock,
        Self::Select,
        Self::SelectLine,
        Self::SelectBlock,
        Self::Replace,
    ];

    /// Stable integer code crossing the C boundary (issue #205);
    /// append-only like the capi discriminants.
    pub fn as_i32(self) -> i32 {
        match self {
            Self::Normal => 0,
            Self::Insert => 1,
            Self::Visual => 2,
            Self::VisualLine => 3,
            Self::VisualBlock => 4,
            Self::Select => 5,
            Self::SelectLine => 6,
            Self::SelectBlock => 7,
            Self::Replace => 8,
        }
    }

    /// Maps a stable code back to a mode, or `None` for unknown codes.
    pub fn from_i32(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::Normal,
            1 => Self::Insert,
            2 => Self::Visual,
            3 => Self::VisualLine,
            4 => Self::VisualBlock,
            5 => Self::Select,
            6 => Self::SelectLine,
            7 => Self::SelectBlock,
            8 => Self::Replace,
            _ => return None,
        })
    }
}

/// Mode transition for a single key. Scaffold covers only mode switches.
pub fn transition(mode: Mode, key: &str) -> Mode {
    match (mode, key) {
        (Mode::Normal, "i" | "a" | "o" | "O" | "I" | "A") => Mode::Insert,
        (Mode::Normal, "v") => Mode::Visual,
        (Mode::Normal, "V") => Mode::VisualLine,
        (Mode::Normal, "<C-V>") => Mode::VisualBlock,
        (Mode::Visual, "<C-V>") => Mode::VisualBlock,
        (Mode::VisualBlock, "<C-V>") => Mode::Visual,
        (Mode::Normal, "R") => Mode::Replace,
        (Mode::Visual, "<C-G>") => Mode::Select,
        (Mode::VisualLine, "<C-G>") => Mode::SelectLine,
        (Mode::VisualBlock, "<C-G>") => Mode::SelectBlock,
        (Mode::Select, "<C-G>") => Mode::Visual,
        (Mode::SelectLine, "<C-G>") => Mode::VisualLine,
        (Mode::SelectBlock, "<C-G>") => Mode::VisualBlock,
        (_, "escape") => Mode::Normal,
        (m, _) => m,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_switches() {
        assert_eq!(transition(Mode::Normal, "i"), Mode::Insert);
        assert_eq!(transition(Mode::Insert, "escape"), Mode::Normal);
        assert_eq!(transition(Mode::Normal, "V"), Mode::VisualLine);
        assert_eq!(transition(Mode::Insert, "x"), Mode::Insert);
        assert_eq!(transition(Mode::Visual, "<C-G>"), Mode::Select);
        assert_eq!(transition(Mode::VisualLine, "<C-G>"), Mode::SelectLine);
        assert_eq!(transition(Mode::VisualBlock, "<C-G>"), Mode::SelectBlock);
        assert_eq!(transition(Mode::Select, "<C-G>"), Mode::Visual);
        assert_eq!(transition(Mode::SelectLine, "<C-G>"), Mode::VisualLine);
        assert_eq!(transition(Mode::SelectBlock, "<C-G>"), Mode::VisualBlock);
        assert_eq!(transition(Mode::Select, "escape"), Mode::Normal);
    }
}
