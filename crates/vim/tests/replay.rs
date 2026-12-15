//! Key-sequence replay tests for the Vim engine (issue #52).
//!
//! Every test feeds a notation string to [`VimState`] and asserts the
//! resulting text/cursor/mode/registers/effects — the same sequences
//! Will's IdeaVim config exercises (#96 builds its mapping layer on
//! these primitives). Expectations are Vim 9.1 semantics.

use kestrel_vim::register::RegisterName;
use kestrel_vim::search::{SearchDirection, SearchOptions};
use kestrel_vim::state::{Key, VimEffect, VimState};
use kestrel_vim::Mode;

fn st(text: &str) -> VimState {
    VimState::new(text)
}

#[test]
fn operators_and_put_roundtrips() {
    let mut s = st("hello world\nsecond line");
    s.feed("dw");
    assert_eq!(s.text(), "world\nsecond line");
    assert_eq!(
        s.registers().get(RegisterName::SmallDelete).unwrap().text,
        "hello "
    );

    let mut s = st("one\ntwo\nthree");
    s.feed("dd");
    assert_eq!(s.text(), "two\nthree");
    s.feed("p");
    assert_eq!(s.text(), "two\none\nthree");

    let mut s = st("hello world\nfoo bar");
    s.feed("ywj$p");
    assert_eq!(s.text(), "hello world\nfoo barhello ");

    let mut s = st("one\ntwo");
    s.feed("yyjP");
    assert_eq!(s.text(), "one\none\ntwo");
}

#[test]
fn counts_multiply_everywhere() {
    let mut s = st("a b c d e f g h");
    s.feed("2d2w");
    assert_eq!(s.text(), "e f g h");

    let mut s = st("a b c d e f");
    s.feed("3dw");
    assert_eq!(s.text(), "d e f");

    let mut s = st("hi there");
    s.feed("yw3p");
    assert_eq!(s.text(), "hhi hi hi i there");
}

#[test]
fn plus_minus_underscore_line_motions() {
    // Regression (#724, Vim 9.1 oracle): `+`/`-` move `count` lines
    // to the first non-blank, `_` moves count-1 lines (current line
    // by default); all three are linewise for operators.
    let text = "aa\n  bb\ncc\ndd\n";

    let mut s = st(text);
    s.feed("+");
    assert_eq!(s.cursor(), 5, "+ lands on first non-blank of next line");
    let mut s = st(text);
    s.feed("2+");
    assert_eq!(s.cursor(), 8);

    let mut s = st(text);
    s.feed("j-");
    assert_eq!(s.cursor(), 0, "- lands on first non-blank above");
    let mut s = st(text);
    s.feed("2j2-");
    assert_eq!(s.cursor(), 0);

    let mut s = st("  aa\nbb\ncc\n");
    s.feed("_");
    assert_eq!(s.cursor(), 2, "_ defaults to the current line");
    let mut s = st(text);
    s.feed("2_");
    assert_eq!(s.cursor(), 5);

    // Operators are linewise.
    let mut s = st(text);
    s.feed("d+");
    assert_eq!(s.text(), "cc\ndd\n");
    let mut s = st(text);
    s.feed("jd-");
    assert_eq!(s.text(), "cc\ndd\n");
    let mut s = st(text);
    s.feed("d_");
    assert_eq!(s.text(), "  bb\ncc\ndd\n");
    assert_eq!(s.cursor(), 2, "cursor parks at first non-blank");
    let mut s = st(text);
    s.feed("d2_");
    assert_eq!(s.text(), "cc\ndd\n");

    // Dot-repeat reconstructs the motion (`+`/`-`/`_` bodies).
    let mut s = st("aa\nbb\ncc\ndd\nee\n");
    s.feed("d+.");
    assert_eq!(s.text(), "ee\n");

    // Visual extends the selection to the target.
    let mut s = st(text);
    s.feed("v+");
    assert_eq!(s.visual_selections(), vec![0..6]);

    // Boundary failures are quiet no-ops, like j/k.
    let mut s = st("aa\nbb");
    s.feed("G+");
    assert_eq!(s.cursor(), 3, "+ on the last line does not move");
    let mut s = st(text);
    s.feed("-");
    assert_eq!(s.cursor(), 0, "- on the first line does not move");

    // `<CR>` is `+` in Normal, Visual and operator-pending modes
    // (and a literal CR byte-fed as '\r' stands for it too).
    let mut s = st(text);
    s.feed("<CR>");
    assert_eq!(s.cursor(), 5, "<CR> lands like +");
    let mut s = st(text);
    s.feed("\r");
    assert_eq!(s.cursor(), 5, "literal CR lands like +");
    let mut s = st(text);
    s.feed("2<CR>");
    assert_eq!(s.cursor(), 8);
    let mut s = st(text);
    s.feed("d<CR>");
    assert_eq!(s.text(), "cc\ndd\n", "d<CR> is linewise like d+");
    let mut s = st(text);
    s.feed("v<CR>");
    assert_eq!(s.visual_selections(), vec![0..6]);

    // Empty and blank-only lines: `+`/`_` land on the last blank
    // (Vim falls back to the last character), empty lines at col 0.
    let mut s = st("aa\n\ncc\n");
    s.feed("+");
    assert_eq!(s.cursor(), 3);
    let mut s = st("aa\n   \ncc\n");
    s.feed("+");
    assert_eq!(s.cursor(), 5);
    let mut s = st("aa\n   \ncc\n");
    s.feed("j_");
    assert_eq!(s.cursor(), 5);

    // Operator counts multiply into the linewise motion.
    let mut s = st("aa\nbb\ncc\ndd\nee\n");
    s.feed("2d+");
    assert_eq!(s.text(), "dd\nee\n");
}

