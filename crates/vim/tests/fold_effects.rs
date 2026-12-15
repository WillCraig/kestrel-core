//! Issue #741 (core slice): `z…` fold commands emit a real
//! [`VimEffect::Fold`] for the shell at the cursor line, instead of
//! being consumed no-ops. Editor fold-state rendering/motion
//! folding is the follow-up half and deliberately not exercised
//! here; `zt`/`zz`/`zb` scroll behaviour is unchanged.

use kestrel_vim::state::{FoldAction, VimEffect, VimState};
use kestrel_vim::Mode;

fn shipped(text: &str) -> VimState {
    let mut state = VimState::new(text);
    let diagnostics = state.load_shipped_ideavimrc();
    assert!(
        diagnostics.is_empty(),
        "shipped ideavimrc must load clean: {diagnostics:?}"
    );
    state
}

/// Every `z…` fold command, with the action it must emit.
const FOLD_COMMANDS: &[(&str, FoldAction)] = &[
    ("zc", FoldAction::Close),
    ("zo", FoldAction::Open),
    ("za", FoldAction::Toggle),
    ("zC", FoldAction::CloseRecursive),
    ("zO", FoldAction::OpenRecursive),
    ("zA", FoldAction::ToggleRecursive),
    ("zx", FoldAction::Update),
    ("zX", FoldAction::Reset),
    ("zm", FoldAction::FoldMore),
    ("zr", FoldAction::FoldLess),
    ("zM", FoldAction::CloseAll),
    ("zR", FoldAction::OpenAll),
    ("zv", FoldAction::OpenAtCursor),
];

#[test]
fn each_z_fold_command_emits_fold_effect_at_cursor_line() {
    let text = "fn a() {\n    x();\n}\nfn b() {\n    y();\n}";
    for &(keys, action) in FOLD_COMMANDS {
        for (line, cursor) in [(0usize, 0usize), (1, 10), (4, 30)] {
            let mut s = VimState::new(text);
            s.set_cursor(cursor);
            let fx = s.feed(keys);
            assert_eq!(
                fx,
                vec![VimEffect::Fold { action, line }],
                "{keys} on line {line} must emit its fold effect at the cursor line"
            );
            assert_eq!(s.text(), text, "{keys} must not change text");
            assert_eq!(s.cursor(), cursor, "{keys} must not move the cursor");
            assert_eq!(s.mode(), Mode::Normal, "{keys} must stay in Normal");
        }
    }
}

#[test]
fn counted_z_fold_consumes_its_count() {
    // A count before a fold command belongs to that command: it must
    // not leak into the next motion (`2zc` then `j` moves one line).
    let text = "a\nb\nc\nd";
    let mut s = VimState::new(text);
    s.set_cursor(2); // line 1
    assert_eq!(
        s.feed("2zc"),
        vec![VimEffect::Fold {
            action: FoldAction::Close,
            line: 1,
        }]
    );
    s.feed("j");
    assert_eq!(s.cursor(), 4, "j after 2zc moves exactly one line");
}

#[test]
fn unknown_z_command_stays_a_consumed_no_op() {
    // Non-fold, non-scroll `z…` keys keep the pre-#741 behaviour:
    // consumed, no effect, no movement.
    let text = "a\nb\nc";
    let mut s = VimState::new(text);
    s.set_cursor(2);
    assert_eq!(s.feed("zq"), Vec::<VimEffect>::new());
    assert_eq!(s.text(), text);
    assert_eq!(s.cursor(), 2);
}

#[test]
fn shipped_n_and_n_mappings_emit_open_at_cursor() {
    // The shipped ideavimrc maps `n`/`N` to the search repeat ending
    // in `zv`, which must now surface as OpenAtCursor at the match
    // line (previously a silent no-op; see `lazyvim_n_and_n_…` in
    // ideavimrc.rs for the cursor motions themselves).
    let text = "one two\nthree two\nfive two";
    let mut s = shipped(text);
    s.feed("/two<CR>"); // lands on line 0 (`one two`)
    let fx = s.feed("n");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 1,
        }],
        "n (…zv) after a forward search opens folds at the match"
    );
    let fx = s.feed("n");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 2,
        }]
    );
    // `N` after the forward search goes backward, still ending in zv.
    let fx = s.feed("N");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 1,
        }],
        "N (…zv) opens folds at its backward match"
    );

    // After a reverse search the shipped expr mappings swap n/N,
    // but both still end in zv.
    let mut s = shipped(text);
    s.feed("?two<CR>"); // lands on line 2
    let fx = s.feed("n"); // forward (wraps) per the shipped mapping
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 0,
        }],
        "n after ? still ends in zv at the wrapped match"
    );
}

#[test]
fn zt_zz_zb_scroll_unchanged_and_emit_no_fold() {
    // #528 scroll behaviour is untouched by #741: same viewport
    // math, and no fold effect rides along.
    let text = vec!["xx"; 30].join("\n");
    let mut s = VimState::new(&text);
    s.set_page_lines(10);
    s.set_viewport_top(10);
    s.set_cursor(45); // line 15

    assert_eq!(s.feed("zz"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 10, "zz centres the cursor line");
    assert_eq!(s.feed("zt"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 15, "zt puts the cursor line on top");
    assert_eq!(s.feed("zb"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 6, "zb puts the cursor line at the bottom");

    // Counts still offset the scroll commands.
    assert_eq!(s.feed("2zt"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 14);
}
