//! Fuzz target: layered load + merge + atomic reload of settings.
//!
//! The same untrusted text is fed as the user layer, then the project
//! layer, then a reload of both, exercising parser, validation, merge
//! and diffing. Invariant: no panic, and a failed reload leaves the
//! previously resolved settings untouched.
//!
//! Run: `cargo fuzz run settings_layers`

#![no_main]

use kestrel_settings::SettingsStack;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let mut stack = SettingsStack::new();
    let _ = stack.set_user_text(text);
    let _ = stack.set_project_text(text);
    let before = stack.resolve().ok();
    if stack.reload_user_text(text).is_err() {
        assert_eq!(stack.resolve().ok(), before);
    }
    let _ = stack.resolve();
    let _ = stack.effective_for_language("rust");
});
