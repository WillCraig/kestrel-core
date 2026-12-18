//! tear pilot, property 2: random Vim key sequences never panic and keep
//! cursor/text invariants on random buffers.
//!
//! Manual/nightly only — NOT a merge gate. Every test here is `#[ignore]`d,
//! so the normal workspace gate compiles but never runs them.
//!
//! Run:
//!   cargo test -p kestrel-vim --test vim_sequence_tear -- --ignored
//!
//! Drives only the stable public entry points of [`VimState`]: `new`,
//! `feed`, `text`, `cursor`. The key alphabet includes motions, operators,
//! counts, insert/normal transitions, text objects, visual mode,
//! undo/redo/dot, search entry, and the `z…` fold keys present on main
//! (issue #741 slice 5). `@`/`q` macro record/playback are excluded, as in
//! the existing bridge proptest, so bounded sequences stay bounded.
//!
//! After every single key: cursor is a char offset within the current text
//! length (and thus names a UTF-8 char boundary or the end), and the text
//! remains valid UTF-8.

use kestrel_vim::state::VimState;
use tear_pbt::prelude::*;

/// Document alphabet: ASCII, 2/3/4-byte UTF-8, newlines, tabs.
const DOC_ALPHABET: &[char] = &['a', 'b', 'c', ' ', 'x', 'é', '€', '😀', '\n', '\t'];

/// Single keys and short tokens in Vim notation. Low indices are the
/// simplest/most-harmless keys because tear shrinks `one_of`/`constant_from`
/// choices toward index 0.
const KEYS: &[&str] = &[
    // Motions.
    "h",
    "l",
    "j",
    "k",
    "w",
    "b",
    "e",
    "W",
    "B",
    "E",
    "0",
    "$",
    "^",
    "g",
    "G",
    "H",
    "M",
    "L",
    "%",
    "{",
    "}",
    "(",
    ")",
    "f",
    "F",
    "t",
    "T",
    ";",
    ",",
    "+",
    "-",
    "_",
    "|",
    "gg",
    "ge",
    "gj",
    "gk",
    // Operators and text objects.
    "d",
    "c",
    "y",
    ">",
    "<",
    "~",
    "x",
    "X",
    "D",
    "C",
    "s",
    "S",
    "r",
    "p",
    "P",
    "J",
    "u",
    "U",
    ".",
    "i",
    "a",
    "o",
    "A",
    "I",
    "O",
    "R",
    "v",
    "V",
    "<C-v>",
    "<C-g>",
    "gh",
    // Objects and common compound edits.
    "iw",
    "aw",
    "i\"",
    "a(",
    "ciw",
    "diw",
    "yiw",
    "ci\"",
    "da(",
    "dd",
    "dw",
    "2dd",
    "3j",
    "dw.",
    "ysa\"",
    "ds\"",
    "cs\"'",
    "S(",
    ">>",
    "<<",
    "gUw",
    "guw",
    "gcc",
    "gcw",
    // Counts.
    "1",
    "2",
    "3",
    "5",
    "9",
    // Insert-mode entries, typing, and exits.
    "ihello<Esc>",
    "aXY<Esc>",
    "oNew line<Esc>",
    "cwZ<Esc>",
    "<Esc>",
    "<CR>",
    "<BS>",
    "<Del>",
    "<Tab>",
    "é",
    // Undo/redo and dot-repeat.
    "<C-r>",
    "3.",
    "u",
    // Search entry and repeat.
    "/",
    "?",
    "n",
    "N",
    "*",
    "#",
    "/foo<CR>",
    "?bar<CR>",
    // Fold keys present on main (issue #741 slice 5): z-prefix commands.
    "z",
    "za",
    "zc",
    "zo",
    "zM",
    "zR",
    "zE",
    "zd",
    "zf",
    "zj",
    "zk",
    "z.",
    "zt",
    "zz",
    "zb",
];

fn doc_gen() -> Gen<String> {
    let chars = gens::constant_from(DOC_ALPHABET.iter().copied());
    gens::string_of(chars, 0..=40)
}

fn key_seq_gen() -> Gen<Vec<&'static str>> {
    gens::vec(gens::constant_from(KEYS.iter().copied()), 0..=40)
}

#[derive(Clone, Debug, tear_pbt::Arbitrary)]
struct VimCase {
    #[arbitrary(with = doc_gen())]
    initial: String,
    #[arbitrary(with = key_seq_gen())]
    keys: Vec<&'static str>,
}

#[tear_pbt::test(
    profile = "pr",
    seed = 20261219,
    failure_dir = "none",
    id = "kestrel-vim/tear/vim_sequence_never_panics"
)]
#[ignore = "manual/nightly tear pilot (not a merge gate); run with -- --ignored"]
fn random_vim_key_sequences_never_panic(cx: &mut PropCx, case: VimCase) {
    cx.collect(format!("keys:{}", case.keys.len() / 8));
    let mut vim = VimState::new(&case.initial);
    for (i, key) in case.keys.iter().enumerate() {
        let effects = vim.feed(key);
        let text = vim.text();
        let len = text.chars().count();
        let cursor = vim.cursor();
        prop_assert!(
            cursor <= len,
            "key {i} {key:?}: cursor {cursor} out of bounds for char len {len} (text {text:?}, effects {effects:?})"
        );
        if cursor < len {
            prop_assert!(
                text.char_indices().nth(cursor).is_some(),
                "key {i} {key:?}: cursor {cursor} is not a char boundary in {text:?}"
            );
        } else {
            prop_assert_eq!(cursor, len);
        }
        prop_assert!(
            std::str::from_utf8(text.as_bytes()).is_ok(),
            "key {i} {key:?}: text must remain valid UTF-8"
        );
    }
}
