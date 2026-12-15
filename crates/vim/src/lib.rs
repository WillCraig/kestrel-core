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
//! * [`commentary`] — vim-commentary `gcc`/`gc{motion}`/visual `gc`
//!   line toggling over a `commentstring` (#98).
//! * [`surround`] — vim-surround `ys`/`ds`/`cs`/visual `S` edits and
//!   pair finding (#98).

pub mod commentary;
pub mod ex;
pub mod motion;
pub mod operator;
pub mod register;
pub mod search;
pub mod state;
pub mod surround;
pub mod text;
pub mod visual;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
    Replace,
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
    }
}