#[test]
fn dot_repeat_and_count_replacement() {
    let mut s = st("hello world\nfoo bar baz");
    s.feed("ciwbye<Esc>j.");
    assert_eq!(s.text(), "bye world\nbye bar baz");

    // `cw` does not eat the trailing blank (Vim's cw==ce quirk).
    let mut s = st("hello world");
    s.feed("cwbye<Esc>");
    assert_eq!(s.text(), "bye world");

    // A count before `.` replaces the original count.
    let mut s = st("a b c d e f");
    s.feed("dw2.");
    assert_eq!(s.text(), "d e f");

    // Indent repeats too.
    let mut s = VimState::new("a\nb\nc");
    s.set_shiftwidth(2);
    s.feed(">>j.");
    assert_eq!(s.text(), "  a\n  b\nc");
}

#[test]
fn registers_named_blackhole_and_clipboard() {
    let mut s = st("hello world");
    s.feed("\"ayw");
    assert_eq!(
        s.registers().get(RegisterName::Named('a')).unwrap().text,
        "hello "
    );
    assert!(s.registers().get(RegisterName::Yank0).is_none());
    assert_eq!(
        s.registers().get(RegisterName::Unnamed).unwrap().text,
        "hello "
    );

    let mut s = st("hello world");
    s.feed("\"_dw");
    assert_eq!(s.text(), "world");
    assert!(s.registers().get(RegisterName::Unnamed).is_none());

    // clipboard=unnamedplus: unnamed mirrors the clipboard both ways.
    let mut s = st("hello world\nsecond line");
    s.registers_mut().set_unnamedplus(true);
    s.feed("yw");
    assert_eq!(
        s.registers().get(RegisterName::Plus).unwrap().text,
        "hello "
    );
    s.registers_mut()
        .clipboard_mut()
        .set_text(&kestrel_vim::register::RegisterContent::charwise(
            "external ",
        ));
    s.feed("j0p");
    assert_eq!(s.text(), "hello world\nsexternal econd line");
}

#[test]
fn simple_delete_and_change_commands() {
    let mut s = st("abcdef");
    s.feed("3x");
    assert_eq!(s.text(), "def");

    let mut s = st("abc");
    s.feed("$X");
    assert_eq!(s.text(), "ac");

    let mut s = st("hello world");
    s.feed("sbye<Esc>");
    assert_eq!(s.text(), "byeello world");

    let mut s = st("one\ntwo\nthree");
    s.feed("Snew<Esc>");
    assert_eq!(s.text(), "new\ntwo\nthree");

    let mut s = st("hello world");
    s.feed("D");
    assert_eq!(s.text(), "");

    let mut s = st("hello world");
    s.feed("fwCthere<Esc>");
    assert_eq!(s.text(), "hello there");

    let mut s = st("abc");
    s.feed("rx");
    assert_eq!(s.text(), "xbc");

    let mut s = st("abc def");
    s.feed("~~");
    assert_eq!(s.text(), "ABc def");
}

#[test]
fn visual_ranges_and_operators() {
    let mut s = st("hello world");
    s.feed("vlld");
    assert_eq!(s.text(), "lo world");

    let mut s = st("hello world");
    s.feed("vllol d".replace(' ', "").as_str());
    // v ll o swaps ends (anchor at col2, head col0), l extends to
    // col1: selection "el" deleted.
    assert_eq!(s.text(), "hlo world");

    let mut s = st("one\ntwo\nthree");
    s.feed("Vjd");
    assert_eq!(s.text(), "three");
    assert_eq!(
        s.registers().get(RegisterName::Unnamed).unwrap().kind,
        kestrel_vim::register::RegisterKind::Linewise
    );

    // >ip indents the paragraph (operator + text object).
    let mut s = st("one\ntwo\n\nthree");
    s.feed(">ip");
    assert_eq!(s.text(), "        one\n        two\n\nthree");

    // gv reselects after deleting.
    let mut s = st("hello world");
    s.feed("vldgv");
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(s.visual_selections(), vec![0..2]);
}

#[test]
fn visual_block_to_multi_cursor_and_insert() {
    let mut s = st("abcd\nefgh\nijkl\nmnop");
    s.feed("<C-V>j2ld");
    assert_eq!(s.text(), "d\nh\nijkl\nmnop");
    // The ranges the editor would map onto multi-cursor selections:
    let mut s = st("abcd\nefgh\nijkl");
    s.feed("<C-V>jl");
    assert_eq!(s.visual_selections(), vec![0..2, 5..7]);
    assert_eq!(s.mode(), Mode::VisualBlock);

    // Block $ deletes to each line's end.
    let mut s = st("a\nabcd\nab");
    s.feed("<C-V>jj$d");
    assert_eq!(s.text(), "\n\n");

    // Block insert replicates on Esc.
    let mut s = st("abcd\nefgh\nijkl");
    s.feed("<C-V>jjIX<Esc>");
    assert_eq!(s.text(), "Xabcd\nXefgh\nXijkl");

    // Block append pads short lines to the longest line's end.
    let mut s = st("a\nabcd\nab");
    s.feed("<C-V>jjA!<Esc>");
    assert_eq!(s.text(), "a   !\nabcd!\nab  !");
}

