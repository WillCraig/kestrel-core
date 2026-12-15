//! Fuzz target for the untrusted-input parsers in kestrel-commands:
//! keymap JSON loading, key-sequence parsing, context-predicate parsing,
//! and keystroke dispatch (which must never panic on any stroke stream).
//!
//! Run with cargo-fuzz, e.g.:
//!   cargo fuzz run keymap_json
//!
//! The first input byte selects the entry point; the rest is the input.

#![no_main]

use kestrel_commands::{Binding, Context, Dispatcher, KeySequence, Keymap, Keystroke, Predicate};
use libfuzzer_sys::fuzz_target;

const STROKES: [&str; 6] = ["cmd-k", "cmd-s", "cmd-shift-p", "cmd-z", "x", "escape"];

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(rest);
    match mode % 4 {
        0 => {
            // Keymap JSON from an untrusted user file.
            let mut keymap = Keymap::with_defaults();
            let _ = keymap.load_user_json(&text);
            let _ = keymap.load_json(&text, kestrel_commands::Layer::Default);
        }
        1 => {
            let _ = KeySequence::parse(&text);
            let _ = Keystroke::parse(&text);
        }
        2 => {
            if let Ok(predicate) = Predicate::parse(&text) {
                let ctx = Context::from_names(["editor", "vim-normal"]);
                let _ = predicate.evaluate(&ctx);
                let _ = predicate.to_string();
            }
        }
        _ => {
            // Structured dispatch fuzz: bytes pick strokes from a small
            // set against a keymap mixing singles, chords and contexts.
            let mut keymap = Keymap::new();
            keymap.bind(Binding::new(
                KeySequence::parse("cmd-k cmd-s").unwrap(),
                "fuzz.chord",
            ));
            keymap.bind(Binding::new(
                KeySequence::parse("cmd-k").unwrap(),
                "fuzz.single",
            ));
            keymap.bind(
                Binding::new(KeySequence::parse("cmd-z").unwrap(), "fuzz.undo")
                    .when("editor")
                    .unwrap(),
            );
            let ctx = Context::with("editor");
            let mut dispatcher = Dispatcher::new(&keymap);
            for &byte in rest.iter().take(64) {
                let stroke = Keystroke::parse(STROKES[usize::from(byte) % STROKES.len()])
                    .expect("static stroke parses");
                let _ = dispatcher.dispatch(&stroke, &ctx);
                let _ = dispatcher.poll(&ctx);
            }
        }
    }
});
