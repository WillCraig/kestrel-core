//! `highlightedyank` replay tests (issue #459): the option is
//! accepted (`set`/`no`/`!`, no E518) and, when on, yanks emit a
//! `YankHighlight` effect with the yanked char ranges; when off
//! (default) nothing changes.

use kestrel_vim::state::{VimEffect, VimState};

fn yank_ranges(effects: &[VimEffect]) -> Vec<Vec<(usize, usize)>> {
    effects
        .iter()
        .filter_map(|e| match e {
            VimEffect::YankHighlight { ranges } => Some(ranges.clone()),
            _ => None,
        })
        .collect()
}

fn highlighted(text: &str) -> VimState {
    let mut s = VimState::new(text);
    let diagnostics = s.load_ideavimrc("set highlightedyank\n");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    s
}

#[test]
fn option_accepted_in_all_forms() {
    let mut s = VimState::new("hello");
    assert!(!s.highlighted_yank_enabled());
    assert!(!s.options().highlightedyank);

    let diagnostics = s.load_ideavimrc("set highlightedyank\n");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(s.highlighted_yank_enabled());

    // Runtime `:set` (including `no…` and `!`) — no E518 message.
    let effects = s.feed(":set nohighlightedyank<CR>");
    assert!(!s.highlighted_yank_enabled());
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, VimEffect::Message(m) if m.contains("E518"))),
        "{effects:?}"
    );
    s.feed(":set highlightedyank!<CR>");
    assert!(s.highlighted_yank_enabled());
    s.feed(":set highlightedyank!<CR>");
    assert!(!s.highlighted_yank_enabled());
}

#[test]
fn off_by_default_no_effect() {
    let mut s = VimState::new("hello world");
    let effects = s.feed("yiw");
    assert!(yank_ranges(&effects).is_empty(), "{effects:?}");
    let effects = s.feed("Y");
    assert!(yank_ranges(&effects).is_empty(), "{effects:?}");
    let effects = s.feed("vlly");
    assert!(yank_ranges(&effects).is_empty(), "{effects:?}");
}

#[test]
fn operator_yank_emits_range() {
    let mut s = highlighted("hello world");
    let effects = s.feed("yiw");
    assert_eq!(yank_ranges(&effects), vec![vec![(0, 5)]]);

    // Doubled-operator line yank (`yy`) and `Y` flash the whole
    // line (the buffer is a single line here, newline excluded).
    let effects = s.feed("yy");
    assert_eq!(yank_ranges(&effects), vec![vec![(0, 11)]]);
    let effects = s.feed("Y");
    assert_eq!(yank_ranges(&effects), vec![vec![(0, 11)]]);
}

#[test]
fn visual_yank_emits_selection_range() {
    let mut s = highlighted("hello world");
    let effects = s.feed("vlly");
    assert_eq!(yank_ranges(&effects), vec![vec![(0, 3)]]);
}

#[test]
fn block_visual_yank_emits_one_range_per_row() {
    let mut s = highlighted("abcd\nefgh\nijkl");
    let effects = s.feed("<C-V>jjlly");
    assert_eq!(
        yank_ranges(&effects),
        vec![vec![(0, 3), (5, 8), (10, 13)]],
        "{effects:?}"
    );
}

#[test]
fn delete_and_change_do_not_emit() {
    let mut s = highlighted("hello world");
    let effects = s.feed("diw");
    assert!(yank_ranges(&effects).is_empty(), "{effects:?}");
    let effects = s.feed("cicha<Esc>");
    assert!(yank_ranges(&effects).is_empty(), "{effects:?}");
}
