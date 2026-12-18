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

// Residuals beyond the #770 core landed on main, consolidated here
// from #792 (remainder) and #766 (same-purpose #639 edges main
// lacked): every case below failed on main before this change.
#[test]
fn crlf_o_typing_lands_on_the_new_line() {
    // `o` must leave the insert cursor on the line it opened, not
    // on the following line's first character.
    assert_eq!(run("ab\r\ncd\r\n", "oX<Esc>").text(), "ab\r\nX\r\ncd\r\n");
    assert_eq!(run("ab\r\ncd\r\n", "OX<Esc>").text(), "X\r\nab\r\ncd\r\n");
}
#[test]
fn crlf_word_object_on_empty_line_is_noop() {
    // The '\r' of an empty CRLF line is a break, not a punctuation
    // word: diw/daw must not eat it (#792 remainder).
    assert_eq!(run("\r\nab\r\n", "diw").text(), "\r\nab\r\n");
    assert_eq!(run("\r\nab\r\n", "daw").text(), "\r\nab\r\n");
}
#[test]
fn crlf_vip_head_on_last_line_start() {
    // Visual `ip` is linewise with the head on column 0 of the
    // paragraph's last line (probed nvim 0.12.6: `ab\r\ncd\r\n` +
    // `vip` leaves the head at offset 4, the `c` starting line 2;
    // the anchor stays at the starting cursor). The CRLF pair is
    // never split or parked on.
    let s = run("ab\r\ncd\r\n", "vip");
    assert_eq!(s.cursor(), 4);
    assert_eq!(s.mode(), kestrel_vim::Mode::VisualLine);
}
#[test]
fn crlf_insert_cr_opens_crlf_line() {
    // From #766: insert-mode <CR> on a CRLF line inserts a CRLF
    // break even without a detected language (no smart indent).
    assert_eq!(
        run("ab\r\ncd\r\n", "li<CR>X<Esc>").text(),
        "a\r\nXb\r\ncd\r\n"
    );
}
#[test]
fn crlf_insert_bs_at_line_start_deletes_pair() {
    // From #766: <BS> at the start of a CRLF line deletes the pair
    // whole instead of stranding the '\r' mid-line.
    assert_eq!(run("ab\r\ncd\r\n", "ji<BS>X<Esc>").text(), "abXcd\r\n");
}
#[test]
fn crlf_insert_arrows_step_over_pair() {
    // From #766: insert-mode Left/Right cross a CRLF break in one
    // step; there is no insert position between '\r' and '\n'.
    let mut s = VimState::new("ab\r\ncd\r\n");
    s.set_cursor(4);
    s.feed("i<Left>X<Esc>");
    assert_eq!(s.text(), "abX\r\ncd\r\n");
    let mut s = VimState::new("ab\r\ncd\r\n");
    s.set_cursor(1);
    s.feed("a<Right>X<Esc>");
    assert_eq!(s.text(), "ab\r\nXcd\r\n");
}
#[test]
fn crlf_dd_last_line_drops_pair_whole() {
    // From #766: dd on the last line must not strand a lone '\r'.
    assert_eq!(run("ab\r\ncd\r\n", "jdd").text(), "ab");
}
#[test]
fn crlf_cc_keeps_crlf_empty_line() {
    // From #766: linewise change retains a CRLF empty line.
    assert_eq!(run("ab\r\ncd\r\n", "cc!<Esc>").text(), "!\r\ncd\r\n");
}
#[test]
fn crlf_ex_delete_last_line_eats_pair() {
    // From #766: ex :d of the last line eats the preceding CRLF
    // pair whole instead of stranding the '\r' at EOF.
    assert_eq!(run("ab\r\ncd", ":2d<CR>").text(), "ab");
}
#[test]
fn lone_cr_at_eof_stays_content() {
    // Boundary (#792/#770 agree): a '\r' with no following '\n' is
    // content, so CR-only text keeps its pre-CRLF semantics.
    assert_eq!(run("ab\r", "$").cursor(), 2);
    assert_eq!(run("ab\r", "A!<Esc>").text(), "ab\r!");
}