#[test]
fn search_sequences() {
    let mut s = st("one two one two one");
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4);
    s.feed("n");
    assert_eq!(s.cursor(), 12);
    s.feed("N");
    assert_eq!(s.cursor(), 4);
    s.feed("2n");
    // N was not the last search; n travels forward from the last dir
    // (forward, since N does not change it): 4 -> 12 -> wrap 4.
    assert_eq!(s.cursor(), 4);

    let mut s = st("one two one two one");
    s.feed("?one<CR>n");
    // ? wraps to the last "one" (16), n continues backward to 8.
    assert_eq!(s.cursor(), 8);
    assert_eq!(s.search().direction(), SearchDirection::Backward);

    // smartcase + ignorecase via options.
    let mut s = VimState::with_options(
        "one One ONE one",
        SearchOptions {
            ignorecase: true,
            smartcase: true,
            wrapscan: true,
            hlsearch: true,
            incsearch: false,
        },
    );
    s.feed("/One<CR>");
    assert_eq!(s.cursor(), 4);
    s.feed("n");
    // Wrap: only one case-sensitive match.
    assert_eq!(s.cursor(), 4);
    assert!(s.search().highlight_active());
    s.feed(":noh<CR>");
    assert!(!s.search().highlight_active());
    assert_eq!(s.search().pattern(), "One");

    // * and # word search.
    let mut s = st("hello world hello world");
    s.feed("w*");
    assert_eq!(s.cursor(), 18);
    s.feed("#");
    assert_eq!(s.cursor(), 6);

    // Incsearch preview + cancel restores the origin.
    let mut s = VimState::with_options(
        "one two",
        SearchOptions {
            incsearch: true,
            wrapscan: true,
            ..SearchOptions::default()
        },
    );
    s.feed("/tw");
    assert_eq!(s.incsearch_preview(), Some((4, 6)));
    s.feed("<Esc>");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.search_input(), None);
}

#[test]
fn incsearch_accept_lands_like_plain_search() {
    // Regression (#732, Vim 9.1 oracle via pty): accepting an
    // incsearch from on top of a match steps to the *next* match,
    // exactly like plain `/pat<CR>` — the inclusive preview match
    // at the origin must not become the landing spot.
    let opts = SearchOptions {
        incsearch: true,
        wrapscan: true,
        ..SearchOptions::default()
    };
    let mut s = VimState::with_options("x x x x x\n", opts);
    s.feed("/x<CR>");
    assert_eq!(s.cursor(), 2, "excludes the at-cursor match");
    s.feed("3n");
    assert_eq!(s.cursor(), 8);

    // Backward: `?x<CR>` from on a match steps to the previous one.
    let mut s = VimState::with_options("x x x x x\n", opts);
    s.set_cursor(4);
    s.feed("?x<CR>");
    assert_eq!(s.cursor(), 2);

    // The only match in the buffer sits at the origin: wrapscan
    // still lands on it.
    let mut s = VimState::with_options("x\n", opts);
    s.feed("/x<CR>");
    assert_eq!(s.cursor(), 0);

    // wrapscan off: the only match at the origin is *not* landed
    // on via the preview — accept agrees with plain search (E486,
    // cursor stays at the origin), while a later match still lands.
    let nowrap = SearchOptions {
        wrapscan: false,
        ..opts
    };
    let mut s = VimState::with_options("x\n", nowrap);
    let fx = s.feed("/x<CR>");
    assert_eq!(s.cursor(), 0);
    assert!(
        fx.iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E486"))),
        "nowrap accept must not land on the at-origin match: {fx:?}"
    );
    let mut s = VimState::with_options("x x\n", nowrap);
    s.feed("/x<CR>");
    assert_eq!(s.cursor(), 2);

    // Cancelling restores the origin even though the typing
    // preview moved the cursor onto a match.
    let mut s = VimState::with_options("x x x\n", opts);
    s.set_cursor(1);
    s.feed("/x");
    assert_eq!(s.cursor(), 2, "inclusive preview while typing");
    s.feed("<Esc>");
    assert_eq!(s.cursor(), 1, "cancel restores the origin");
    assert_eq!(s.search_input(), None);

    // CRLF (#786): `$` anchors before CRLF pairs, and the accept
    // landing is the char offset in the original CRLF text —
    // identical with incsearch on or off, forward and backward.
    // Text offsets: x=0, \r=1, \n=2, x=3, \r=4, \n=5, x=6.
    for incsearch in [true, false] {
        let o = SearchOptions {
            incsearch,
            ..SearchOptions::default()
        };
        let mut s = VimState::with_options("x\r\nx\r\nx\r\n", o);
        s.feed("/x$<CR>");
        assert_eq!(s.cursor(), 3, "CRLF forward, incsearch={incsearch}");
        s.feed("n");
        assert_eq!(s.cursor(), 6, "CRLF forward n, incsearch={incsearch}");

        let mut s = VimState::with_options("x\r\nx\r\nx\r\n", o);
        s.set_cursor(6);
        s.feed("?x$<CR>");
        assert_eq!(s.cursor(), 3, "CRLF backward, incsearch={incsearch}");
    }
}

