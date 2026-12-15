//! CRLF end-of-line handling regressions (issue #639).
//!
//! A CRLF pair is one line ending: motions and operators must never
//! land on, delete, or split the CR, and text built by `o`/`O`/`J`
//! must keep the file's CRLF style. Expectations probed against
//! Vim 9.1 with `dos` fileformat.

use kestrel_vim::state::VimState;

fn run(text: &str, keys: &str) -> VimState {
    let mut s = VimState::new(text);
    s.feed(keys);
    s
}

#[test]
fn crlf_dollar_lands_on_last_content_char() {
    assert_eq!(run("ab\r\ncd\r\n", "$").cursor(), 1);
}
#[test]
fn crlf_append_does_not_split_pair() {
    assert_eq!(run("ab\r\ncd\r\n", "A!<Esc>").text(), "ab!\r\ncd\r\n");
}
#[test]
fn crlf_d_preserves_crlf() {
    assert_eq!(run("ab\r\ncd\r\n", "D").text(), "\r\ncd\r\n");
}
#[test]
fn crlf_x_at_eol_deletes_content_not_cr() {
    assert_eq!(run("ab\r\ncd\r\n", "$x").text(), "a\r\ncd\r\n");
}
#[test]
fn crlf_dw_only_word() {
    assert_eq!(run("ab\r\ncd\r\n", "dw").text(), "\r\ncd\r\n");
}
#[test]
fn crlf_dd() {
    assert_eq!(run("ab\r\ncd\r\n", "dd").text(), "cd\r\n");
}
#[test]
fn crlf_x_empty_line_noop() {
    assert_eq!(run("\r\nab\r\n", "x").text(), "\r\nab\r\n");
}
#[test]
fn crlf_w_lands_next_line() {
    let s = run("ab\r\ncd\r\n", "w");
    assert_eq!(s.cursor(), 4, "w cursor={} text={:?}", s.cursor(), s.text());
}
#[test]
fn crlf_b_lands_prev_word_start() {
    let mut s = VimState::new("ab\r\ncd\r\n");
    s.set_cursor(4);
    s.feed("b");
    assert_eq!(s.cursor(), 0);
}
#[test]
fn crlf_e_lands_last_content_char() {
    assert_eq!(run("ab\r\ncd\r\n", "e").cursor(), 1);
}
#[test]
fn crlf_o_opens_crlf_line() {
    let s = run("ab\r\ncd\r\n", "o");
    assert_eq!(
        s.text(),
        "ab\r\n\r\ncd\r\n",
        "o text={:?} cursor={}",
        s.text(),
        s.cursor()
    );
}
#[test]
fn crlf_o_opens_crlf_line_above() {
    let s = run("ab\r\ncd\r\n", "O");
    assert_eq!(
        s.text(),
        "\r\nab\r\ncd\r\n",
        "O text={:?} cursor={}",
        s.text(),
        s.cursor()
    );
}
#[test]
fn crlf_a_at_eol_inserts_before_cr() {
    assert_eq!(run("ab\r\ncd\r\n", "$a!<Esc>").text(), "ab!\r\ncd\r\n");
}
#[test]
fn crlf_c_preserves_crlf() {
    assert_eq!(run("ab cd\r\n", "wChello<Esc>").text(), "ab hello\r\n");
}
#[test]
fn crlf_j_joins_with_crlf() {
    assert_eq!(run("ab\r\ncd\r\n", "J").text(), "ab cd\r\n");
}
#[test]
fn crlf_r_on_empty_line_noop() {
    assert_eq!(run("\r\nab\r\n", "rx").text(), "\r\nab\r\n");
}
#[test]
fn crlf_tilde_at_eol() {
    assert_eq!(run("ab\r\ncd\r\n", "$~").text(), "aB\r\ncd\r\n");
}
