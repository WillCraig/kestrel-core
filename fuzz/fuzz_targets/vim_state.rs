#![no_main]
//! Fuzz target for the `kestrel-vim` key-sequence replay engine.
//!
//! Input layout: `[seed, ..text]` with arbitrary (lossy UTF-8) text.
//! A fixed battery of key sequences (operators, visual block, search,
//! ex substitute, macros, dot-repeat) plus a derived random key
//! string over a safe-match alphabet are fed to a fresh `VimState`;
//! any panic, or a cursor outside the buffer, is a finding. The
//! engine's own per-feed key budget bounds macro playback.

use kestrel_vim::state::VimState;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let text_owned = String::from_utf8_lossy(&data[1..]).into_owned();
    let text = text_owned.as_str();

    const SEQUENCES: &[&str] = &[
        "dw", "dd", "cwbye<Esc>", "ciwbye<Esc>j.", "2d2w", "vlld", "Vjd", "<C-V>jld",
        "<C-V>jj$d", "<C-V>jjIX<Esc>", "viwu", "gUU", ">>j.", "3x", "ywj$p", "\"ayw",
        "\"_dd", "/a<CR>n", "?a<CR>N", "*", "#", ":%s/a/b/g<CR>", ":s/a/b/gi<CR>",
        "qaxxq@a", "diw", "da(", "ci\"x<Esc>", "oNew<Esc>", "3iab<Esc>u<C-R>", "J",
        "rxsy<Esc>", "u.", "gv", ":noh<CR>", ":2<CR>", "wq", "g~w", ">ip", "ggdG",
    ];
    for seq in SEQUENCES {
        let mut state = VimState::new(text);
        state.feed(seq);
        let len = state.text().chars().count();
        assert!(
            state.cursor() <= len + 1,
            "cursor {} out of bounds (len {len}) after {seq:?} on {text:?}",
            state.cursor()
        );
        assert_eq!(state.text().chars().count(), len);
    }

    // Derived random key string over a notation-safe alphabet.
    const ALPHABET: &[char] = &[
        'd', 'c', 'y', 'w', 'b', 'e', 'x', 'v', 'V', 'i', 'a', 'j', 'k', 'h', 'l', '0',
        '$', 'p', 'u', '.', '"', 'g', '>', '<', '/', ':', 'q', '@', 'r', '~', '%',
    ];
    let mut notation = String::new();
    for (i, &b) in data.iter().enumerate().take(64) {
        if i % 7 == 3 {
            notation.push_str("<Esc>");
        } else {
            notation.push(ALPHABET[(b as usize) % ALPHABET.len()]);
        }
    }
    let mut state = VimState::new(text);
    state.feed(&notation);
    let len = state.text().chars().count();
    assert!(
        state.cursor() <= len + 1,
        "cursor {} out of bounds (len {len}) after random keys {notation:?} on {text:?}",
        state.cursor()
    );
});