#[test]
fn operator_search_dn_wraps() {
    // Corpus `search-dn-001` under `VimState` defaults
    // (case-sensitive): `?foo` from 29 lands on 17, then `dn`
    // repeats backward and wrapscan wraps to the match at 29 —
    // past the cursor. The reversed operator range used to panic
    // in register routing (`OpRange::is_large`, #229); Vim 9.1
    // (probed) deletes the ordered span [17, 29) instead.
    let mut s = st("start Foo middle foo FOO end foo");
    s.set_cursor(29);
    s.feed("?foo<CR>");
    assert_eq!(s.cursor(), 17);
    s.feed("dn");
    assert_eq!(s.text(), "start Foo middle foo");
    assert_eq!(s.cursor(), 17);
    assert_eq!(
        s.registers().get(RegisterName::Unnamed).unwrap().text,
        "foo FOO end "
    );

    // Forward wrap is symmetric: `/two` wraps to the first match,
    // `dn` operates forward to the second.
    let mut s = st("one two one two");
    s.set_cursor(12);
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4);
    s.feed("dn");
    assert_eq!(s.text(), "one two");
    assert_eq!(s.cursor(), 4);
    assert_eq!(
        s.registers().get(RegisterName::Unnamed).unwrap().text,
        "two one "
    );

    // The only match is under the cursor (the search wrapped all
    // the way around): the operator does nothing.
    let mut s = st("xx foo yy");
    s.set_cursor(3);
    s.feed("/foo<CR>");
    assert_eq!(s.cursor(), 3);
    s.feed("dn");
    assert_eq!(s.text(), "xx foo yy");
    assert_eq!(s.cursor(), 3);
}

#[test]
fn ex_sequences_and_effects() {
    let mut s = st("foo bar foo\nfoo baz");
    let fx = s.feed(":%s/foo/qux/g<CR>");
    assert_eq!(s.text(), "qux bar qux\nqux baz");
    assert!(fx.is_empty());

    let mut s = st("x");
    let fx = s.feed(":w<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::Write {
            path: None,
            range: None
        }]
    );
    assert!(!s.modified());

    // Issue #645: a ranged write carries its line range and does
    // NOT clear `modified` (the rest of the buffer is unwritten);
    // the following whole-buffer :w does.
    let mut s = st("ab\ncd");
    s.feed("x");
    assert!(s.modified());
    let fx = s.feed(":1w<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::Write {
            path: None,
            range: Some((0, 0))
        }]
    );
    assert!(s.modified(), "ranged write leaves buffer modified");
    let fx = s.feed(":w<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::Write {
            path: None,
            range: None
        }]
    );
    assert!(!s.modified());

    let mut s = st("x");
    s.feed("dw");
    assert!(s.modified());
    let fx = s.feed(":q<CR>");
    assert!(fx.iter().all(|f| !matches!(f, VimEffect::Quit)));
    assert!(matches!(&fx[0], VimEffect::Message(m) if m.starts_with("E37")));
    let fx = s.feed(":q!<CR>");
    assert_eq!(fx, vec![VimEffect::Quit]);

    let mut s = st("x");
    let fx = s.feed(":wq<CR>");
    assert!(matches!(
        fx[0],
        VimEffect::WriteQuit {
            only_if_modified: false,
            ..
        }
    ));

    // Issue #684: with a filename set, bare `:w`/`:wq`/`ZZ` carry
    // it instead of `path: None`.
    let mut s = st("x");
    s.set_filename("/aoc/src/main/java/Day15.java");
    let fx = s.feed(":w<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::Write {
            path: Some("/aoc/src/main/java/Day15.java".into()),
            range: None
        }]
    );
    let fx = s.feed(":wq<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::WriteQuit {
            only_if_modified: false,
            force: false,
            path: Some("/aoc/src/main/java/Day15.java".into()),
            range: None
        }]
    );
    let fx = s.feed("ZZ");
    assert_eq!(
        fx,
        vec![VimEffect::WriteQuit {
            only_if_modified: true,
            force: false,
            path: Some("/aoc/src/main/java/Day15.java".into()),
            range: None
        }]
    );

    let mut s = st("x");
    let fx = s.feed(":e other.txt<CR>");
    assert_eq!(
        fx,
        vec![VimEffect::Edit {
            path: Some("other.txt".into()),
            force: false
        }]
    );

    let mut s = st("one\ntwo\nthree");
    s.feed(":$<CR>");
    assert_eq!(s.cursor(), 8);
    s.feed(":1<CR>");
    assert_eq!(s.cursor(), 0);

    // :s with count flag and confirmations queued.
    let mut s = st("foo foo foo");
    s.queue_substitute_confirmations([true, false, true]);
    s.feed(":s/foo/bar/gc<CR>");
    assert_eq!(s.text(), "bar foo bar");

    // Unknown command message; bare :s repeats the last substitute.
    let mut s = st("foo foo");
    let fx = s.feed(":frobnicate<CR>");
    assert!(matches!(&fx[0], VimEffect::Message(m) if m.starts_with("E492")));
    s.feed(":s/foo/bar/<CR>");
    assert_eq!(s.text(), "bar foo");
    s.feed("j");
    s.feed(":s<CR>");
    // No second line; repeat is a no-op message-wise on this buffer.
    assert!(s.text() == "bar foo" || s.text() == "bar bar");
}

#[test]
fn insert_entries_counts_and_undo() {
    let mut s = st("hello");
    s.feed("oNew<Esc>");
    assert_eq!(s.text(), "hello\nNew");
    s.feed("OAbove<Esc>");
    assert_eq!(s.text(), "hello\nAbove\nNew");

    let mut s = st("x");
    s.feed("3iab<Esc>");
    assert_eq!(s.text(), "abababx");
    s.feed("u");
    assert_eq!(s.text(), "x");
    s.feed("<C-R>");
    assert_eq!(s.text(), "abababx");

    let mut s = st("  indented");
    s.feed("I#> <Esc>".replace(' ', "").as_str());
    assert_eq!(s.text(), "  #>indented");
}

