//! Select-mode replay tests (issue #208), in the same notation style
//! as `replay.rs`. Expectations probed against a Vim binary:
//! `gh`/`gH` start Select, `<C-G>` toggles Visual<->Select, and
//! every printable key (motion letters and digits included) deletes
//! the selection and types in Insert mode.

use kestrel_vim::register::RegisterName;
use kestrel_vim::state::VimState;
use kestrel_vim::Mode;

fn st(text: &str) -> VimState {
    VimState::new(text)
}

#[test]
fn gh_selects_char_and_typing_replaces() {
    let mut s = st("hello world");
    s.feed("gh");
    assert_eq!(s.mode(), Mode::Select);
    assert_eq!(s.visual_selections(), vec![0..1]);
    // `l` is not a motion here (probed): it replaces the selection.
    s.feed("l");
    assert_eq!(s.text(), "lello world");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("l<Esc>");
    assert_eq!(s.text(), "llello world");
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.cursor(), 1);
    // The replaced char went to the unnamed register (change semantics).
    assert_eq!(s.registers().get(RegisterName::Unnamed).unwrap().text, "h");
}

#[test]
fn gh_digits_and_letters_all_type() {
    let mut s = st("hello world");
    s.feed("gh2x<Esc>");
    assert_eq!(s.text(), "2xello world");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn gh_backspace_and_enter_replace() {
    let mut s = st("hello world");
    s.feed("gh<BS>");
    assert_eq!(s.text(), "ello world");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("h<Esc>");
    assert_eq!(s.text(), "hello world");

    let mut s = st("hello world");
    s.feed("gh<CR>xy<Esc>");
    // <CR> in Select replaces the selection with a newline (probed).
    assert_eq!(s.text(), "\nxyello world");
    assert_eq!(s.cursor(), 2);
}

#[test]
fn gh_linewise_and_toggle_to_visual() {
    let mut s = st("one two\nthree four");
    s.feed("gHall");
    // gH selects the whole line including its newline; typed text
    // replaces it all (probed: `gHxy` on two-line text -> `xythree...`).
    assert_eq!(s.text(), "allthree four");
    s.feed("<Esc>");
    assert_eq!(s.mode(), Mode::Normal);

    // <C-G> back to Visual: motions extend, operators act (probed).
    let mut s = st("hello world");
    s.feed("gh<C-G>ld");
    assert_eq!(s.text(), "llo world");
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = st("one\ntwo\nthree");
    s.feed("gH<C-G>jd");
    assert_eq!(s.text(), "three");
}

#[test]
fn visual_ctrl_g_enters_select_preserving_selection() {
    let mut s = st("hello world");
    s.feed("vll<C-G>");
    assert_eq!(s.mode(), Mode::Select);
    assert_eq!(s.visual_selections(), vec![0..3]);
    s.feed("xy<Esc>");
    assert_eq!(s.text(), "xylo world");
    assert_eq!(s.cursor(), 1);
}

#[test]
fn block_select_typing_replaces_each_segment() {
    let mut s = st("abcd\nefgh\nijkl");
    s.feed("<C-V>jj<C-G>");
    assert_eq!(s.mode(), Mode::SelectBlock);
    assert_eq!(s.visual_selections(), vec![0..1, 5..6, 10..11]);
    s.feed("x");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("<Esc>");
    assert_eq!(s.text(), "xbcd\nxfgh\nxjkl");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn select_typing_is_one_undo_and_dot_repeats() {
    let mut s = st("hello world");
    s.feed("ghx<Esc>");
    assert_eq!(s.text(), "xello world");
    s.feed("u");
    assert_eq!(s.text(), "hello world");

    let mut s = st("hello\nworld");
    s.feed("ghx<Esc>j.");
    assert_eq!(s.text(), "xello\nxorld");
}

#[test]
fn select_escape_returns_to_normal_and_gv_remembers() {
    let mut s = st("hello world");
    s.feed("gh<Esc>");
    assert_eq!(s.mode(), Mode::Normal);
    assert!(s.visual_selections().is_empty());
    s.feed("gv");
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(s.visual_selections(), vec![0..1]);
}

#[test]
fn map_scope_tracks_mode_for_smap_dispatch() {
    let mut s = st("hello world");
    assert_eq!(s.map_scope(), 'n');
    s.feed("d");
    assert_eq!(s.map_scope(), 'o');
    s.feed("<Esc>");
    assert_eq!(s.map_scope(), 'n');
    s.feed("gh");
    assert_eq!(s.map_scope(), 's');
    s.feed("<C-G>");
    assert_eq!(s.map_scope(), 'x');
    s.feed("<Esc>i");
    assert_eq!(s.map_scope(), 'i');
}

#[test]
fn transition_toggles_select_and_visual() {
    assert_eq!(kestrel_vim::transition(Mode::Visual, "<C-G>"), Mode::Select);
    assert_eq!(
        kestrel_vim::transition(Mode::SelectLine, "<C-G>"),
        Mode::VisualLine
    );
    assert_eq!(
        kestrel_vim::transition(Mode::SelectBlock, "escape"),
        Mode::Normal
    );
}
