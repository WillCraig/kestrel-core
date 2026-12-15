//! Dot-repeat for surround forms (issue #211) on the merged
//! IdeaVim/surround machinery: the operator path (`ys{motion}`)
//! already records its dot body; these tests pin the Plug/`gsa`
//! delegation paths (`SurroundPending::Motion`), which used to
//! complete with `dot: None`, plus plain-`ys` regressions.

use kestrel_vim::state::VimState;

fn st(text: &str) -> VimState {
    let mut s = VimState::new(text);
    s.load_ideavimrc("set surround\n");
    s
}

#[test]
fn plain_ys_motion_dot_repeats_regression() {
    let mut s = st("hello world\nfoo bar");
    s.feed("ysw\"");
    assert_eq!(s.text(), "\"hello\" world\nfoo bar");
    s.feed("j0.");
    assert_eq!(s.text(), "\"hello\" world\n\"foo\" bar");
}

#[test]
fn gsa_motion_dot_repeats() {
    let mut s = st("hello world\nfoo bar");
    s.feed("gsaw\"");
    assert_eq!(s.text(), "\"hello\" world\nfoo bar");
    s.feed("j0.");
    assert_eq!(s.text(), "\"hello\" world\n\"foo\" bar");
}

#[test]
fn gsa_text_object_dot_repeats() {
    let mut s = st("hello world\nfoo bar");
    s.feed("gsaiw\"");
    assert_eq!(s.text(), "\"hello\" world\nfoo bar");
    s.feed("j0.");
    assert_eq!(s.text(), "\"hello\" world\n\"foo\" bar");
}

#[test]
fn gsa_count_folds_into_dot_body() {
    let mut s = st("aa bb cc\ndd ee ff");
    s.feed("2gsaw\"");
    assert_eq!(s.text(), "\"aa bb\" cc\ndd ee ff");
    s.feed("j0.");
    assert_eq!(s.text(), "\"aa bb\" cc\n\"dd ee\" ff");
}

#[test]
fn gsa_motion_range_trims_trailing_blank() {
    // Mirrors the operator path / corpus `ys2w`: no trailing blank
    // inside the quotes for motion ranges.
    let mut s = st("say hello there friend");
    s.feed("wgsa2w\"");
    assert_eq!(s.text(), "say \"hello there\" friend");
}

#[test]
fn gsa_display_motion_dot_repeats() {
    let mut s = VimState::new("abcdefghij\nklmnopqrst");
    s.load_ideavimrc("set wrap\nset surround\n");
    s.set_wrap_width(4);
    s.feed("gsagj\"");
    let after = s.text().to_string();
    assert!(after.starts_with('"'), "gj surround wrapped: {after:?}");
    // Dot replays the display-motion surround on the next line.
    s.feed("j0.");
    let dotted = s.text().to_string();
    assert_ne!(dotted, after);
    assert!(dotted.contains("\"klmn"), "dot wrapped line 2: {dotted:?}");
}