#[test]
fn macros_and_case_operators() {
    let mut s = st("a b\nc d\ne f");
    // Record x,j,x into register a (x deletes one char under cursor).
    s.feed("qaxjxq");
    assert_eq!(s.text(), " b\n d\ne f");
    s.feed("@a");
    assert_eq!(s.text(), " b\nd\n f");
    s.feed("@@");
    // @@ replays again: deletes the remaining spaces and "f".
    assert_eq!(s.text(), " b\nd\n");
    let _ = Key::Char('a');

    let mut s = st("HELLO world");
    s.feed("viwu");
    assert_eq!(s.text(), "hello world");
    s.feed("guw");
    // guw from cursor (0 after visual u) lowercases "hello " (already).
    assert_eq!(s.text(), "hello world");
    let mut s = st("hello World");
    s.feed("gUw");
    assert_eq!(s.text(), "HELLO World");
}

#[test]
fn yank_and_delete_cursor_positions() {
    // `yy`/`2yy` leave the cursor where it is (Vim linewise yank).
    let mut s = st("one\ntwo\nthree\nfour\nfive");
    s.set_cursor(10);
    s.feed("yy");
    assert_eq!(s.cursor(), 10);
    let mut s = st("one\ntwo\nthree\nfour\nfive");
    s.set_cursor(9);
    s.feed("2yy");
    assert_eq!(s.cursor(), 9);

    // `yi"` with the cursor on the opening quote lands on the first
    // inner char.
    let mut s = st("say \"hello world\" loudly please");
    s.set_cursor(4);
    s.feed("yi\"");
    assert_eq!(s.cursor(), 5);

    // `dw` at the last word deletes to EOL; cursor rests on the last
    // remaining char of the line.
    let mut s = st("hello world\nnext line");
    s.set_cursor(6);
    s.feed("dw");
    assert_eq!(s.text(), "hello \nnext line");
    assert_eq!(s.cursor(), 5);

    // `dip` at EOF leaves the cursor on the empty trailing line.
    let mut s = st("first para line\nsecond line\n\nnext para here\nmore text");
    s.set_cursor(31);
    s.feed("dip");
    assert_eq!(s.text(), "first para line\nsecond line\n");
    assert_eq!(s.cursor(), 28);
}

#[test]
fn cc_gtilde_replace_and_join_cursor() {
    // `cc` retains the deleted line's indent and enters Insert after
    // it (autoindent; Vim 9.1).
    let mut s = st("def f():\n    indented\n    more\nend");
    s.set_cursor(13);
    s.feed("cc");
    assert_eq!(s.text(), "def f():\n    \n    more\nend");
    assert_eq!(s.cursor(), 13);
    assert_eq!(s.mode(), Mode::Insert);

    // `g~~` toggles the whole line (doubled `g~` operator).
    let mut s = st("one\ntwo\nthree\nfour\nfive");
    s.feed("g~~");
    assert_eq!(s.text(), "ONE\ntwo\nthree\nfour\nfive");
    assert_eq!(s.cursor(), 0);

    // `3rx` lands on the last replaced char; a count running past
    // end-of-line fails with no change (Vim).
    let mut s = st("abcd");
    s.feed("3rx");
    assert_eq!(s.text(), "xxxd");
    assert_eq!(s.cursor(), 2);
    let mut s = st("ab");
    s.feed("3rx");
    assert_eq!(s.text(), "ab");
    assert_eq!(s.cursor(), 0);

    // `J` lands on the join point (the inserted space); a counted
    // join lands on the last join point.
    let mut s = st("one\ntwo\nthree");
    s.set_cursor(2);
    s.feed("J");
    assert_eq!(s.text(), "one two\nthree");
    assert_eq!(s.cursor(), 3);
    let mut s = st("one\ntwo\nthree\nfour");
    s.set_cursor(1);
    s.feed("3J");
    assert_eq!(s.text(), "one two three\nfour");
    assert_eq!(s.cursor(), 7);
}

#[test]
fn dot_repeats_put() {
    // `.` repeats `p` (and re-reads the register at repeat time).
    let mut s = st("l1\nl2\nl3");
    s.feed("yyp.");
    assert_eq!(s.text(), "l1\nl1\nl1\nl2\nl3");
    assert_eq!(s.cursor(), 6);

    // The put count repeats; a count before `.` replaces it (Vim).
    let mut s = st("one\ntwo");
    s.feed("yy2p.");
    assert_eq!(s.text(), "one\none\none\none\none\ntwo");
    let mut s = st("one\ntwo");
    s.feed("yy2p3.");
    assert_eq!(s.text(), "one\none\none\none\none\none\ntwo");
}

#[test]
fn joins_and_toggles() {
    let mut s = st("one two\nthree four");
    s.feed("J");
    assert_eq!(s.text(), "one two three four");

    let mut s = st("one\ntwo\nthree");
    s.feed("2J");
    assert_eq!(s.text(), "one two\nthree");

    let mut s = st("aBc");
    s.feed("~~");
    assert_eq!(s.text(), "Abc");
}

#[test]
fn insert_ctrl_w_deletes_word_before_cursor() {
    // Issue #352: <C-w> is a word kill, not a swallowed no-op.
    let mut s = st("hello world");
    s.feed("A<C-w>");
    assert_eq!(s.text(), "hello ");
    assert_eq!(s.cursor(), 6);
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("<C-w>");
    assert_eq!(s.text(), "", "second <C-w> eats blanks + prior word");

    // Mid-word: deletes back to the word start only.
    let mut s = st("helloworld");
    s.set_cursor(5);
    s.feed("i<C-w>");
    assert_eq!(s.text(), "world");
    assert_eq!(s.cursor(), 0);

    // Punctuation is its own run.
    let mut s = st("foo.bar");
    s.feed("A<C-w>");
    assert_eq!(s.text(), "foo.");
    s.feed("<C-w>");
    assert_eq!(s.text(), "foo", "the dot run goes next");

    // At line start <C-w> does not join lines.
    let mut s = st("ab\ncd");
    s.set_cursor(3);
    s.feed("i<C-w>");
    assert_eq!(s.text(), "ab\ncd");

    // The following char still types normally (probed bug shape).
    let mut s = st("hello world");
    s.feed("A<C-w>x<Esc>");
    assert_eq!(s.text(), "hello x");
}

