//! Fuzz target for keystroke parsing (`kestrel-commands`) and Vim mode
//! transitions (`kestrel-vim`).
//!
//! Keystrokes arrive from keymap files and palette search — user config,
//! not trusted code — so parsing must be total: `Ok` results carry a
//! non-empty key token and only known modifiers, errors name the input,
//! and a canonical re-serialisation re-parses to the same keystroke.
//! Vim transitions are checked against the documented mode table for
//! every mode and derived key string. The table in
//! `expected_transition` mirrors `kestrel_vim::transition` in
//! `crates/vim/src/lib.rs` row for row, including the `<C-V>`
//! VisualBlock rows (#242) and the `<C-G>` Select-mode toggles. It
//! matches on `Mode` exhaustively (no wildcard arm), so adding a
//! `Mode` variant fails to compile here until this harness is
//! updated alongside the engine — the failure mode that let this
//! harness go stale once already. Arbitrary fuzz input is also run
//! through the same table, so an input that happens to be a special
//! key (`<C-V>`, `<C-G>`, `escape`, …) is predicted, not assumed to
//! stick in the current mode.
//!
//! Run: `cargo fuzz run keystroke_parse` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_commands::{Keystroke, Modifiers};
use kestrel_vim::{transition, Mode};
use libfuzzer_sys::fuzz_target;

const MODES: [Mode; 9] = [
    Mode::Normal,
    Mode::Insert,
    Mode::Visual,
    Mode::VisualLine,
    Mode::VisualBlock,
    Mode::Select,
    Mode::SelectLine,
    Mode::SelectBlock,
    Mode::Replace,
];

/// The documented `kestrel_vim::transition` table, restated
/// independently so the harness checks the engine against it.
/// Exhaustive over `Mode` on purpose: see the module docs.
fn expected_transition(mode: Mode, key: &str) -> Mode {
    match mode {
        Mode::Normal => match key {
            "i" | "a" | "o" | "O" | "I" | "A" => Mode::Insert,
            "v" => Mode::Visual,
            "V" => Mode::VisualLine,
            "<C-V>" => Mode::VisualBlock,
            "R" => Mode::Replace,
            _ => Mode::Normal,
        },
        Mode::Insert => match key {
            "escape" => Mode::Normal,
            _ => Mode::Insert,
        },
        Mode::Visual => match key {
            "<C-V>" => Mode::VisualBlock,
            "<C-G>" => Mode::Select,
            "escape" => Mode::Normal,
            _ => Mode::Visual,
        },
        Mode::VisualLine => match key {
            "<C-G>" => Mode::SelectLine,
            "escape" => Mode::Normal,
            _ => Mode::VisualLine,
        },
        Mode::VisualBlock => match key {
            "<C-V>" => Mode::Visual,
            "<C-G>" => Mode::SelectBlock,
            "escape" => Mode::Normal,
            _ => Mode::VisualBlock,
        },
        Mode::Select => match key {
            "<C-G>" => Mode::Visual,
            "escape" => Mode::Normal,
            _ => Mode::Select,
        },
        Mode::SelectLine => match key {
            "<C-G>" => Mode::VisualLine,
            "escape" => Mode::Normal,
            _ => Mode::SelectLine,
        },
        Mode::SelectBlock => match key {
            "<C-G>" => Mode::VisualBlock,
            "escape" => Mode::Normal,
            _ => Mode::SelectBlock,
        },
        Mode::Replace => match key {
            "escape" => Mode::Normal,
            _ => Mode::Replace,
        },
    }
}

fn canonical(k: &Keystroke) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if k.modifiers.cmd {
        parts.push("cmd");
    }
    if k.modifiers.ctrl {
        parts.push("ctrl");
    }
    if k.modifiers.alt {
        parts.push("alt");
    }
    if k.modifiers.shift {
        parts.push("shift");
    }
    parts.push(k.key.as_str());
    parts.join("-")
}

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let trimmed: String = text.chars().take(128).collect();

    match Keystroke::parse(&trimmed) {
        Ok(k) => {
            assert!(!k.key.is_empty(), "key token non-empty");
            assert!(!k.key.contains('-'), "key token has no separator");
            // Canonical form re-parses to the identical keystroke.
            let again = Keystroke::parse(&canonical(&k)).expect("canonical re-parses");
            assert_eq!(again, k, "canonical round-trip");
        }
        Err(e) => {
            assert!(
                e.to_string().contains(trimmed.as_str()),
                "error names the offending input"
            );
        }
    }

    // A lone word is a key name ("cmd" alone = the cmd key), but a
    // trailing separator leaves an empty key token: an error.
    assert_eq!(
        Keystroke::parse("cmd").expect("lone word is a key").key,
        "cmd"
    );
    for bare in ["cmd-shift-", "ctrl-", "-"] {
        assert!(Keystroke::parse(bare).is_err(), "{bare:?} has no key");
    }
    assert_eq!(
        Keystroke::parse("opt-x").expect("opt alias").modifiers,
        Modifiers {
            cmd: false,
            ctrl: false,
            alt: true,
            shift: false
        }
    );

    // Vim transitions: the full documented table over every mode and
    // every special key (exercised on every run, whatever the fuzz
    // input is), plus the arbitrary fuzz-derived key, which goes
    // through the same table so special keys in the input are
    // predicted rather than assumed sticky.
    let keys: Vec<&str> = vec![
        "i",
        "a",
        "o",
        "O",
        "I",
        "A",
        "v",
        "V",
        "<C-V>",
        "R",
        "<C-G>",
        "escape",
        trimmed.as_str(),
        "",
    ];
    for mode in MODES {
        for key in &keys {
            assert_eq!(
                transition(mode, key),
                expected_transition(mode, key),
                "transition({mode:?}, {key:?})"
            );
        }
    }
});
