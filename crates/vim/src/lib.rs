//! Vim mode: modes, motions, operators, registers and dot-repeat.

pub mod motion;
pub mod operator;
pub mod register;
pub mod state;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Visual,
    VisualLine,
    Replace,
}

/// Mode transition for a single key. Scaffold covers only mode switches.
pub fn transition(mode: Mode, key: &str) -> Mode {
    match (mode, key) {
        (Mode::Normal, "i" | "a" | "o" | "O" | "I" | "A") => Mode::Insert,
        (Mode::Normal, "v") => Mode::Visual,
        (Mode::Normal, "V") => Mode::VisualLine,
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
