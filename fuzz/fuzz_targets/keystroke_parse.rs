//! Fuzz target for keystroke parsing (`kestrel-commands`) and Vim mode
//! transitions (`kestrel-vim`).
//!
//! Keystrokes arrive from keymap files and palette search — user config,
//! not trusted code — so parsing must be total: `Ok` results carry a
//! non-empty key token and only known modifiers, errors name the input,
//! and a canonical re-serialisation re-parses to the same keystroke.
//! Vim transitions are checked against the documented mode table for
//! every mode and derived key string (escape always returns to Normal
//! is the one rule that holds for arbitrary keys).
//!
//! Run: `cargo fuzz run keystroke_parse` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_commands::{Keystroke, Modifiers};
use kestrel_vim::{transition, Mode};
use libfuzzer_sys::fuzz_target;

const MODES: [Mode; 6] = [
    Mode::Normal,
    Mode::Insert,
    Mode::Visual,
    Mode::VisualLine,
    Mode::VisualBlock,
    Mode::Replace,
];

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

    // Vim transitions: documented rules only, over arbitrary keys.
    let keys: Vec<&str> = vec![
        "i",
        "a",
        "o",
        "O",
        "I",
        "A",
        "v",
        "V",
        "R",
        "escape",
        trimmed.as_str(),
        "",
    ];
    for mode in MODES {
        for key in &keys {
            let next = transition(mode, key);
            if *key == "escape" {
                assert_eq!(next, Mode::Normal, "escape always exits to Normal");
            }
            if mode == Mode::Insert && *key != "escape" {
                assert_eq!(next, Mode::Insert, "insert sticks for ordinary keys");
            }
            if mode == Mode::Normal {
                let expected = match *key {
                    "i" | "a" | "o" | "O" | "I" | "A" => Mode::Insert,
                    "v" => Mode::Visual,
                    "V" => Mode::VisualLine,
                    // Ctrl-V enters visual-block (Vim semantics); the
                    // engine gained VisualBlock after this table was
                    // first written (fuzzer found the stale row).
                    "<C-V>" => Mode::VisualBlock,
                    "R" => Mode::Replace,
                    _ => Mode::Normal,
                };
                assert_eq!(next, expected, "normal-mode table for {key:?}");
            }
            if *key == "<C-V>" {
                let expected = match mode {
                    Mode::Visual => Mode::VisualBlock,
                    Mode::VisualBlock => Mode::Visual,
                    _ => next,
                };
                assert_eq!(next, expected, "<C-V> row for {mode:?}");
            }
        }
    }
});
