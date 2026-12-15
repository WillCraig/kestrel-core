#![no_main]
//! Fuzz target for the IdeaVim config loader (issue #96).
//!
//! Input is treated as a lossy-UTF-8 `.ideavimrc`: the loader must
//! never panic or fail wholesale (bad lines become diagnostics), and
//! applying the resulting config to a `VimState` and replaying a
//! battery of key sequences must keep the cursor in bounds.

use kestrel_vim::config::VimConfig;
use kestrel_vim::state::VimState;
use libfuzzer_sys::fuzz_target;

const SEQUENCES: &[&str] = &[
    "dw", " ff", " ", "i", "jj", "x", "<C-s>", "<C-h>", "gcc", "ysiw\"", "cs\"'",
    "diw", "/a<CR>n", "N", " ub", ":set number!<CR>", "<Esc>", "v", "V", "gc",
];

fuzz_target!(|data: &[u8]| {
    // Bound the work per input; the shipped ideavimrc is ~20 KiB.
    let bounded = &data[..data.len().min(1 << 16)];
    let text = String::from_utf8_lossy(bounded).into_owned();

    let cfg = VimConfig::load(&text);
    // Diagnostics are data, not errors: just require them well-formed.
    for d in &cfg.diagnostics {
        assert!(!d.message.is_empty());
        assert!(d.line >= 1);
    }

    let mut state = VimState::new("fn main() { let x = 1; }\nsecond line \"quoted\"");
    let _ = state.load_ideavimrc(&text);
    for seq in SEQUENCES {
        state.feed(seq);
        let len = state.text().chars().count();
        assert!(
            state.cursor() <= len + 1,
            "cursor {} out of bounds (len {len}) after {seq:?} with config {text:?}",
            state.cursor()
        );
    }
});