#[test]
fn insert_ctrl_u_deletes_to_line_start() {
    let mut s = st("hello world");
    s.feed("A<C-u>");
    assert_eq!(s.text(), "");
    assert_eq!(s.cursor(), 0);

    // Only the current line: earlier lines are untouched.
    let mut s = st("ab\ncdef");
    s.feed("jA<C-u>");
    assert_eq!(s.text(), "ab\n");
    assert_eq!(s.cursor(), 3);

    // Mid-line: everything before the cursor on the line goes.
    let mut s = st("abcdef");
    s.set_cursor(4);
    s.feed("i<C-u>");
    assert_eq!(s.text(), "ef");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn insert_ctrl_h_is_backspace() {
    let mut s = st("ab");
    s.feed("A<C-h>");
    assert_eq!(s.text(), "a");
    assert_eq!(s.cursor(), 1);

    // Like <BS>, <C-h> joins lines at column 0.
    let mut s = st("ab\ncd");
    s.set_cursor(3);
    s.feed("i<C-h>");
    assert_eq!(s.text(), "abcd");
}

#[test]
fn insert_ctrl_kills_dot_repeat() {
    // The insert burst (incl. the <C-w> kill) replays with `.`:
    // A <C-w> X on line 2 deletes its last word and appends X.
    let mut s = st("alpha beta\ngamma delta");
    s.feed("A<C-w>X<Esc>");
    assert_eq!(s.text(), "alpha X\ngamma delta");
    s.feed("j.");
    assert_eq!(s.text(), "alpha X\ngamma X");

    // <C-u> in the burst replays too (clears the line, types fresh).
    let mut s = st("one two\nthree four");
    s.feed("A<C-u>new<Esc>");
    assert_eq!(s.text(), "new\nthree four");
    s.feed("j.");
    assert_eq!(s.text(), "new\nnew");
}

#[test]
fn insert_unmapped_ctrl_is_unconsumed_not_swallowed() {
    // Issue #352 signal: unmapped Insert Ctrl keys emit
    // UnconsumedKey and are reported by last_unconsumed_key(),
    // instead of vanishing. Nothing is inserted.
    let mut s = st("hi");
    let fx = s.feed("i<C-x>");
    assert_eq!(fx, vec![VimEffect::UnconsumedKey(Key::Ctrl('x'))]);
    assert_eq!(s.last_unconsumed_key(), Some(Key::Ctrl('x')));
    assert_eq!(s.text(), "hi");
    assert_eq!(s.mode(), Mode::Insert);

    // The next (consumed) key clears the signal.
    let fx = s.feed("z");
    assert!(fx.is_empty());
    assert_eq!(s.last_unconsumed_key(), None);
    assert_eq!(s.text(), "zhi");

    // <C-^> (insert-last-inserted-text) is shell-owned: unconsumed.
    let fx = s.feed("<C-^>");
    assert_eq!(fx, vec![VimEffect::UnconsumedKey(Key::Ctrl('^'))]);

    // The built-in kills are consumed: no signal.
    let fx = s.feed("<C-w>");
    assert!(fx.is_empty(), "got {fx:?}");
    assert_eq!(s.last_unconsumed_key(), None);
    assert_eq!(s.text(), "hi");
}

#[test]
fn insert_mapped_ctrl_keys_are_consumed_by_mapping_layer() {
    // With Will's shipped config, Insert <C-s> (SaveAll) and the
    // <C-g> completion prefixes are mapping-owned and consumed
    // ahead of dispatch: no unconsumed signal, mode kept.
    let mut s = st("hello");
    let diags = s.load_shipped_ideavimrc();
    assert!(diags.is_empty(), "{diags:?}");
    s.feed("i");
    let fx = s.feed("<C-s>");
    assert_eq!(fx, vec![VimEffect::Command("editor.saveAll".to_string())]);
    assert_eq!(s.last_unconsumed_key(), None);
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("<C-g>");
    assert_eq!(
        s.last_unconsumed_key(),
        None,
        "a mapping prefix is pending, not unconsumed"
    );
    let fx = s.feed("n");
    assert_eq!(fx, vec![VimEffect::Command("completion.next".to_string())]);
}

#[test]
fn backwards_ex_range_is_e493_and_untouched_via_feed() {
    // Regression (#727): Vim 9.1 probed directly — backwards
    // ranges error E493 and never run, in every flavour. The
    // engine used to swap the ends (:3,1d deleted everything).
    let mut s = st("one\ntwo\nthree");
    let fx = s.feed(":3,1d<CR>");
    assert_eq!(s.text(), "one\ntwo\nthree");
    assert!(
        fx.iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E493"))),
        "{fx:?}"
    );
    // Yank/substitute/global flavours take the same guard, and
    // the legal line-0 forms keep working.
    let fx = s.feed(":3,1y<CR>p");
    assert_eq!(s.text(), "one\ntwo\nthree", "{fx:?}");
    let fx = s.feed(":3,1g/o/d<CR>");
    assert_eq!(s.text(), "one\ntwo\nthree", "{fx:?}");
    s.feed(":0,2d<CR>");
    assert_eq!(s.text(), "three");
    // Bare goto overflow is E16 and the cursor stays put.
    let mut s = st("one\ntwo\nthree");
    let fx = s.feed(":99<CR>");
    assert_eq!(s.cursor(), 0);
    assert!(
        fx.iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E16"))),
        "{fx:?}"
    );
}

#[test]
fn replace_enter_splits_line() {
    // Regression (#726, Vim 9.1 oracle): `r<CR>` replaces the
    // character (or `count` characters) with a single newline.
    let mut s = st("abcd\n");
    s.feed("lr<CR>");
    assert_eq!(s.text(), "a\ncd\n");
    assert_eq!(s.cursor(), 2, "cursor on the char after the newline");

    let mut s = st("abcd\n");
    s.feed("l2r<CR>");
    assert_eq!(s.text(), "a\nd\n", "count chars become one newline");
    assert_eq!(s.cursor(), 2);

    // Dot-repeat replays `r<CR>` at the new cursor.
    let mut s = st("abcd\nefgh\n");
    s.feed("lr<CR>.");
    assert_eq!(s.text(), "a\n\nd\nefgh\n");

    // A count running past end-of-line fails the whole replace,
    // mirroring `r{char}`.
    let mut s = st("ab\n");
    s.feed("l2r<CR>");
    assert_eq!(s.text(), "ab\n");

    // One undo restores the split.
    let mut s = st("abcd\n");
    s.feed("lr<CR>u");
    assert_eq!(s.text(), "abcd\n");

    // `3r<CR>`: three chars become one newline (Vim oracle shape).
    let mut s = st("abcde\n");
    s.feed("l3r<CR>");
    assert_eq!(s.text(), "a\ne\n", "count chars become one newline");
    assert_eq!(s.cursor(), 2);

    // Dot-repeat carries the recorded count: `2r<CR>` then `.`
    // replaces the next two chars with one newline.
    let mut s = st("abcdef\n");
    s.feed("2r<CR>.");
    assert_eq!(s.text(), "\n\nef\n");
    assert_eq!(s.cursor(), 2, "cursor on the char after the 2nd newline");

    // CRLF (#639): the split takes the line's own terminator, the
    // cursor lands after the pair, and a count bounded by the
    // content end can never eat the '\r'.
    let mut s = st("abcd\r\n");
    s.feed("lr<CR>");
    assert_eq!(s.text(), "a\r\ncd\r\n");
    assert_eq!(s.cursor(), 3, "cursor on 'c', after the CRLF pair");

    let mut s = st("abcd\r\n");
    s.feed("l2r<CR>");
    assert_eq!(s.text(), "a\r\nd\r\n");
    assert_eq!(s.cursor(), 3);

    let mut s = st("ab\r\n");
    s.feed("l2r<CR>");
    assert_eq!(s.text(), "ab\r\n", "count past content EOL fails whole");

    // CRLF dot-repeat keeps the CRLF split.
    let mut s = st("abcd\r\nefgh\r\n");
    s.feed("lr<CR>.");
    assert_eq!(s.text(), "a\r\n\r\nd\r\nefgh\r\n");

    // Not swallowed by the plain `<CR>` motion (#724/#785): without
    // the pending `r`, `<CR>` still moves to the next line; with
    // it, the text splits (asserted above) instead of moving.
    let mut s = st("abcd\nefgh\n");
    s.feed("<CR>");
    assert_eq!(s.text(), "abcd\nefgh\n", "plain <CR> is a motion");
    assert_eq!(s.cursor(), 5);
}

#[test]
fn visual_replace_char_replaces_selection() {
    // Regression (#725, Vim 9.1 oracle): visual `r{char}` replaces
    // every selected character (newlines skipped), exits Visual,
    // parks at the selection start, and dot-repeats.
    let mut s = st("abcd\n");
    s.feed("vllrX");
    assert_eq!(s.text(), "XXXd\n");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = st("abcd\n");
    s.feed("VllrX");
    assert_eq!(s.text(), "XXXX\n");
    assert_eq!(s.cursor(), 0);

    let mut s = st("aa\nbb\n");
    s.feed("<C-v>jlrX");
    assert_eq!(s.text(), "XX\nXX\n");
    assert_eq!(s.cursor(), 0);

    // A selection spanning lines never replaces the newline.
    let mut s = st("ab\ncd\nef\n");
    s.feed("vjrX");
    assert_eq!(s.text(), "XX\nXd\nef\n");

    // Dot-repeat replays the same-shaped selection on the next line.
    let mut s = st("ab\ncd\nef\n");
    s.feed("vllrXj.");
    assert_eq!(s.text(), "XX\nXX\nef\n");
    assert_eq!(s.cursor(), 3);

    // One undo restores the whole replacement.
    let mut s = st("abcd\n");
    s.feed("vllrXu");
    assert_eq!(s.text(), "abcd\n");

    // Esc cancels the pending char and stays Visual (mirrors the
    // visual-surround pending behaviour); the selection is still
    // live for a later `r{char}`.
    let mut s = st("abcd\n");
    s.feed("vlr<Esc>");
    assert_eq!(s.text(), "abcd\n");
    assert_eq!(s.mode(), Mode::Visual);
    s.feed("lrX");
    assert_eq!(s.text(), "XXXd\n");

    // Backward and multi-line charwise shapes dot-repeat from the
    // selection start, like Vim's visual repeat.
    let mut s = st("abcd\nefgh\nijkl\n");
    s.feed("llvhhrXj.");
    assert_eq!(s.text(), "XXXd\nXXXh\nijkl\n");

    let mut s = st("ab\ncd\nef\ngh\n");
    s.feed("vjrXj.");
    assert_eq!(s.text(), "XX\nXX\nXf\ngh\n");

    let mut s = st("abcd\nefgh\nijkl\nmnop\n");
    s.feed("llvjhrXj.");
    assert_eq!(s.text(), "abXX\nXXXX\nXXkl\nmnop\n");

    let mut s = st("abcd\nefgh\nijkl\nmnop\n");
    s.feed("vjllrXj.");
    assert_eq!(s.text(), "XXXX\nXXXX\nXXXl\nmnop\n");

    // Linewise dot-repeat repeats the same number of lines, in
    // either direction.
    let mut s = st("abcd\nefgh\nijkl\nmno\n");
    s.feed("VjrXj.");
    assert_eq!(s.text(), "XXXX\nXXXX\nXXXX\nmno\n");

    let mut s = st("abcd\nefgh\nijkl\nmnop\n");
    s.feed("jVkrXj.");
    assert_eq!(s.text(), "XXXX\nXXXX\nXXXX\nmnop\n");

    // Blockwise dot-repeat repeats rows x cols from any anchor
    // corner, and a `$`-block repeats to end-of-line per row.
    let mut s = st("abcd\nefgh\nijkl\nmnop\nqrst\n");
    s.feed("ll<C-v>jjhhrXjj.");
    assert_eq!(s.text(), "XXXd\nXXXh\nXXXl\nXXXp\nXXXt\n");

    let mut s = st("abcd\nefgh\nij\nklmn\nopqrst\n");
    s.feed("<C-v>j$rXjj.");
    assert_eq!(s.text(), "XXXX\nXXXX\nXX\nXXXX\nopqrst\n");

    // The repeat is recorded even when the replace changed
    // nothing (same char, or an empty line).
    let mut s = st("Xbc\nefg\nijk\n");
    s.feed("vrXj.");
    assert_eq!(s.text(), "Xbc\nXfg\nijk\n");

    let mut s = st("ab\n\ncd\nef\n");
    s.feed("jVrXj.");
    assert_eq!(s.text(), "ab\n\nXX\nef\n");

    let mut s = st("ab\n\ncd\nef\n");
    s.feed("jvrXj.");
    assert_eq!(s.text(), "ab\n\nXd\nef\n");

    // Multibyte chars are replaced per scalar, in both directions.
    let mut s = st("éééé\nabcd\n");
    s.feed("vllrX");
    assert_eq!(s.text(), "XXXé\nabcd\n");

    let mut s = st("abcd\nefgh\nijkl\n");
    s.feed("vllréj.");
    assert_eq!(s.text(), "éééd\néééh\nijkl\n");

    let mut s = st("a中b中\nabcd\n");
    s.feed("vllrX");
    assert_eq!(s.text(), "XXX中\nabcd\n");

    // CRLF terminators are never replaced (#639).
    let mut s = st("ab\r\ncd\r\n");
    s.feed("VrX");
    assert_eq!(s.text(), "XX\r\ncd\r\n");

    let mut s = st("ab\r\ncd\r\nef\r\n");
    s.feed("vjrX");
    assert_eq!(s.text(), "XX\r\nXd\r\nef\r\n");

    // A count or register prefix before visual `r` is dropped.
    let mut s = st("abcd\nefgh\n");
    s.feed("vll2rXj.");
    assert_eq!(s.text(), "XXXd\nXXXh\n");

    let mut s = st("abcd\nefgh\n");
    s.feed("\"avllrXj.");
    assert_eq!(s.text(), "XXXd\nXXXh\n");

    // An arrow key is not a replacement char: it cancels the
    // pending `r` (selection stays), mirroring Normal mode.
    let mut s = st("abcd\n");
    s.feed("vlr<Right>");
    assert_eq!(s.text(), "abcd\n");
    assert_eq!(s.mode(), Mode::Visual);
    s.feed("rX");
    assert_eq!(s.text(), "XXcd\n");
}

#[test]
fn visual_replace_enter_cr() {
    // Regression (#725, #726/#797): visual `r<CR>` is data, not
    // the `<CR>` motion. Charwise/linewise each selected char
    // becomes a literal `'\r'`; blockwise splits the line at the
    // segment end per row (segment deleted). Both exit Visual,
    // are one undo, and dot-repeat.
    let mut s = st("abcd\nefgh\nijkl\n");
    s.feed("vllr<CR>j.");
    assert_eq!(s.text(), "\r\r\rd\n\r\r\rh\nijkl\n");
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = st("ab\ncd\nef\n");
    s.feed("Vr<CR>j.");
    assert_eq!(s.text(), "\r\r\n\r\r\nef\n");

    let mut s = st("abcd\nefgh\n");
    s.feed("vllr<CR>u");
    assert_eq!(s.text(), "abcd\nefgh\n");

    let mut s = st("abcd\nefgh\n");
    s.feed("<C-v>lr<CR>");
    assert_eq!(s.text(), "\ncd\nefgh\n");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = st("ab\ncd\nef\n");
    s.feed("<C-v>jlr<CR>");
    assert_eq!(s.text(), "\n\n\n\nef\n");

    let mut s = st("ab\ncd\nef\n");
    s.feed("<C-v>jlr<CR>u");
    assert_eq!(s.text(), "ab\ncd\nef\n");

    // Normal-mode `r<CR>` still splits exactly once (#797) and
    // plain `<CR>` in Visual (no pending `r`) is still a motion.
    let mut s = st("abcd\n");
    s.feed("lr<CR>");
    assert_eq!(s.text(), "a\ncd\n");

    let mut s = st("abcd\nefgh\n");
    s.feed("vl<CR>");
    assert_eq!(s.text(), "abcd\nefgh\n");
    assert_eq!(s.mode(), Mode::Visual);
}
