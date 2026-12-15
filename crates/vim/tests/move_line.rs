//! Move-line (`<A-j>`/`<A-k>`) replay tests (issue #210).

use kestrel_vim::state::{parse_keys, Key, VimState};
use kestrel_vim::Mode;

fn st(text: &str) -> VimState {
    VimState::new(text)
}

#[test]
fn alt_notation_roundtrips() {
    assert_eq!(parse_keys("<A-j>"), vec![Key::Alt('j')]);
    assert_eq!(parse_keys("<M-k>"), vec![Key::Alt('k')]);
    assert_eq!(parse_keys(&Key::Alt('j').notation()), vec![Key::Alt('j')]);
}

#[test]
fn normal_move_down_up_follows_cursor() {
    let mut s = st("one\ntwo\nthree");
    s.feed("j<A-j>");
    assert_eq!(s.text(), "one\nthree\ntwo");
    assert_eq!(s.cursor(), 10); // 't' of "two" on its new line
    s.feed("<A-k>");
    assert_eq!(s.text(), "one\ntwo\nthree");
    assert_eq!(s.cursor(), 4);
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn count_moves_multiple_lines_clamped() {
    let mut s = st("one\ntwo\nthree\nfour");
    s.feed("2<A-j>");
    assert_eq!(s.text(), "two\nthree\none\nfour");
    // Clamped at the last line: count 9 moves only the one line left.
    s.feed("9<A-j>");
    assert_eq!(s.text(), "two\nthree\nfour\none");
    let at_bottom = s.text().to_string();
    s.feed("<A-j>");
    assert_eq!(s.text(), at_bottom);
}

#[test]
fn edge_noop_has_no_undo_entry() {
    let mut s = st("one\ntwo");
    s.feed("<A-k>");
    assert_eq!(s.text(), "one\ntwo");
    assert!(!s.modified());
    s.feed("u");
    assert_eq!(s.text(), "one\ntwo");
}

#[test]
fn move_is_undoable_and_dot_repeatable() {
    let mut s = st("one\ntwo\nthree\nfour");
    s.feed("<A-j>u");
    assert_eq!(s.text(), "one\ntwo\nthree\nfour");

    let mut s = st("one\ntwo\nthree\nfour");
    s.feed("<A-j>.");
    assert_eq!(s.text(), "two\nthree\none\nfour");

    // A count before `.` replaces the recorded count.
    let mut s = st("one\ntwo\nthree\nfour");
    s.feed("<A-j>2.");
    assert_eq!(s.text(), "two\nthree\nfour\none");
}

#[test]
fn visual_moves_selected_lines_and_reselects() {
    let mut s = st("one\ntwo\nthree");
    s.feed("Vj<A-j>");
    assert_eq!(s.text(), "three\none\ntwo");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.visual_selections(), vec![6..13]);
    s.feed("<A-k>");
    assert_eq!(s.text(), "one\ntwo\nthree");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.visual_selections(), vec![0..7]);
}

#[test]
fn insert_moves_line_and_stays_in_insert() {
    let mut s = st("one\ntwo");
    s.feed("iX<A-j>Y<Esc>");
    // The edited line moves down with the cursor inside it; Y types
    // at the same column of the same line.
    assert_eq!(s.text(), "two\nXYone");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn select_moves_line_and_stays_in_select() {
    let mut s = st("one\ntwo\nthree");
    s.feed("jgh<A-j>");
    assert_eq!(s.text(), "one\nthree\ntwo");
    assert_eq!(s.mode(), Mode::Select);
    // Typing still replaces the (moved) selection.
    s.feed("x<Esc>");
    assert_eq!(s.text(), "one\nthree\nxwo");

    // Block select spans lines: Alt-j moves the spanned lines.
    let mut s = st("one\ntwo\nthree");
    s.feed("<C-V>j<C-G><A-j>");
    assert_eq!(s.text(), "three\none\ntwo");
    assert_eq!(s.mode(), Mode::SelectBlock);
}
