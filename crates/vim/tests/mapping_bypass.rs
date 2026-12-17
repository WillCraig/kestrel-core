//! Issue #801: one-literal-char pendings are data, not mappings.
//! Bracket-motion second chars, mark names after `m`/`'`/`` ` ``,
//! and the `ZQ` second char must bypass the mapping layer like
//! sneak target chars do (#734), even when a mapping exists on
//! that exact char.

use kestrel_vim::state::{VimEffect, VimState};

fn st(text: &str) -> VimState {
    VimState::new(text)
}

#[test]
fn bracket_second_char_is_literal_under_mapping() {
    // `[{` jumps to the unmatched `{` even with a mapping on `{`.
    let text = "{\n  a;\n  if {\n    b;\n  }\n}\n{\n  c;\n}";
    let mut s = st(text);
    s.load_ideavimrc("nmap { G\n");
    s.set_cursor(16);
    s.feed("[{");
    assert_eq!(s.cursor(), 12, "`[{{` must land on the brace, not run `G`");
}

#[test]
fn mark_set_and_jump_names_are_literal_under_mapping() {
    // `mc` sets mark c and `'c` jumps to it even with a mapping
    // on `c` (the shipped-ideavimrc lived case: `nmap cs …`).
    let mut s = st("one\ntwo\nthree\nfour");
    s.load_ideavimrc("nmap c G\n");
    s.feed("jmc");
    s.feed("gg");
    assert_eq!(s.cursor(), 0);
    s.feed("'c");
    assert_eq!(
        s.cursor(),
        4,
        "`'c` must jump to mark c on line two, not run `G`"
    );
}

#[test]
fn zz_second_char_is_literal_under_mapping() {
    // `ZQ` quits even with a mapping on `Q`.
    let mut s = st("one\ntwo\nthree");
    s.load_ideavimrc("nmap Q G\n");
    let effects = s.feed("ZQ");
    assert!(
        effects.iter().any(|e| matches!(e, VimEffect::Quit)),
        "`ZQ` must emit Quit, got {effects:?}"
    );
    assert_eq!(s.cursor(), 0, "`Q` must not run its `G` mapping");
}

#[test]
fn mark_name_c_works_under_shipped_ideavimrc() {
    // Shipped `nmap cs <Plug>CSurround` makes `c` a mapping
    // prefix; `mc`/`'c` must still take `c` literally.
    let mut s = st("one\ntwo\nthree\nfour");
    assert!(s.load_shipped_ideavimrc().is_empty());
    s.feed("jmc");
    s.feed("gg");
    s.feed("'c");
    assert_eq!(s.cursor(), 4, "mark c must work under shipped mappings");
}
