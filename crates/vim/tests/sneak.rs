//! Sneak-motion replay tests (issue #209): `set sneak` gating,
//! two-char jumps, counts, `;`/`,` repeat, operator and visual use.

use kestrel_vim::state::VimState;

fn st(text: &str) -> VimState {
    VimState::new(text)
}

fn sneak(text: &str) -> VimState {
    let mut s = st(text);
    s.set_sneak(true);
    s
}

#[test]
fn disabled_by_default_s_and_capital_s_unchanged() {
    let mut s = st("hello world");
    assert!(!s.sneak_enabled());
    s.feed("sbye<Esc>");
    assert_eq!(s.text(), "byeello world");

    let mut s = st("one\ntwo\nthree");
    s.feed("Snew<Esc>");
    assert_eq!(s.text(), "new\ntwo\nthree");
}

#[test]
fn forward_backward_and_repeat() {
    let mut s = sneak("hello world hello");
    s.feed("slo");
    assert_eq!(s.cursor(), 3);
    s.feed(";");
    assert_eq!(s.cursor(), 15);
    s.feed(",");
    assert_eq!(s.cursor(), 3);
    // `,` does not overwrite the remembered direction: `;` goes
    // forward again from the "," landing spot.
    s.feed(";");
    assert_eq!(s.cursor(), 15);

    let mut s = sneak("hello world hello");
    s.set_cursor(16);
    s.feed("Slo");
    assert_eq!(s.cursor(), 15);
    s.feed(";");
    assert_eq!(s.cursor(), 3);
    s.feed(",");
    assert_eq!(s.cursor(), 15);
}

#[test]
fn counts_jump_to_nth_match() {
    let mut s = sneak("hello world hello");
    s.feed("2slo");
    assert_eq!(s.cursor(), 15);

    let mut s = sneak("hello world hello");
    s.set_cursor(16);
    s.feed("2Slo");
    assert_eq!(s.cursor(), 3);
}

#[test]
fn no_match_keeps_cursor_and_clears_pending() {
    let mut s = sneak("hello world");
    s.feed("szz");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.text(), "hello world");
    // Pending is cleared: the next `s` starts a fresh sneak.
    s.feed("slo");
    assert_eq!(s.cursor(), 3);
    // Esc cancels a half-typed target.
    s.feed("s<Esc>l");
    assert_eq!(s.cursor(), 4);
}

#[test]
fn operators_forward_inclusive_backward_exclusive() {
    let mut s = sneak("hello world");
    s.feed("dslo");
    assert_eq!(s.text(), " world");
    assert_eq!(s.cursor(), 0);

    let mut s = sneak("aa bb aa bb aa");
    s.set_cursor(12);
    s.feed("dSaa");
    assert_eq!(s.text(), "aa bb aa");
    assert_eq!(s.cursor(), 6);

    let mut s = sneak("hello world");
    s.feed("csloX<Esc>");
    assert_eq!(s.text(), "X world");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn operator_sneak_dot_repeats() {
    let mut s = sneak("hello world\nfoo lox");
    s.feed("dslo");
    assert_eq!(s.text(), " world\nfoo lox");
    s.feed("j.");
    assert_eq!(s.text(), " world\nx");
}

#[test]
fn visual_extends_to_match() {
    let mut s = sneak("hello world hello");
    s.feed("vslo");
    assert_eq!(s.visual_selections(), vec![0..4]);
    s.feed("d");
    assert_eq!(s.text(), "o world hello");
}

#[test]
fn find_motion_supersedes_sneak_repeat() {
    let mut s = sneak("ab.ab.ab.");
    s.feed("sab");
    assert_eq!(s.cursor(), 3);
    // `f` clears the sneak memory: `;` repeats the find, not sneak
    // (a sneak repeat from 5 would find no further "ab").
    s.feed("fb;");
    assert_eq!(s.cursor(), 7);
}

#[test]
fn set_sneak_option_gates_engine() {
    // The ideavimrc `set sneak` path (options layer now on main)
    // enables the motion without any direct setter call.
    let mut s = st("hello hello");
    let diagnostics = s.load_ideavimrc("set sneak\n");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(s.sneak_enabled());
    s.feed("slo");
    // First "lo" strictly after the cursor (inside the first hello).
    assert_eq!(s.cursor(), 3);

    let mut s = st("hello hello");
    s.load_ideavimrc("\n");
    assert!(!s.sneak_enabled());
}

#[test]
fn sneak_jumps_under_shipped_ideavimrc_mappings() {
    // Regression (#734): with Will's shipped ideavimrc loaded, the
    // third sneak key (`c` in `sXc`) was buffered as a mapping
    // prefix for `nmap cs <Plug>CSurround` because `pending_sneak`
    // was missing from `mapping_bypass` — sneak never landed,
    // whichever path enabled it (API, config load, runtime :set).
    let mut s = st("aXbXcXdXe\n");
    assert!(s.load_shipped_ideavimrc().is_empty());
    s.set_sneak(true);
    s.feed("sXc");
    assert_eq!(s.cursor(), 3);

    // Runtime `:set sneak` under the shipped table (the reported
    // path: options and sneak_enabled both read true, yet no jump).
    let mut s = st("aXbXcXdXc\n");
    assert!(s.load_shipped_ideavimrc().is_empty());
    s.feed(":set sneak<CR>");
    assert!(s.sneak_enabled());
    s.feed("sXc");
    assert_eq!(s.cursor(), 3);
    s.feed(";");
    assert_eq!(
        s.cursor(),
        7,
        "sneak repeat still works under shipped mappings"
    );
}

#[test]
fn disabling_sneak_restores_substitute() {
    let mut s = sneak("hello world");
    s.feed("slo");
    assert_eq!(s.cursor(), 3);
    s.set_sneak(false);
    s.feed("sbye<Esc>");
    assert_eq!(s.text(), "helbyeo world");
}
